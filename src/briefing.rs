use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use chrono::{NaiveDate, Utc};
use sha2::{Digest, Sha256};

use crate::algolia::splice_rebuttal_line_under_first_comment;
use crate::client::{apply_story_outcome, is_story_due, FetchOutcome, ZeliClient};
use crate::config::{AppConfig, TriageRules, APP_NAME};
use crate::daemon::is_shutdown_requested;
use crate::db::{HydrationState, PaperRecord, Store, StoryRecord, MAX_LOOKBACK_DAYS};
use crate::error::{PressrunError, Result};
use crate::parser::parse_story_md;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum StoryBucket {
    Focus = 1,
    Controversy = 2,
    FrontPage = 3,
    Folded = 4,
}

impl StoryBucket {
    pub fn from_i64(v: i64) -> Option<Self> {
        match v {
            1 => Some(Self::Focus),
            2 => Some(Self::Controversy),
            3 => Some(Self::FrontPage),
            4 => Some(Self::Folded),
            _ => None,
        }
    }
}

/// Tracks the SHA-256 of files written by `pressrun` itself so filesystem watchers never re-trigger in a loop.
#[derive(Debug, Default)]
pub struct SelfWriteGuard {
    last_hashes: HashMap<String, String>,
}

impl SelfWriteGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_self_write(&self, path: &Path, content: &str) -> bool {
        let key = path.to_string_lossy().to_string();
        let digest = sha256_hex(content.as_bytes());
        self.last_hashes
            .get(&key)
            .map(|prev| prev == &digest)
            .unwrap_or(false)
    }

    pub fn record_write(&mut self, path: &Path, content: &str) {
        let key = path.to_string_lossy().to_string();
        self.last_hashes.insert(key, sha256_hex(content.as_bytes()));
    }

    /// Drops the remembered hash for `path` so the next reconcile re-renders it even though the file
    /// on disk is still exactly what `pressrun` last wrote (e.g. after `saved.md` bookmark edits).
    pub fn forget(&mut self, path: &Path) {
        self.last_hashes.remove(path.to_string_lossy().as_ref());
    }
}

const SAVED_LEDGER_FILE_NAME: &str = "saved.md";
const SAVED_LEDGER_H1: &str = "# Pressrun 永久收藏夹";

/// True when `path` is the bookmark ledger (`saved.md`) rather than a dated briefing, judged by file
/// name or by the ledger's own H1 header.
pub fn is_saved_ledger_path(path: &Path) -> bool {
    if path.file_name().and_then(|n| n.to_str()) == Some(SAVED_LEDGER_FILE_NAME) {
        return true;
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim_start().starts_with(SAVED_LEDGER_H1))
        })
        .unwrap_or(false)
}

/// Extracts `(YYYY-MM-DD)` from the H1 header `# Pressrun 活字晨报 · Hacker News (YYYY-MM-DD)` of an existing
/// briefing file so `pressrun reconcile` always preserves the exact date currently displayed in that file.
pub fn parse_briefing_header_date(md: &str) -> Option<String> {
    let first_line = md.lines().find(|l| !l.trim().is_empty())?.trim();
    if !first_line.starts_with("# Pressrun") {
        return None;
    }
    let (_, after_open) = first_line.rsplit_once('(')?;
    let candidate = after_open.strip_suffix(')')?.trim();
    NaiveDate::parse_from_str(candidate, "%Y-%m-%d").ok()?;
    Some(candidate.to_string())
}

/// Labels of the only two checkbox lines pressrun writes, and therefore the only ones it reads back.
const EXPAND_LABEL: &str = "展开社区高赞长评";
const SAVED_LABEL: &str = "已收藏";

const BRIEFING_NOTE: &str = "> 本文件会自动重写：只识别勾选，保存后才生效；批注请写到其他笔记。";

const ORIGINALS_TTL_SECS: i64 = 6 * 3_600;

/// Opens the block pressrun writes under a ticked box, and nowhere else.
const EXPANDED_OPEN: &str = "<details open>";

/// Upstream text rendered outside a blockquote must not look like one of our checkbox lines, and a
/// stray tag must not swallow the rest of the page. The escapes are invisible in rendered Markdown.
fn defuse_upstream(text: &str) -> String {
    escape_html_tags(&text.replace("#hn-", "\\#hn-"))
}

/// Escapes the `<` of anything that would be read as an HTML tag (`<textarea>`), except inside code
/// and in `<https://…>` links.
pub fn escape_html_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(pos) = rest.find(['<', '`', '\\']) {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let len = match tail.as_bytes()[0] {
            b'`' => {
                let run = tail.len() - tail.trim_start_matches('`').len();
                code_span_len(tail, run).unwrap_or(run)
            }
            b'\\' => 1 + tail[1..].chars().next().map_or(0, char::len_utf8),
            _ => {
                let next = tail[1..].chars().next();
                let is_tag = next.is_some_and(|c| c.is_ascii_alphabetic() || "/!?".contains(c));
                let is_link = tail.starts_with("<http://") || tail.starts_with("<https://");
                if is_tag && !is_link {
                    out.push('\\');
                }
                1
            }
        };
        out.push_str(&tail[..len]);
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

/// Length of the code span or fence that `s` opens with a run of `run` backticks, if it is closed.
fn code_span_len(s: &str, run: usize) -> Option<usize> {
    let mut at = run;
    loop {
        at += s[at..].find('`')?;
        let closing = s[at..].len() - s[at..].trim_start_matches('`').len();
        at += closing;
        if closing == run {
            // A code span ends with its paragraph; only a fence may contain blank lines.
            let blank = |l: &str| l.trim_matches([' ', '\t', '>']).is_empty();
            let spans_blank_line = run < 3 && s[..at].lines().any(blank);
            return (!spans_blank_line).then_some(at);
        }
    }
}

/// Parses one of pressrun's own checkbox lines (`- [x] 展开社区高赞长评 #hn-1`,
/// `- [x] 已收藏 #hn-1`) into the story id and its state. Task lists inside upstream text or user
/// notes are ignored.
fn parse_checkbox_line(line: &str) -> Option<(i64, bool)> {
    let trimmed = line.trim_start();
    let state = match trimmed.get(..6)? {
        "- [x] " | "- [X] " | "* [x] " | "* [X] " => true,
        "- [ ] " | "* [ ] " => false,
        _ => return None,
    };
    let label_and_id = trimmed[6..].trim_start();
    let after = [EXPAND_LABEL, SAVED_LABEL]
        .iter()
        .find_map(|label| label_and_id.strip_prefix(label)?.strip_prefix(" #hn-"))?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((digits.parse().ok()?, state))
}

/// Collects the `(checked, unchecked)` story ids of a file.
pub fn parse_checkbox_states(md: &str) -> (HashSet<i64>, HashSet<i64>) {
    let (checked, unchecked): (Vec<_>, Vec<_>) = md
        .lines()
        .filter_map(parse_checkbox_line)
        .partition(|(_, state)| *state);
    let ids = |v: Vec<(i64, bool)>| v.into_iter().map(|(id, _)| id).collect();
    (ids(checked), ids(unchecked))
}

/// Collects the `(newly checked, newly unchecked)` story ids of a briefing: a tick without the
/// expanded block pressrun writes under it, or that block under an empty box. The same story can be
/// in `today.md` and in `archive/`; a copy that merely lags behind the other holds no edits.
pub fn parse_checkbox_edits(md: &str) -> (HashSet<i64>, HashSet<i64>) {
    let mut checked = HashSet::new();
    let mut unchecked = HashSet::new();
    let mut lines = md.lines().filter(|l| !l.trim().is_empty()).peekable();
    while let Some(line) = lines.next() {
        let Some((id, state)) = parse_checkbox_line(line) else {
            continue;
        };
        let expanded = lines.peek().is_some_and(|l| l.trim() == EXPANDED_OPEN);
        match (state, expanded) {
            (true, false) => checked.insert(id),
            (false, true) => unchecked.insert(id),
            _ => false,
        };
    }
    (checked, unchecked)
}

pub fn previous_date_str(date: &str) -> Option<String> {
    let d = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
    Some(
        (d - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string(),
    )
}

pub fn ensure_buckets_pinned(
    store: &Store,
    date: &str,
    triage: &TriageRules,
) -> Result<Vec<StoryRecord>> {
    let mut stories = store.list_stories_for_date(date)?;
    for s in &mut stories {
        if s.pinned_bucket.is_none() {
            let b = classify_story(s, triage) as i64;
            store.pin_story_bucket(s.id, b)?;
            s.pinned_bucket = Some(b);
        }
    }
    Ok(stories)
}

pub fn load_morning_carryover(
    store: &Store,
    cfg: &AppConfig,
    date: &str,
    today_stories: &[StoryRecord],
) -> Result<Option<(String, Vec<StoryRecord>)>> {
    if today_stories.len() >= cfg.morning_min_stories {
        return Ok(None);
    }
    let Some(prev_date) = previous_date_str(date) else {
        return Ok(None);
    };
    let prev_all = ensure_buckets_pinned(store, &prev_date, &cfg.triage)?;
    if prev_all.is_empty() {
        return Ok(None);
    }

    let seen_today: HashSet<i64> = today_stories.iter().map(|s| s.id).collect();
    let mut carryover: Vec<StoryRecord> = prev_all
        .iter()
        .filter(|s| {
            !seen_today.contains(&s.id)
                && matches!(
                    s.pinned_bucket
                        .and_then(StoryBucket::from_i64)
                        .unwrap_or_else(|| classify_story(s, &cfg.triage)),
                    StoryBucket::Focus | StoryBucket::Controversy
                )
        })
        .cloned()
        .collect();

    if carryover.is_empty() {
        carryover = prev_all
            .into_iter()
            .filter(|s| !seen_today.contains(&s.id))
            .take(15)
            .collect();
    } else {
        carryover.truncate(20);
    }

    if carryover.is_empty() {
        Ok(None)
    } else {
        Ok(Some((prev_date, carryover)))
    }
}

/// Records the edits in SQLite and returns the ticked story ids.
fn record_checkbox_edits(store: &Store, md: &str) -> Result<Vec<i64>> {
    let (checked, unchecked) = parse_checkbox_edits(md);
    for id in unchecked {
        store.set_user_checked(id, false)?;
    }
    for id in &checked {
        store.set_user_checked(*id, true)?;
    }
    Ok(checked.into_iter().collect())
}

fn apply_checkbox_text_to_store(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    existing_md: &str,
) -> Result<usize> {
    let checked = record_checkbox_edits(store, existing_md)?;
    let Some(client) = client else {
        return Ok(0);
    };
    let fetched = fetch_comments(
        store,
        client,
        cfg,
        &checked,
        cfg.sync_timeout_ms.min(TICK_ALGOLIA_TIMEOUT_MS),
    )?;
    Ok(fetched.iter().filter(|f| f.zeli_answered).count())
}

/// Stories whose comments are fetched at the same time.
const PARALLEL_FETCHES: usize = 4;

/// HN Algolia usually answers within seconds, but at times takes far longer. The next tick should not
/// have to wait for that: later syncs try again with more patience.
const TICK_ALGOLIA_TIMEOUT_MS: u64 = 5_000;

struct CommentsFetched {
    id: i64,
    zeli_answered: bool,
    new_originals: bool,
}

/// Asks Zeli for the translated comments of `ids` and, while there are none, HN Algolia for the
/// original ones. Stories that a shutdown left out are missing from the answer.
fn fetch_comments(
    store: &Store,
    client: &ZeliClient,
    cfg: &AppConfig,
    ids: &[i64],
    algolia_timeout_ms: u64,
) -> Result<Vec<CommentsFetched>> {
    if is_shutdown_requested() {
        return Ok(Vec::new());
    }
    let mut waiting = Vec::new();
    for id in ids {
        waiting.extend(store.get_story(*id)?.filter(|s| s.comments_md.is_none()));
    }
    let jobs: Vec<(StoryRecord, bool)> = waiting
        .into_iter()
        .map(|s| {
            let wants_originals = originals_due(store, cfg, &s);
            (s, wants_originals)
        })
        .collect();

    // One failure is enough to leave Algolia alone for the rest of the batch.
    let algolia_up = AtomicBool::new(true);
    let fetch = |(story, wants_originals): &(StoryRecord, bool)| {
        let zeli = is_story_due(story)
            .then(|| client.fetch_story(story.id, story.etag.as_deref(), cfg.sync_timeout_ms));
        let translated = matches!(&zeli, Some(Ok(FetchOutcome::Ok { body, .. }))
            if parse_story_md(body).is_ok_and(|d| d.comments_md.is_some()));
        let originals = (*wants_originals && !translated && algolia_up.load(Ordering::SeqCst))
            .then(|| client.fetch_original_comments(cfg, story.id, algolia_timeout_ms));
        if matches!(originals, Some(Err(_))) {
            algolia_up.store(false, Ordering::SeqCst);
        }
        (zeli, originals)
    };
    let next = AtomicUsize::new(0);
    // Leaves the remaining stories for the next start once a shutdown is requested.
    let worker = || {
        let mut answers = Vec::new();
        while let Some(job) = jobs
            .get(next.fetch_add(1, Ordering::SeqCst))
            .filter(|_| !is_shutdown_requested())
        {
            answers.push((job, fetch(job)));
        }
        answers
    };
    let answers: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> = (0..PARALLEL_FETCHES.min(jobs.len()))
            .map(|_| scope.spawn(worker))
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("a fetch thread panicked"))
            .collect()
    });

    let mut fetched = Vec::new();
    let mut warned = false;
    for ((story, wants_originals), (zeli, originals)) in answers {
        let id = story.id;
        let zeli_answered = match zeli {
            Some(outcome) => outcome
                .and_then(|o| apply_story_outcome(store, id, o, cfg.mature_hours))
                .is_ok(),
            None => true,
        };
        let mut new_originals = false;
        let untranslated = store
            .get_story(id)?
            .is_some_and(|s| s.comments_md.is_none());
        match originals {
            Some(Ok(md)) if untranslated => new_originals = save_originals(store, id, md)?,
            Some(Err(e)) => {
                if !warned && !is_shutdown_requested() {
                    eprintln!("[{APP_NAME}] HN comments warning: {e}");
                    warned = true;
                }
                keep_waiting_for_originals(store, id)?;
            }
            None if *wants_originals => keep_waiting_for_originals(store, id)?,
            _ => {}
        }
        fetched.push(CommentsFetched {
            id,
            zeli_answered,
            new_originals,
        });
    }
    Ok(fetched)
}

/// The originals are all that a story without a translation will ever show, so one that HN Algolia
/// could not answer for is not given up yet: it gets another try tomorrow.
fn keep_waiting_for_originals(store: &Store, id: i64) -> Result<()> {
    if store
        .get_story(id)?
        .is_some_and(|s| s.translation_given_up())
    {
        store.record_story_404_backoff(id, 86_400, Utc::now().timestamp())?;
    }
    Ok(())
}

/// Whether to fetch untranslated comments for a story Zeli has not translated yet: once, and again
/// every few hours while the thread is young.
fn originals_due(store: &Store, cfg: &AppConfig, story: &StoryRecord) -> bool {
    let two_days_ago = (Utc::now().date_naive() - chrono::Duration::days(2)).to_string();
    let is_current = store
        .original_comments(story.id)
        .is_some_and(|(_, fetched_at)| {
            Utc::now().timestamp() - fetched_at < ORIGINALS_TTL_SECS
                || story.first_seen_date < two_days_ago
        });
    cfg.algolia_fallback && !is_current
}

/// Returns whether there is something new to show.
fn save_originals(store: &Store, id: i64, md: String) -> Result<bool> {
    // A thread does not lose its comments: keep what is there if a later answer comes back empty.
    let old = store
        .original_comments(id)
        .map(|(md, _)| md)
        .unwrap_or_default();
    let md = if md.is_empty() { old.clone() } else { md };
    store.save_original_comments(id, &md, Utc::now().timestamp())?;
    Ok(md != old)
}

/// Applies `existing_md`, then re-reads the file: hydrating a story can take seconds, and boxes the
/// user ticks meanwhile must be applied (and hydrated) too instead of being overwritten by the next
/// render. With `saved_guard`, `saved.md` lists new ticks before their comments are downloaded.
/// Returns the text the store now reflects and the number of hydrated stories.
fn apply_checkboxes_until_stable(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    md_path: &Path,
    existing_md: String,
    mut saved_guard: Option<&mut SelfWriteGuard>,
) -> Result<(String, usize)> {
    let mut applied = existing_md;
    let mut hydrated = 0;
    loop {
        if let Some(guard) = saved_guard.as_deref_mut() {
            record_checkbox_edits(store, &applied)?;
            let _ = reconcile_saved_bookmarks_file(store, cfg, guard);
        }
        hydrated += apply_checkbox_text_to_store(store, client, cfg, &applied)?;
        applied = match fs::read_to_string(md_path) {
            Ok(s) if s != applied => s,
            _ => return Ok((applied, hydrated)),
        };
    }
}

/// Captures `[x]` / `[ ]` checkbox edits from `md_path` into SQLite (and hydrates newly checked items)
/// **without** rewriting `md_path`.
pub fn ingest_briefing_checkboxes_only(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    md_path: &Path,
    guard: &SelfWriteGuard,
) -> Result<usize> {
    let existing = match fs::read_to_string(md_path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(PressrunError::at(md_path)(e)),
    };
    if guard.is_self_write(md_path, &existing) {
        return Ok(0);
    }
    Ok(apply_checkboxes_until_stable(store, client, cfg, md_path, existing, None)?.1)
}

/// Automatically retries comment hydration on previously checked (`user_checked = 1`) stories whose
/// Zeli comments were still generating (`comments_md IS NULL`) when the user first checked them,
/// fulfilling the inline placeholder promise even when `today.md` has not been edited again.
/// Returns the edition date of every story that has something new to show.
pub fn hydrate_pending_checked_stories(
    store: &Store,
    client: &ZeliClient,
    cfg: &AppConfig,
) -> Result<Vec<String>> {
    let now_ts = Utc::now().timestamp();
    let pending_ids = store.list_pending_checked_story_ids(now_ts, 10)?;
    let mut changed = Vec::new();
    for fetched in fetch_comments(store, client, cfg, &pending_ids, cfg.sync_timeout_ms)? {
        if !fetched.zeli_answered {
            // Due again at once, but behind the stories that have waited longer.
            store.record_story_404_backoff(fetched.id, 0, Utc::now().timestamp())?;
        }
        if let Some(story) = store.get_story(fetched.id)? {
            if fetched.new_originals || story.translation_given_up() || story.comments_md.is_some()
            {
                changed.push(story.first_seen_date);
            }
        }
    }
    Ok(changed)
}

/// Syncs `[x]` / `[ ]` edits from the configured `saved.md` into `bookmarked` and re-renders the ledger.
/// Returns `true` when an external (non-self) edit was ingested, i.e. bookmark state may have changed.
pub fn reconcile_saved_bookmarks_file(
    store: &Store,
    cfg: &AppConfig,
    guard: &mut SelfWriteGuard,
) -> Result<bool> {
    reconcile_saved_bookmarks_at(store, &cfg.saved_md_path(), &cfg.base_url, guard)
}

/// Same as [`reconcile_saved_bookmarks_file`] for an explicit ledger path (`pressrun reconcile --file`).
pub fn reconcile_saved_bookmarks_at(
    store: &Store,
    saved_path: &Path,
    base_url: &str,
    guard: &mut SelfWriteGuard,
) -> Result<bool> {
    let read = || match fs::read_to_string(saved_path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PressrunError::at(saved_path)(e)),
    };
    let mut ingested = false;
    let mut current = read()?;
    loop {
        if let Some(existing) = current
            .as_deref()
            .filter(|text| !guard.is_self_write(saved_path, text))
        {
            let (checked, unchecked) = parse_checkbox_states(existing);
            for id in unchecked {
                store.set_bookmarked(id, false)?;
            }
            for id in checked {
                store.set_bookmarked(id, true)?;
            }
            ingested = true;
        }

        let bookmarked = store.list_bookmarked_stories()?;
        if bookmarked.is_empty() && current.is_none() {
            break;
        }
        let md = render_saved_bookmarks_markdown(&bookmarked, base_url);
        // Drawing a long ledger takes a moment: an edit saved meanwhile must not be overwritten.
        let latest = read()?;
        if latest == current {
            atomic_write_if_changed(saved_path, &md, guard)?;
            break;
        }
        current = latest;
    }
    Ok(ingested)
}

/// Re-renders a briefing file even when it is byte-identical to `pressrun`'s own last write, bypassing
/// the [`SelfWriteGuard`] short-circuit (used after `saved.md` edits to clear stale `★ 已入收藏夹` badges).
pub fn force_redraw_briefing_file(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    fallback_date: &str,
    md_path: &Path,
    guard: &mut SelfWriteGuard,
) -> Result<usize> {
    guard.forget(md_path);
    reconcile_briefing_file(store, client, cfg, fallback_date, md_path, guard)
}

pub fn reconcile_briefing_file(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    fallback_date: &str,
    md_path: &Path,
    guard: &mut SelfWriteGuard,
) -> Result<usize> {
    // `saved.md` is a bookmark ledger, never a briefing: only sync bookmarks and never overwrite it
    // with a rendered morning edition.
    if is_saved_ledger_path(md_path) {
        reconcile_saved_bookmarks_at(store, md_path, &cfg.base_url, guard)?;
        return Ok(0);
    }

    let existing = match fs::read_to_string(md_path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(PressrunError::at(md_path)(e)),
    };

    if guard.is_self_write(md_path, &existing) {
        return Ok(0);
    }

    let (applied, hydrated_count) =
        apply_checkboxes_until_stable(store, client, cfg, md_path, existing, Some(guard))?;
    let effective_date =
        parse_briefing_header_date(&applied).unwrap_or_else(|| fallback_date.to_string());
    let _ = reconcile_saved_bookmarks_file(store, cfg, guard);

    let is_archive_file = md_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("archive");

    let stories = ensure_buckets_pinned(store, &effective_date, &cfg.triage)?;
    let rendered = if is_archive_file {
        render_briefing_markdown(&effective_date, &stories, &cfg.triage, &cfg.base_url)
    } else {
        render_today(store, cfg, &effective_date, &stories)?
    };
    atomic_write_if_changed(md_path, &rendered, guard)?;
    Ok(hydrated_count)
}

/// Deletes `archive/YYYY-MM-DD.md` files dated before the retention window (`keep_days`, minimum 7,
/// matching [`Store::prune_old_records`]) unless the date still has bookmarked stories or the file
/// references any bookmarked `#hn-{id}`. Other files are never touched. Returns the number deleted.
pub fn prune_archive_files(
    store: &Store,
    archive_dir: &Path,
    keep_days: u32,
    today: NaiveDate,
) -> Result<usize> {
    let entries = match fs::read_dir(archive_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(PressrunError::at(archive_dir)(e)),
    };
    let cutoff = today - chrono::Duration::days(i64::from(keep_days.clamp(7, MAX_LOOKBACK_DAYS)));
    let bookmarked = store.bookmarked_story_ids()?;
    let mut deleted = 0usize;

    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(date) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        else {
            continue;
        };
        if date >= cutoff {
            continue;
        }
        let date_str = date.format("%Y-%m-%d").to_string();
        let date_has_bookmark = store
            .list_stories_for_date(&date_str)?
            .iter()
            .any(|s| s.bookmarked);
        let file_has_bookmark = fs::read_to_string(&path)
            .map(|md| {
                let (checked, unchecked) = parse_checkbox_states(&md);
                checked
                    .iter()
                    .chain(unchecked.iter())
                    .any(|id| bookmarked.contains(id))
            })
            .unwrap_or(true);
        if date_has_bookmark || file_has_bookmark {
            continue;
        }
        fs::remove_file(&path)?;
        deleted += 1;
    }
    Ok(deleted)
}

pub fn render_briefing_markdown(
    date: &str,
    stories: &[StoryRecord],
    triage: &TriageRules,
    base_url: &str,
) -> String {
    render_briefing_full(date, stories, None, &[], &[], triage, base_url)
}

/// Renders `today.md`: the edition of `date`, the morning carryover, papers when enabled, and a link
/// to the previous edition in `archive/`.
pub fn render_today(
    store: &Store,
    cfg: &AppConfig,
    date: &str,
    stories: &[StoryRecord],
) -> Result<String> {
    let carryover = load_morning_carryover(store, cfg, date, stories)?;
    let papers = if cfg.include_papers_in_briefing {
        store.list_papers_for_date(date, 8)?
    } else {
        Vec::new()
    };
    let (prev_date, prev_stories) = match &carryover {
        Some((d, list)) => (Some(d.as_str()), list.as_slice()),
        None => (None, &[][..]),
    };
    let md = render_briefing_full(
        date,
        stories,
        prev_date,
        prev_stories,
        &papers,
        &cfg.triage,
        &cfg.base_url,
    );
    Ok(
        match previous_date_str(date).filter(|d| cfg.archive_md_path(d).exists()) {
            Some(d) => md.replacen(
                BRIEFING_NOTE,
                &format!("> 上一期: [{d}](archive/{d}.md)，在那里也可以勾选\n{BRIEFING_NOTE}"),
                1,
            ),
            None => md,
        },
    )
}

/// Applies the boxes ticked or unticked in `archive/YYYY-MM-DD.md` and redraws those files. Returns
/// the number of files that held edits.
pub fn reconcile_archive_edits(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    guard: &mut SelfWriteGuard,
) -> Result<usize> {
    let entries = match fs::read_dir(cfg.briefings_dir.join("archive")) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(PressrunError::at(&cfg.briefings_dir.join("archive"))(e)),
    };
    let mut edited = 0usize;
    for entry in entries {
        let path = entry?.path();
        let Some(date) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".md"))
            .filter(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
        else {
            continue;
        };
        let Ok(md) = fs::read_to_string(&path) else {
            continue;
        };
        let (checked, unchecked) = parse_checkbox_edits(&md);
        if checked.is_empty() && unchecked.is_empty() {
            continue;
        }
        reconcile_briefing_file(store, client, cfg, date, &path, guard)?;
        edited += 1;
    }
    Ok(edited)
}

pub fn render_briefing_with_carryover(
    date: &str,
    stories: &[StoryRecord],
    carryover_date: Option<&str>,
    carryover_stories: &[StoryRecord],
    triage: &TriageRules,
    base_url: &str,
) -> String {
    render_briefing_full(
        date,
        stories,
        carryover_date,
        carryover_stories,
        &[],
        triage,
        base_url,
    )
}

pub fn render_briefing_full(
    date: &str,
    stories: &[StoryRecord],
    carryover_date: Option<&str>,
    carryover_stories: &[StoryRecord],
    papers: &[PaperRecord],
    triage: &TriageRules,
    base_url: &str,
) -> String {
    let base = base_url.trim_end_matches('/');
    let mut focus = Vec::new();
    let mut controversy = Vec::new();
    let mut front_page = Vec::new();
    let mut folded = Vec::new();

    for s in stories {
        let bucket = s
            .pinned_bucket
            .and_then(StoryBucket::from_i64)
            .unwrap_or_else(|| classify_story(s, triage));
        match bucket {
            StoryBucket::Folded => folded.push((s, bucket)),
            StoryBucket::Focus => focus.push((s, bucket)),
            StoryBucket::Controversy => controversy.push((s, bucket)),
            StoryBucket::FrontPage => front_page.push((s, bucket)),
        }
    }

    let mut out = String::with_capacity((stories.len() + carryover_stories.len()) * 640 + 512);
    out.push_str(&format!("# Pressrun 活字晨报 · Hacker News ({date})\n\n"));
    out.push_str(&format!(
        "> 今日收录 {} 篇 · 焦点 {} · 激辩 {} · 常规 {} · 折叠 {}",
        stories.len(),
        focus.len(),
        controversy.len(),
        front_page.len(),
        folded.len()
    ));
    if let Some(prev_d) = carryover_date.filter(|_| !carryover_stories.is_empty()) {
        out.push_str(&format!(
            " · 附 {prev_d} 晨间延续 {} 篇",
            carryover_stories.len()
        ));
    }
    if !papers.is_empty() {
        out.push_str(&format!(" · 每日论文 {} 篇", papers.len()));
    }
    out.push('\n');
    out.push_str(&format!(
        "> 归档页面: {base}/zh/digest/{date} · 数据与摘要译文 via Zeli ({base})\n{BRIEFING_NOTE}\n\n"
    ));

    if !focus.is_empty() {
        out.push_str("## 焦点深读 · Focus\n\n");
        for (s, b) in &focus {
            render_story_block(&mut out, s, *b, triage, base);
        }
    }

    if !controversy.is_empty() {
        out.push_str("## 社区激辩 · High Controversy\n\n");
        for (s, b) in &controversy {
            render_story_block(&mut out, s, *b, triage, base);
        }
    }

    if !front_page.is_empty() {
        out.push_str("## 全榜定版 · Front Page\n\n");
        for (s, b) in &front_page {
            render_story_block(&mut out, s, *b, triage, base);
        }
    }

    if !papers.is_empty() {
        out.push_str(&format!(
            "<details>\n<summary>每日高赞 AI 工程论文 · Daily Papers（{} 篇，优先附开源仓库）</summary>\n\n",
            papers.len()
        ));
        for p in papers {
            let title = escape_html_tags(p.title_zh.as_deref().unwrap_or(&p.title_en));
            let author_tag = if p.author_participating {
                " · `作者参与答疑`"
            } else {
                ""
            };
            out.push_str(&format!(
                "- **{}** (`arXiv:{}` · 👍 {}{})",
                title, p.paper_id, p.upvotes, author_tag
            ));
            if let Some(ref repo) = p.github_repo {
                out.push_str(&format!(" · [GitHub]({})", markdown_link_target(repo)));
            }
            if let Some(ref page) = p.project_page {
                out.push_str(&format!(" · [Project]({})", markdown_link_target(page)));
            }
            out.push_str(&format!(
                " · [arXiv](https://arxiv.org/abs/{})\n",
                p.paper_id
            ));
            if let Some(sum) = p
                .summary_zh
                .as_deref()
                .or(p.summary_en.as_deref())
                .filter(|s| !s.is_empty())
            {
                let flat = sum.replace('\n', " ");
                let mut iter = flat.trim().chars();
                let snippet = escape_html_tags(&iter.by_ref().take(180).collect::<String>());
                let ellipsis = if iter.next().is_some() { "…" } else { "" };
                out.push_str(&format!("  > {snippet}{ellipsis}\n"));
            }
        }
        out.push_str("\n</details>\n\n");
    }

    if !folded.is_empty() {
        out.push_str(&format!(
            "<details>\n<summary>已折叠泛社区快讯（{} 篇）</summary>\n\n",
            folded.len()
        ));
        for (s, b) in &folded {
            render_story_block(&mut out, s, *b, triage, base);
        }
        out.push_str("</details>\n\n");
    }

    if let Some(prev_d) = carryover_date.filter(|_| !carryover_stories.is_empty()) {
        out.push_str(&format!("## 昨日封板余温 · 24h 晨间延续 ({prev_d})\n\n"));
        for s in carryover_stories {
            let b = s
                .pinned_bucket
                .and_then(StoryBucket::from_i64)
                .unwrap_or_else(|| classify_story(s, triage));
            render_story_block(&mut out, s, b, triage, base);
        }
    }

    out
}

pub fn render_saved_bookmarks_markdown(stories: &[StoryRecord], base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let mut out = String::with_capacity(stories.len() * 480 + 256);
    out.push_str("# Pressrun 永久收藏夹 · Saved Reading Ledger\n\n");
    out.push_str(&format!(
        "> 共收藏 {} 篇（在 `today.md` 中勾选展开长评即自动沉淀至此；在 `today.md` 中取消勾选仅折叠评论不会丢失收藏。若需移出收藏夹，将下方 `[x]` 改为 `[ ]` 保存即可。）\n> 本文件会自动重写：只识别勾选，保存后才生效；批注请写到其他笔记。\n\n",
        stories.len()
    ));

    for s in stories {
        let hn_url = format!("https://news.ycombinator.com/item?id={}", s.id);
        let zeli_url = format!("{base}/zh/story/{}", s.id);
        out.push_str(&format!(
            "## {} (`{}`)\n\n",
            escape_html_tags(s.display_title_zh()),
            s.first_seen_date
        ));
        out.push_str(&format!(
            "- [x] {SAVED_LABEL} #hn-{} · ▲ {} · 💬 {}",
            s.id, s.score, s.comments_count
        ));
        if let Some(ref u) = s.orig_url {
            let dom = s.orig_domain.as_deref().unwrap_or("link");
            out.push_str(&format!(" · [原文 ({dom})]({})", markdown_link_target(u)));
        }
        out.push_str(&format!(
            " · [HN 讨论]({hn_url}) · [Zeli 摘要]({zeli_url})\n\n"
        ));
        let summary = s.display_summary();
        if !summary.is_empty() {
            out.push_str(&defuse_upstream(summary));
            out.push_str("\n\n");
        }
        if let Some(ref q) = s.key_quote {
            out.push_str(&format!("> **Key quote:** {}\n\n", defuse_upstream(q)));
        }
        // Keep hydrated community comments (plus any cached 2nd-level rebuttal) with the bookmark so the
        // ledger stays fully readable offline; collapsed by default to keep the ledger scannable.
        if let Some(ref c_md) = s.comments_md {
            let enriched =
                splice_rebuttal_line_under_first_comment(c_md, s.top_rebuttal_md.as_deref());
            out.push_str(
                "<details>\n<summary>精选社区高赞长评（离线存档 · via Zeli）</summary>\n\n",
            );
            out.push_str(escape_html_tags(&enriched).trim_end());
            out.push_str("\n\n</details>\n\n");
        } else if let Some(ref originals) = s.original_comments_md {
            let note = if s.translation_given_up() {
                "Zeli 没有译文"
            } else {
                "译文就绪后自动替换"
            };
            out.push_str(&format!(
                "<details>\n<summary>HN 原文评论（{note} · via HN Algolia）</summary>\n\n{}\n\n</details>\n\n",
                escape_html_tags(originals)
            ));
        }
    }
    out
}

fn render_story_block(
    out: &mut String,
    s: &StoryRecord,
    placed_bucket: StoryBucket,
    triage: &TriageRules,
    base: &str,
) {
    let slot_badge = if s.edition_slot == 0 {
        " `[Show HN 雷达]`".to_string()
    } else if s.edition_slot > 1 {
        format!(" `[印次 #{}]`", s.edition_slot)
    } else {
        String::new()
    };

    let saved_badge = if s.bookmarked && !s.user_checked {
        " · `★ 已入收藏夹`"
    } else {
        ""
    };

    out.push_str(&format!(
        "### {}{}\n\n",
        escape_html_tags(s.display_title_zh()),
        slot_badge
    ));

    if let (Some(en), Some(zh)) = (&s.title_en, &s.title_zh) {
        if en != zh {
            let en = escape_markdown_emphasis(en).replace('<', "\\<");
            out.push_str(&format!("*Original: {en}*\n\n"));
        }
    }

    let hn_url = format!("https://news.ycombinator.com/item?id={}", s.id);
    let zeli_url = format!("{base}/zh/story/{}", s.id);

    let heated_later = placed_bucket != StoryBucket::Controversy
        && s.comments_count >= triage.controversy_min_comments
        && s.controversy_ratio() >= triage.controversy_ratio_threshold;
    let heat_tag = if heated_later {
        " · `激辩升温`"
    } else {
        ""
    };

    out.push_str(&format!(
        "▲ {} · 💬 {}{}{}",
        s.score, s.comments_count, heat_tag, saved_badge
    ));
    if let Some(ref u) = s.orig_url {
        let dom = s.orig_domain.as_deref().unwrap_or("link");
        out.push_str(&format!(" · [原文 ({dom})]({})", markdown_link_target(u)));
    }
    out.push_str(&format!(
        " · [HN 讨论]({hn_url}) · [Zeli 摘要]({zeli_url})\n\n"
    ));

    let summary = s.display_summary();
    if !summary.is_empty() {
        out.push_str(&defuse_upstream(summary));
        out.push_str("\n\n");
    }

    let check_mark = if s.user_checked { "x" } else { " " };
    out.push_str(&format!("- [{check_mark}] {EXPAND_LABEL} #hn-{}\n\n", s.id));

    if s.user_checked {
        let originals = s.original_comments_md.as_deref();
        let heading = match originals.filter(|_| s.comments_md.is_none()) {
            Some(_) => "HN 原文评论（via HN Algolia）",
            None => "精选金句与社区高赞长评（via Zeli）",
        };
        out.push_str(&format!(
            "{EXPANDED_OPEN}\n<summary>{heading}</summary>\n\n"
        ));
        if let Some(ref q) = s.key_quote {
            out.push_str(&format!("> **Key quote:** {}\n\n", defuse_upstream(q)));
        }
        if let Some(ref c_md) = s.comments_md {
            out.push_str(&escape_html_tags(c_md));
            out.push('\n');
        } else if let Some(originals) = originals {
            let note = if s.translation_given_up() {
                "Zeli 没有翻译这篇的评论，以下是回复最多的几条原文。"
            } else {
                "译文还没就绪，先看回复最多的几条原文。保持勾选，译文就绪后自动替换。"
            };
            out.push_str(&format!(
                "*（{note}）*\n\n{}\n",
                escape_html_tags(originals)
            ));
        } else if s.translation_given_up() {
            out.push_str("*（Zeli 没有翻译这篇的评论。可点击上方 HN 讨论查看原帖。）*\n");
        } else {
            // `DigestOnly` means Zeli's story page was never received (404, or the fetch failed).
            let why = if s.hydration_state == HydrationState::DigestOnly {
                "尚未取到该帖的 Zeli 详情页（上游未收录，或抓取未成功）"
            } else {
                "Zeli 已收录该帖，但暂无评论译文"
            };
            out.push_str(&format!(
                "*（{why}。保持勾选，后续同步会重试；有了译文会写到这里和 `saved.md`。可先点击上方 HN 讨论查看原帖。）*\n"
            ));
        }
        out.push_str("\n</details>\n\n");
    }
}

/// Escapes Markdown emphasis / escape characters so an English title containing `*` or `_`
/// cannot terminate the surrounding `*Original: ...*` italics early.
pub fn escape_markdown_emphasis(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if matches!(ch, '\\' | '*' | '_' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Renders a Markdown link destination, wrapping URLs that contain parentheses or whitespace in
/// `<...>` (with literal `<` / `>` percent-encoded) so every editor parses the link identically.
pub fn markdown_link_target(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed
        .chars()
        .any(|c| c == '(' || c == ')' || c.is_whitespace() || c == '<' || c == '>')
    {
        let safe = trimmed.replace('<', "%3C").replace('>', "%3E");
        format!("<{safe}>")
    } else {
        trimmed.to_string()
    }
}

/// Keywords match titles only (and `focus_domains` the domain): a summary that mentions "agent" or
/// "存储" in passing says nothing about what the story is about.
pub fn classify_story(s: &StoryRecord, triage: &TriageRules) -> StoryBucket {
    let text = format!(
        "{} {}",
        s.title_en.as_deref().unwrap_or(""),
        s.title_zh.as_deref().unwrap_or("")
    )
    .to_lowercase();
    let domain = s.orig_domain.as_deref().unwrap_or("").to_lowercase();

    if triage
        .fold_keywords
        .iter()
        .any(|k| text.contains(&k.to_lowercase()))
    {
        return StoryBucket::Folded;
    }

    if triage
        .focus_domains
        .iter()
        .any(|d| domain.contains(&d.to_lowercase()))
        || triage
            .focus_keywords
            .iter()
            .any(|k| contains_keyword(&text, &k.to_lowercase()))
    {
        return StoryBucket::Focus;
    }

    if s.comments_count >= triage.controversy_min_comments
        && s.controversy_ratio() >= triage.controversy_ratio_threshold
    {
        return StoryBucket::Controversy;
    }

    StoryBucket::FrontPage
}

fn contains_keyword(haystack: &str, needle: &str) -> bool {
    if needle.is_ascii() && needle.chars().all(|c| c.is_ascii_alphabetic()) && needle.len() <= 4 {
        haystack
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == needle)
    } else {
        haystack.contains(needle)
    }
}

pub fn atomic_write_if_changed(
    path: &Path,
    content: &str,
    guard: &mut SelfWriteGuard,
) -> Result<WriteOutcome> {
    if let Ok(existing) = fs::read_to_string(path) {
        if sha256_hex(existing.as_bytes()) == sha256_hex(content.as_bytes()) {
            guard.record_write(path, content);
            return Ok(WriteOutcome::Unchanged);
        }
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(PressrunError::at(parent))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("briefing.md");
    let tmp_path = parent.join(format!(".{fname}.pressrun.tmp"));

    {
        let mut f = File::create(&tmp_path).map_err(PressrunError::at(&tmp_path))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path).map_err(PressrunError::at(path))?;
    guard.record_write(path, content);
    Ok(WriteOutcome::Written)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}
