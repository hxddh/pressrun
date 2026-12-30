use std::collections::HashSet;
use std::fs;
use std::path::Path;

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Serialize};

use crate::error::{PressrunError, Result};
use crate::parser::{DailyPaperItem, DigestEntry, HnContentItem, ParsedStoryDetail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum HydrationState {
    DigestOnly = 0,
    SummaryReady = 1,
    Sealed = 2,
}

impl HydrationState {
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::SummaryReady,
            2 => Self::Sealed,
            _ => Self::DigestOnly,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoryRecord {
    pub id: i64,
    pub first_seen_date: String,
    pub edition_slot: i64,
    pub edition_rank: i64,
    pub pinned_bucket: Option<i64>,
    pub author: Option<String>,
    pub story_type: String,
    pub orig_url: Option<String>,
    pub orig_domain: Option<String>,
    pub score: i64,
    pub comments_count: i64,
    pub title_en: Option<String>,
    pub title_zh: Option<String>,
    pub summary_en: Option<String>,
    pub summary_zh: Option<String>,
    pub key_quote: Option<String>,
    pub comments_md: Option<String>,
    pub etag: Option<String>,
    pub hydration_state: HydrationState,
    pub next_retry_at: i64,
    pub user_checked: bool,
    pub submitted_date: Option<String>,
    pub submitted_ts: Option<i64>,
    pub bookmarked: bool,
    /// 2nd-level reply cached by pressrun < 0.5; still rendered in `saved.md`, never fetched anymore.
    pub top_rebuttal_md: Option<String>,
    /// Untranslated comments from `algolia_cache`, for ticked or saved stories without `comments_md`.
    pub original_comments_md: Option<String>,
}

impl StoryRecord {
    /// Zeli had two weeks to translate the comments and did not.
    pub fn translation_given_up(&self) -> bool {
        self.comments_md.is_none() && self.next_retry_at == NEVER
    }

    pub fn controversy_ratio(&self) -> f64 {
        (self.comments_count as f64) / (self.score.max(15) as f64)
    }

    pub fn display_title_zh(&self) -> &str {
        self.title_zh
            .as_deref()
            .or(self.title_en.as_deref())
            .unwrap_or("(Untitled)")
    }

    pub fn display_summary(&self) -> &str {
        self.summary_zh
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.summary_en.as_deref())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone)]
pub struct SkepticHit {
    pub story: StoryRecord,
    pub skeptic_score: f64,
}

#[derive(Debug, Clone)]
pub struct PaperRecord {
    pub paper_id: String,
    pub published_date: String,
    pub title_en: String,
    pub title_zh: Option<String>,
    pub summary_en: Option<String>,
    pub summary_zh: Option<String>,
    pub quote: Option<String>,
    pub github_repo: Option<String>,
    pub project_page: Option<String>,
    pub org_name: Option<String>,
    pub upvotes: i64,
    pub num_comments: i64,
    pub author_participating: bool,
}

pub type EndpointStateTuple = (i64, Option<String>, Option<String>);

#[derive(Debug, Clone, Serialize)]
pub struct EndpointPollInfo {
    pub endpoint: String,
    pub last_fetched_at: i64,
    pub etag: Option<String>,
    pub last_digest_date: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreDiagnostics {
    pub total_stories: i64,
    pub bilingual_stories: i64,
    pub digest_only_stories: i64,
    pub summary_ready_stories: i64,
    pub sealed_stories: i64,
    pub bookmarked_stories: i64,
    pub total_papers: i64,
    pub algolia_cache_entries: i64,
    pub oldest_story_date: Option<String>,
    pub latest_story_date: Option<String>,
    pub endpoints: Vec<EndpointPollInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PruneStats {
    pub stories_deleted: usize,
    pub digests_deleted: usize,
    pub papers_deleted: usize,
    pub algolia_cache_deleted: usize,
}

/// Upper bound for every "last N days" window (100 years).
pub const MAX_LOOKBACK_DAYS: u32 = 36_500;

const STORY_SELECT_COLS: &str =
    "id, first_seen_date, edition_slot, edition_rank, pinned_bucket, author, story_type, \
    orig_url, orig_domain, score, comments_count, title_en, title_zh, \
    summary_en, summary_zh, key_quote, comments_md, etag, \
    hydration_state, next_retry_at, user_checked, submitted_date, \
    submitted_ts, bookmarked, top_rebuttal_md";

/// `algolia_cache` keys of untranslated thread comments: this prefix plus the story id.
const THREAD_KEY: &str = "thread-v1::";

/// `next_retry_at` of a story whose translation is no longer expected.
const NEVER: i64 = i64::MAX;

/// When to look again for a missing translation. Most arrive within two days and some never do, so
/// the checks become daily after three days and end after two weeks.
fn next_translation_check(edition: &str, soon_secs: i64, now_ts: i64) -> i64 {
    let day_start = NaiveDate::parse_from_str(edition, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map_or(now_ts, |t| t.and_utc().timestamp());
    match (now_ts - day_start) / 86_400 {
        ..=2 => now_ts + soon_secs,
        3..=13 => now_ts + 86_400,
        _ => NEVER,
    }
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(PressrunError::at(parent))?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS stories (
                id                   INTEGER PRIMARY KEY,
                first_seen_date      TEXT NOT NULL,
                edition_slot         INTEGER NOT NULL DEFAULT 1,
                edition_rank         INTEGER NOT NULL DEFAULT 999,
                pinned_bucket        INTEGER,
                author               TEXT,
                story_type           TEXT NOT NULL DEFAULT 'story',
                orig_url             TEXT,
                orig_domain          TEXT,
                score                INTEGER NOT NULL DEFAULT 0,
                comments_count       INTEGER NOT NULL DEFAULT 0,
                title_en             TEXT,
                title_zh             TEXT,
                summary_en           TEXT,
                summary_zh           TEXT,
                key_quote            TEXT,
                comments_md          TEXT,
                etag                 TEXT,
                hydration_state      INTEGER NOT NULL DEFAULT 0,
                next_retry_at        INTEGER NOT NULL DEFAULT 0,
                user_checked         INTEGER NOT NULL DEFAULT 0,
                submitted_date       TEXT,
                submitted_ts         INTEGER,
                bookmarked           INTEGER NOT NULL DEFAULT 0,
                top_rebuttal_md      TEXT,
                rebuttal_fetched_at  INTEGER NOT NULL DEFAULT 0,
                updated_at           INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_stories_seen_date
                ON stories(first_seen_date, edition_slot, edition_rank);

            CREATE VIRTUAL TABLE IF NOT EXISTS stories_fts USING fts5(
                title_en,
                title_zh,
                orig_domain,
                summary_en,
                summary_zh,
                key_quote,
                comments_md,
                content='stories',
                content_rowid='id',
                tokenize='trigram case_sensitive 0'
            );

            CREATE TRIGGER IF NOT EXISTS stories_ai AFTER INSERT ON stories BEGIN
                INSERT INTO stories_fts(rowid, title_en, title_zh, orig_domain, summary_en, summary_zh, key_quote, comments_md)
                VALUES (new.id, new.title_en, new.title_zh, new.orig_domain, new.summary_en, new.summary_zh, new.key_quote, new.comments_md);
            END;

            CREATE TRIGGER IF NOT EXISTS stories_ad AFTER DELETE ON stories BEGIN
                INSERT INTO stories_fts(stories_fts, rowid, title_en, title_zh, orig_domain, summary_en, summary_zh, key_quote, comments_md)
                VALUES ('delete', old.id, old.title_en, old.title_zh, old.orig_domain, old.summary_en, old.summary_zh, old.key_quote, old.comments_md);
            END;

            CREATE TRIGGER IF NOT EXISTS stories_au AFTER UPDATE ON stories BEGIN
                INSERT INTO stories_fts(stories_fts, rowid, title_en, title_zh, orig_domain, summary_en, summary_zh, key_quote, comments_md)
                VALUES ('delete', old.id, old.title_en, old.title_zh, old.orig_domain, old.summary_en, old.summary_zh, old.key_quote, old.comments_md);
                INSERT INTO stories_fts(rowid, title_en, title_zh, orig_domain, summary_en, summary_zh, key_quote, comments_md)
                VALUES (new.id, new.title_en, new.title_zh, new.orig_domain, new.summary_en, new.summary_zh, new.key_quote, new.comments_md);
            END;

            CREATE TABLE IF NOT EXISTS synced_digests (
                date        TEXT NOT NULL,
                lang        TEXT NOT NULL,
                immutable   INTEGER NOT NULL DEFAULT 0,
                story_count INTEGER NOT NULL DEFAULT 0,
                synced_at   INTEGER NOT NULL,
                PRIMARY KEY (date, lang)
            );

            CREATE TABLE IF NOT EXISTS endpoint_state (
                endpoint         TEXT PRIMARY KEY,
                last_fetched_at  INTEGER NOT NULL,
                etag             TEXT,
                last_digest_date TEXT
            );

            CREATE TABLE IF NOT EXISTS papers (
                paper_id             TEXT PRIMARY KEY,
                published_date       TEXT NOT NULL,
                title_en             TEXT NOT NULL,
                title_zh             TEXT,
                summary_en           TEXT,
                summary_zh           TEXT,
                quote                TEXT,
                github_repo          TEXT,
                project_page         TEXT,
                org_name             TEXT,
                upvotes              INTEGER NOT NULL DEFAULT 0,
                num_comments         INTEGER NOT NULL DEFAULT 0,
                author_participating INTEGER NOT NULL DEFAULT 0,
                updated_at           INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS algolia_cache (
                cache_key   TEXT PRIMARY KEY,
                bundle_json TEXT NOT NULL,
                fetched_at  INTEGER NOT NULL
            );
            ",
        )?;

        ensure_table_column(&conn, "stories", "submitted_ts", "INTEGER")?;
        ensure_table_column(&conn, "stories", "bookmarked", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_table_column(&conn, "stories", "top_rebuttal_md", "TEXT")?;
        ensure_table_column(
            &conn,
            "stories",
            "rebuttal_fetched_at",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_table_column(&conn, "endpoint_state", "last_digest_date", "TEXT")?;

        // Clean up any legacy v0.3.0 `edition_slot = -1` rows so Algolia stays strictly isolated in `algolia_cache`
        let _ = conn.execute("DELETE FROM stories WHERE edition_slot < 0", []);

        Ok(Self { conn })
    }

    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }

    pub fn is_immutable_digest_synced(&self, date: &str, lang: &str) -> Result<bool> {
        let v: Option<i64> = self
            .conn
            .query_row(
                "SELECT immutable FROM synced_digests WHERE date = ?1 AND lang = ?2",
                params![date, lang],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v == Some(1))
    }

    pub fn is_any_digest_synced(&self, date: &str, lang: &str) -> Result<bool> {
        let v: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM synced_digests WHERE date = ?1 AND lang = ?2",
                params![date, lang],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.is_some())
    }

    pub fn mark_digest_synced(
        &self,
        date: &str,
        lang: &str,
        immutable: bool,
        story_count: usize,
        now_ts: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO synced_digests (date, lang, immutable, story_count, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(date, lang) DO UPDATE SET
               immutable = MAX(excluded.immutable, synced_digests.immutable),
               story_count = excluded.story_count,
               synced_at = excluded.synced_at",
            params![date, lang, i64::from(immutable), story_count as i64, now_ts],
        )?;
        Ok(())
    }

    /// Makes `date` eligible for another fetch, e.g. when its archive file could not be written.
    pub fn forget_digest_sync(&self, date: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM synced_digests WHERE date = ?1", params![date])?;
        Ok(())
    }

    pub fn get_endpoint_state(&self, endpoint: &str) -> Result<Option<EndpointStateTuple>> {
        self.conn
            .query_row(
                "SELECT last_fetched_at, etag, last_digest_date FROM endpoint_state WHERE endpoint = ?1",
                params![endpoint],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn should_poll_endpoint(
        &self,
        endpoint: &str,
        min_interval_secs: i64,
        now_ts: i64,
    ) -> Result<bool> {
        match self.get_endpoint_state(endpoint)? {
            Some((ts, _, _)) => Ok(now_ts - ts >= min_interval_secs),
            None => Ok(true),
        }
    }

    pub fn record_endpoint_poll(
        &self,
        endpoint: &str,
        etag: Option<&str>,
        now_ts: i64,
    ) -> Result<()> {
        self.record_endpoint_poll_with_date(endpoint, etag, None, now_ts)
    }

    pub fn record_endpoint_poll_with_date(
        &self,
        endpoint: &str,
        etag: Option<&str>,
        digest_date: Option<&str>,
        now_ts: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO endpoint_state (endpoint, last_fetched_at, etag, last_digest_date)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(endpoint) DO UPDATE SET
               last_fetched_at = excluded.last_fetched_at,
               etag = COALESCE(excluded.etag, endpoint_state.etag),
               last_digest_date = COALESCE(excluded.last_digest_date, endpoint_state.last_digest_date)",
            params![endpoint, now_ts, etag, digest_date],
        )?;
        Ok(())
    }

    pub fn current_max_digest_slot(&self, date: &str) -> Result<i64> {
        let max_slot: Option<i64> = self.conn.query_row(
            "SELECT MAX(CASE WHEN edition_slot >= 1 AND edition_slot < 99 THEN edition_slot ELSE 0 END)
             FROM stories WHERE first_seen_date = ?1",
            params![date],
            |r| r.get(0),
        )?;
        Ok(max_slot.unwrap_or(0))
    }

    pub fn next_edition_slot(&self, date: &str) -> Result<i64> {
        Ok(self.current_max_digest_slot(date)? + 1)
    }

    pub fn latest_digest_story_date(&self) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT MAX(first_seen_date) FROM stories WHERE edition_slot >= 1 AND edition_slot < 99",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    pub fn oldest_digest_story_date(&self) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT MIN(first_seen_date) FROM stories WHERE edition_slot >= 1 AND edition_slot < 99",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    pub fn pin_story_bucket(&self, id: i64, bucket: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE stories SET pinned_bucket = COALESCE(pinned_bucket, ?2) WHERE id = ?1",
            params![id, bucket],
        )?;
        Ok(())
    }

    pub fn ingest_digest_entries(
        &self,
        date: &str,
        lang: &str,
        entries: &[DigestEntry],
        edition_slot: i64,
        now_ts: i64,
    ) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut new_count = 0usize;

        for e in entries {
            let existing: Option<(i64, String)> = tx
                .query_row(
                    "SELECT edition_slot, first_seen_date FROM stories WHERE id = ?1",
                    params![e.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let (t_en, t_zh, s_en, s_zh) = if lang == "en" {
                (Some(e.title.as_str()), None, Some(e.summary.as_str()), None)
            } else {
                (None, Some(e.title.as_str()), None, Some(e.summary.as_str()))
            };

            match existing {
                None => {
                    new_count += 1;
                    tx.execute(
                        "INSERT INTO stories (
                            id, first_seen_date, edition_slot, edition_rank,
                            orig_url, orig_domain, score, comments_count,
                            title_en, title_zh, summary_en, summary_zh, updated_at
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                        params![
                            e.id,
                            date,
                            edition_slot,
                            i64::from(e.rank),
                            e.orig_url,
                            e.orig_domain,
                            e.score,
                            e.comments_count,
                            t_en,
                            t_zh,
                            s_en,
                            s_zh,
                            now_ts,
                        ],
                    )?;
                }
                Some((prev_slot, prev_date)) => {
                    // Promote ad-hoc (`99`) rows or SAME-DAY radar (`0`) rows to their official digest
                    // slot, while NEVER stealing a prior day's radar item away from `prev_date`!
                    let promote_slot =
                        !(0..99).contains(&prev_slot) || (prev_slot == 0 && prev_date == date);
                    tx.execute(
                        "UPDATE stories SET
                            first_seen_date = CASE WHEN ?11 THEN ?12 ELSE first_seen_date END,
                            edition_slot = CASE WHEN ?11 THEN ?13 ELSE edition_slot END,
                            edition_rank = CASE WHEN ?11 THEN ?14 ELSE edition_rank END,
                            orig_url = COALESCE(orig_url, ?2),
                            orig_domain = COALESCE(orig_domain, ?3),
                            score = MAX(?4, score),
                            comments_count = MAX(?5, comments_count),
                            title_en = COALESCE(?6, title_en),
                            title_zh = COALESCE(?7, title_zh),
                            summary_en = CASE WHEN ?8 IS NOT NULL AND ?8 != '' THEN ?8 ELSE summary_en END,
                            summary_zh = CASE WHEN ?9 IS NOT NULL AND ?9 != '' THEN ?9 ELSE summary_zh END,
                            updated_at = ?10
                         WHERE id = ?1",
                        params![
                            e.id,
                            e.orig_url,
                            e.orig_domain,
                            e.score,
                            e.comments_count,
                            t_en,
                            t_zh,
                            s_en,
                            s_zh,
                            now_ts,
                            promote_slot,
                            date,
                            edition_slot,
                            i64::from(e.rank),
                        ],
                    )?;
                }
            }
        }

        tx.commit()?;
        Ok(new_count)
    }

    pub fn ingest_hn_json_items(
        &self,
        date_fallback: &str,
        items: &[HnContentItem],
        now_ts: i64,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (idx, item) in items.iter().enumerate() {
            let orig_url = item.url.as_deref().and_then(|u| {
                if u.contains(&format!("news.ycombinator.com/item?id={}", item.id)) {
                    None
                } else {
                    Some(u.to_string())
                }
            });
            let orig_domain = orig_url
                .as_deref()
                .and_then(crate::parser::extract_searchable_domain);
            let stype = item.story_type.as_deref().unwrap_or("story");

            let (item_date, submitted_ts) = if item.time > 0 {
                let d = DateTime::from_timestamp(item.time, 0)
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| date_fallback.to_string());
                (d, Some(item.time))
            } else {
                (date_fallback.to_string(), None)
            };

            tx.execute(
                "INSERT INTO stories (
                    id, first_seen_date, edition_slot, edition_rank, author, story_type,
                    orig_url, orig_domain, score, comments_count, title_zh, summary_zh,
                    key_quote, submitted_date, submitted_ts, updated_at
                ) VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                ON CONFLICT(id) DO UPDATE SET
                    author = COALESCE(excluded.author, stories.author),
                    story_type = excluded.story_type,
                    orig_url = COALESCE(stories.orig_url, excluded.orig_url),
                    orig_domain = COALESCE(stories.orig_domain, excluded.orig_domain),
                    score = MAX(excluded.score, stories.score),
                    comments_count = MAX(excluded.comments_count, stories.comments_count),
                    title_zh = COALESCE(stories.title_zh, excluded.title_zh),
                    summary_zh = COALESCE(stories.summary_zh, excluded.summary_zh),
                    key_quote = COALESCE(stories.key_quote, excluded.key_quote),
                    submitted_date = COALESCE(stories.submitted_date, excluded.submitted_date),
                    submitted_ts = COALESCE(stories.submitted_ts, excluded.submitted_ts),
                    updated_at = excluded.updated_at",
                params![
                    item.id,
                    item_date,
                    (idx + 1) as i64,
                    item.by,
                    stype,
                    orig_url,
                    orig_domain,
                    item.score,
                    item.descendants,
                    item.title,
                    item.abstract_text,
                    item.quote,
                    item_date,
                    submitted_ts,
                    now_ts,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn ingest_papers(
        &self,
        fallback_date: &str,
        items: &[DailyPaperItem],
        now_ts: i64,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for p in items {
            let pub_date = p
                .published_at
                .as_deref()
                .and_then(|s| s.get(0..10))
                .unwrap_or(fallback_date);
            let org_name = p.organization.as_ref().and_then(|o| {
                o.fullname
                    .as_deref()
                    .or(o.name.as_deref())
                    .map(ToString::to_string)
            });
            tx.execute(
                "INSERT INTO papers (
                    paper_id, published_date, title_en, title_zh, summary_en, summary_zh,
                    quote, github_repo, project_page, org_name, upvotes, num_comments,
                    author_participating, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                ON CONFLICT(paper_id) DO UPDATE SET
                    title_zh = COALESCE(excluded.title_zh, papers.title_zh),
                    summary_zh = COALESCE(excluded.summary_zh, papers.summary_zh),
                    quote = COALESCE(excluded.quote, papers.quote),
                    github_repo = COALESCE(excluded.github_repo, papers.github_repo),
                    project_page = COALESCE(excluded.project_page, papers.project_page),
                    org_name = COALESCE(excluded.org_name, papers.org_name),
                    upvotes = MAX(excluded.upvotes, papers.upvotes),
                    num_comments = MAX(excluded.num_comments, papers.num_comments),
                    author_participating = MAX(excluded.author_participating, papers.author_participating),
                    updated_at = excluded.updated_at",
                params![
                    p.paper.id,
                    pub_date,
                    p.title,
                    p.translated_title,
                    p.summary,
                    p.translated_summary,
                    p.quote,
                    p.paper.github_repo,
                    p.paper.project_page,
                    org_name,
                    p.paper.upvotes,
                    p.num_comments,
                    i64::from(p.is_author_participating),
                    now_ts,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn apply_story_detail(
        &self,
        detail: &ParsedStoryDetail,
        etag: Option<&str>,
        mature_hours: i64,
        now_ts: i64,
    ) -> Result<HydrationState> {
        let existing = self.get_story(detail.id)?;
        let existing_ts = existing.as_ref().and_then(|s| s.submitted_ts);

        let has_comments = detail.comments_md.is_some();
        let is_mature = is_story_mature(
            existing_ts,
            detail.submitted_date.as_deref(),
            mature_hours,
            now_ts,
        );

        let next_state = if has_comments && is_mature {
            HydrationState::Sealed
        } else {
            HydrationState::SummaryReady
        };

        let fallback_date = detail
            .submitted_date
            .clone()
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string());

        // Without comments the story stays due, but queues behind those that have waited longer.
        let retry_at = if has_comments {
            now_ts + 900
        } else {
            let edition = existing
                .as_ref()
                .map_or(&fallback_date, |s| &s.first_seen_date);
            next_translation_check(edition, 0, now_ts)
        };

        self.conn.execute(
            "INSERT INTO stories (
                id, first_seen_date, edition_slot, edition_rank, author,
                orig_url, orig_domain, score, comments_count,
                title_en, title_zh, summary_zh, key_quote, comments_md,
                etag, hydration_state, next_retry_at, submitted_date, updated_at
            ) VALUES (?1, ?2, 99, 999, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
            ON CONFLICT(id) DO UPDATE SET
                author = COALESCE(excluded.author, stories.author),
                orig_url = COALESCE(stories.orig_url, excluded.orig_url),
                orig_domain = COALESCE(stories.orig_domain, excluded.orig_domain),
                score = MAX(excluded.score, stories.score),
                comments_count = MAX(excluded.comments_count, stories.comments_count),
                title_en = COALESCE(excluded.title_en, stories.title_en),
                title_zh = COALESCE(stories.title_zh, excluded.title_zh),
                summary_zh = CASE WHEN excluded.summary_zh IS NOT NULL AND excluded.summary_zh != '' THEN excluded.summary_zh ELSE stories.summary_zh END,
                key_quote = COALESCE(excluded.key_quote, stories.key_quote),
                comments_md = COALESCE(excluded.comments_md, stories.comments_md),
                etag = COALESCE(excluded.etag, stories.etag),
                hydration_state = MAX(excluded.hydration_state, stories.hydration_state),
                next_retry_at = excluded.next_retry_at,
                submitted_date = COALESCE(excluded.submitted_date, stories.submitted_date),
                updated_at = excluded.updated_at",
            params![
                detail.id,
                fallback_date,
                detail.author,
                detail.orig_url,
                detail.orig_domain,
                detail.score,
                detail.comments_count,
                detail.original_title,
                detail.title,
                detail.summary,
                detail.key_quote,
                detail.comments_md,
                etag,
                next_state as i64,
                retry_at,
                detail.submitted_date,
                now_ts,
            ],
        )?;

        Ok(next_state)
    }

    pub fn record_story_not_modified(&self, id: i64, mature_hours: i64, now_ts: i64) -> Result<()> {
        if let Some(story) = self.get_story(id)? {
            let is_mature = is_story_mature(
                story.submitted_ts,
                story
                    .submitted_date
                    .as_deref()
                    .or(Some(story.first_seen_date.as_str())),
                mature_hours,
                now_ts,
            );
            let new_state = if story.comments_md.is_some() && is_mature {
                HydrationState::Sealed as i64
            } else {
                story.hydration_state as i64
            };
            let retry_at = if story.comments_md.is_some() {
                now_ts + 900
            } else {
                next_translation_check(&story.first_seen_date, 900, now_ts)
            };
            self.conn.execute(
                "UPDATE stories SET hydration_state = ?2, next_retry_at = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, new_state, retry_at, now_ts],
            )?;
        }
        Ok(())
    }

    pub fn record_story_not_found(&self, id: i64, now_ts: i64) -> Result<()> {
        if let Some(story) = self.get_story(id)? {
            let retry_at = next_translation_check(&story.first_seen_date, 900, now_ts);
            self.record_story_404_backoff(id, retry_at - now_ts, now_ts)?;
        }
        Ok(())
    }

    pub fn record_story_404_backoff(&self, id: i64, backoff_secs: i64, now_ts: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE stories SET next_retry_at = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, now_ts + backoff_secs, now_ts],
        )?;
        Ok(())
    }

    /// Caches Algolia-derived data strictly inside `algolia_cache` as JSON, never in `stories`.
    pub fn save_algolia_cache<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        now_ts: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO algolia_cache (cache_key, bundle_json, fetched_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET
               bundle_json = excluded.bundle_json,
               fetched_at = excluded.fetched_at",
            params![key, serde_json::to_string(value)?, now_ts],
        )?;
        Ok(())
    }

    /// Loads a cached value together with the timestamp it was fetched at.
    pub fn load_algolia_cache<T: DeserializeOwned>(&self, key: &str) -> Result<Option<(T, i64)>> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT bundle_json, fetched_at FROM algolia_cache WHERE cache_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((raw, fetched_at)) => Ok(Some((serde_json::from_str(&raw)?, fetched_at))),
            None => Ok(None),
        }
    }

    /// Records the `today.md` expand checkbox. Only a genuine `user_checked` `0 -> 1` transition
    /// auto-bookmarks the story, so un-bookmarking it in `saved.md` while `today.md` still shows `[x]`
    /// never resurrects the bookmark on the next reconcile.
    pub fn set_user_checked(&self, id: i64, checked: bool) -> Result<()> {
        if checked {
            // SQLite evaluates every SET expression against the pre-update row values.
            self.conn.execute(
                "UPDATE stories SET
                    bookmarked = CASE WHEN user_checked = 0 THEN 1 ELSE bookmarked END,
                    user_checked = 1
                 WHERE id = ?1",
                params![id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE stories SET user_checked = 0 WHERE id = ?1",
                params![id],
            )?;
        }
        Ok(())
    }

    /// Lists IDs of checked (`user_checked = 1`) stories whose Zeli comments had not materialized yet
    /// when first checked (`comments_md IS NULL`) and whose retry cooldown has elapsed, so scheduled
    /// refreshes automatically backfill them even when the user hasn't re-edited `today.md`.
    /// Checked stories still waiting for comments, longest-waiting first, so stories that never get
    /// comments cannot keep the others out of the batch.
    pub fn list_pending_checked_story_ids(&self, now_ts: i64, limit: usize) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM stories
             WHERE user_checked = 1
               AND comments_md IS NULL
               AND hydration_state < 2
               AND next_retry_at <= ?1
             ORDER BY next_retry_at ASC, first_seen_date DESC, id DESC
             LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(params![now_ts, limit as i64], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn set_bookmarked(&self, id: i64, bookmarked: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE stories SET bookmarked = ?2 WHERE id = ?1",
            params![id, i64::from(bookmarked)],
        )?;
        Ok(())
    }

    /// IDs of every bookmarked story (used to keep `archive/*.md` files that still hold bookmarks).
    pub fn bookmarked_story_ids(&self) -> Result<HashSet<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM stories WHERE bookmarked = 1")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<HashSet<i64>, _>>()?;
        Ok(ids)
    }

    pub fn list_bookmarked_stories(&self) -> Result<Vec<StoryRecord>> {
        let sql = format!(
            "SELECT {STORY_SELECT_COLS} FROM stories WHERE bookmarked = 1 ORDER BY first_seen_date DESC, score DESC, id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map([], row_to_story)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.attach_original_comments(&mut rows);
        Ok(rows)
    }

    pub fn get_story(&self, id: i64) -> Result<Option<StoryRecord>> {
        let sql = format!("SELECT {STORY_SELECT_COLS} FROM stories WHERE id = ?1");
        self.conn
            .query_row(&sql, params![id], row_to_story)
            .optional()
            .map_err(Into::into)
    }

    pub fn list_stories_for_date(&self, date: &str) -> Result<Vec<StoryRecord>> {
        let sql = format!(
            "SELECT {STORY_SELECT_COLS}
             FROM stories
             WHERE first_seen_date = ?1 AND edition_slot >= 0 AND edition_slot < 99
             ORDER BY CASE WHEN edition_slot = 0 THEN 90 ELSE edition_slot END ASC, edition_rank ASC, id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params![date], row_to_story)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.attach_original_comments(&mut rows);
        Ok(rows)
    }

    fn attach_original_comments(&self, stories: &mut [StoryRecord]) {
        for s in stories {
            if s.comments_md.is_none() && (s.user_checked || s.bookmarked) {
                s.original_comments_md = self
                    .original_comments(s.id)
                    .map(|(md, _)| md)
                    .filter(|md| !md.is_empty());
            }
        }
    }

    /// Untranslated comments cached for a story and when they were fetched; empty text means the
    /// thread had none worth showing. An unreadable cache row is simply a miss.
    pub fn original_comments(&self, id: i64) -> Option<(String, i64)> {
        self.load_algolia_cache(&format!("{THREAD_KEY}{id}"))
            .ok()
            .flatten()
    }

    pub fn save_original_comments(&self, id: i64, md: &str, now_ts: i64) -> Result<()> {
        self.save_algolia_cache(&format!("{THREAD_KEY}{id}"), &md, now_ts)
    }

    /// Ticked stories that have no translated comments yet but may still get them.
    pub fn count_waiting_stories(&self) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM stories
                 WHERE user_checked = 1 AND comments_md IS NULL AND next_retry_at < ?1",
                [NEVER],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// Oldest and newest `published_date` of the stored Daily Papers.
    pub fn paper_date_range(&self) -> Result<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT MIN(published_date), MAX(published_date) FROM papers",
                [],
                |r| Ok(r.get::<_, Option<String>>(0)?.zip(r.get(1)?)),
            )
            .map_err(Into::into)
    }

    pub fn list_papers_for_date(&self, date: &str, limit: usize) -> Result<Vec<PaperRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT paper_id, published_date, title_en, title_zh, summary_en, summary_zh,
                    quote, github_repo, project_page, org_name, upvotes, num_comments, author_participating
             FROM papers
             WHERE published_date = ?1
             ORDER BY author_participating DESC, (github_repo IS NOT NULL) DESC, upvotes DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![date, limit as i64], row_to_paper)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn search_skeptic(
        &self,
        query: &str,
        lookback_days: u32,
        limit: usize,
    ) -> Result<Vec<SkepticHit>> {
        let tokens = split_search_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let cutoff_date = cutoff_date(lookback_days);

        let all_query_tokens = tokens.clone();
        let (trigram_tokens, short_tokens): (Vec<String>, Vec<String>) =
            tokens.into_iter().partition(|t| t.chars().count() >= 3);

        let mut candidates: Vec<(StoryRecord, f64)> = Vec::new();

        // Short (< 3 char) tokens cannot use the trigram index, so they are pushed down as
        // `LIKE ... ESCAPE '\'` predicates BEFORE the SQL `LIMIT`; otherwise long multi-month windows
        // could fill the candidate set with rows that the short tokens later reject.
        let short_like_patterns: Vec<String> = short_tokens
            .iter()
            .map(|t| format!("%{}%", escape_sql_like(&t.to_lowercase())))
            .collect();

        if !trigram_tokens.is_empty() {
            let fts_expr = trigram_tokens
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");

            let short_clause =
                like_all_clause(&story_haystack_sql("s."), 3, short_like_patterns.len());

            // ORDER BY `s.first_seen_date DESC, raw_bm25 ASC, s.comments_count DESC` guarantees recent
            // high-signal matches are never starved out by 6-month-old low-rowid rows. The pool is wider
            // than the final result because SQL matching is substring-only: ASCII word-boundary checks in
            // Rust then drop in-word hits (`zed` in "Personalized") that would otherwise crowd it out.
            let sql = format!(
                "SELECT s.id, s.first_seen_date, s.edition_slot, s.edition_rank, s.pinned_bucket, s.author, s.story_type,
                        s.orig_url, s.orig_domain, s.score, s.comments_count, s.title_en, s.title_zh,
                        s.summary_en, s.summary_zh, s.key_quote, s.comments_md, s.etag,
                        s.hydration_state, s.next_retry_at, s.user_checked, s.submitted_date,
                        s.submitted_ts, s.bookmarked, s.top_rebuttal_md,
                        bm25(stories_fts, 3.0, 3.0, 2.5, 1.2, 1.2, 1.5, 1.8) AS raw_bm25
                 FROM stories_fts
                 JOIN stories s ON s.id = stories_fts.rowid
                 WHERE stories_fts MATCH ?1 AND s.first_seen_date >= ?2 AND s.edition_slot >= 0{short_clause}
                 ORDER BY s.first_seen_date DESC, raw_bm25 ASC, s.comments_count DESC
                 LIMIT {SKEPTIC_CANDIDATE_POOL}"
            );
            let mut bind: Vec<String> = vec![fts_expr, cutoff_date];
            bind.extend(short_like_patterns);

            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
                let story = row_to_story(r)?;
                let bm25_val: f64 = r.get(25)?;
                Ok((story, bm25_val.abs().max(0.1)))
            })?;

            for item in rows {
                let (story, rel) = item?;
                if matches_all_tokens(&story, &all_query_tokens) {
                    candidates.push((story, rel));
                }
            }
        } else {
            let short_clause =
                like_all_clause(&story_haystack_sql(""), 2, short_like_patterns.len());
            let sql = format!(
                "SELECT {STORY_SELECT_COLS}
                 FROM stories
                 WHERE first_seen_date >= ?1 AND edition_slot >= 0{short_clause}
                 ORDER BY first_seen_date DESC, comments_count DESC, score DESC
                 LIMIT {SKEPTIC_CANDIDATE_POOL}"
            );
            let mut bind: Vec<String> = vec![cutoff_date];
            bind.extend(short_like_patterns);
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(bind.iter()), row_to_story)?;
            for item in rows {
                let story = item?;
                if matches_all_tokens(&story, &all_query_tokens) {
                    candidates.push((story, 1.0));
                }
            }
        }

        let q_lower = query.trim().to_lowercase();
        let all_tokens = split_search_tokens(query);
        let mut hits: Vec<SkepticHit> = candidates
            .into_iter()
            .map(|(story, rel)| {
                let title_hay = format!(
                    "{} {} {}",
                    story.title_en.as_deref().unwrap_or(""),
                    story.title_zh.as_deref().unwrap_or(""),
                    story.orig_domain.as_deref().unwrap_or("")
                )
                .to_lowercase();
                let title_domain_boost = if contains_token_bounded(&title_hay, &q_lower)
                    || (!all_tokens.is_empty()
                        && all_tokens
                            .iter()
                            .all(|t| contains_token_bounded(&title_hay, &t.to_lowercase())))
                {
                    2.2
                } else {
                    1.0
                };

                let comments_factor = (2.0 + (story.comments_count.max(0) as f64)).ln();
                let ratio_factor = 1.0 + 1.5 * story.controversy_ratio();
                let skeptic_score = rel * title_domain_boost * comments_factor * ratio_factor;
                SkepticHit {
                    story,
                    skeptic_score,
                }
            })
            .collect();

        hits.sort_by(|a, b| {
            b.skeptic_score
                .partial_cmp(&a.skeptic_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Lists recent radar stories with `only_show`, `only_ratioed` and `topic` filters pushed down into
    /// SQL before `LIMIT`, so 14–365 day windows are never truncated by unrelated front-page rows.
    pub fn search_radar_stories(
        &self,
        topic: Option<&str>,
        only_show: bool,
        only_ratioed: bool,
        lookback_days: u32,
        limit: usize,
    ) -> Result<Vec<StoryRecord>> {
        let cutoff_date = cutoff_date(lookback_days);
        let tokens = topic.map(split_search_tokens).unwrap_or_default();

        let mut where_sql = String::from("first_seen_date >= ?1 AND edition_slot >= 0");
        if only_show {
            where_sql.push_str(
                " AND (story_type = 'show'
                       OR substr(COALESCE(title_en, ''), 1, 8) = 'Show HN:'
                       OR substr(COALESCE(title_zh, ''), 1, 7) = 'Show HN'
                       OR substr(COALESCE(orig_domain, ''), 1, 11) = 'github.com/')",
            );
        }
        if only_ratioed {
            where_sql.push_str(
                " AND comments_count >= 20
                  AND (CAST(comments_count AS REAL) / MAX(score, 15)) >= 0.60",
            );
        }
        where_sql.push_str(&like_all_clause(&story_haystack_sql(""), 2, tokens.len()));

        let sql = format!(
            "SELECT {STORY_SELECT_COLS}
             FROM stories
             WHERE {where_sql}
             ORDER BY first_seen_date DESC, score DESC
             LIMIT {SKEPTIC_CANDIDATE_POOL}"
        );
        let mut bind: Vec<String> = vec![cutoff_date];
        bind.extend(
            tokens
                .iter()
                .map(|t| format!("%{}%", escape_sql_like(&t.to_lowercase()))),
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind.iter()), row_to_story)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        // Unicode-aware re-check with ASCII word boundaries (SQLite `LIKE` is substring-only).
        let mut filtered: Vec<StoryRecord> = rows
            .into_iter()
            .filter(|s| matches_all_tokens(s, &tokens))
            .collect();
        // Stories about the topic come before those that only mention it; newest first within each.
        filtered.sort_by_key(|s| !title_matches_all_tokens(s, &tokens));
        filtered.truncate(limit);
        Ok(filtered)
    }

    /// Radar paper search: matches titles, summaries and `github_repo` (word-boundary aware).
    pub fn search_radar_papers(
        &self,
        topic: Option<&str>,
        lookback_days: u32,
        limit: usize,
    ) -> Result<Vec<PaperRecord>> {
        self.search_papers(topic, lookback_days, limit, true)
    }

    /// Papers cross-referenced by `audit`: only titles (en / zh) and `github_repo` are matched, so a
    /// summary that merely mentions a test system ("evaluated on Ubuntu") never attaches a paper.
    pub fn search_related_papers(
        &self,
        subject: &str,
        lookback_days: u32,
        limit: usize,
    ) -> Result<Vec<PaperRecord>> {
        self.search_papers(Some(subject), lookback_days, limit, false)
    }

    fn search_papers(
        &self,
        topic: Option<&str>,
        lookback_days: u32,
        limit: usize,
        include_summary: bool,
    ) -> Result<Vec<PaperRecord>> {
        let cutoff_date = cutoff_date(lookback_days);
        let tokens = topic.map(split_search_tokens).unwrap_or_default();
        let haystack = if include_summary {
            "LOWER(COALESCE(title_en,'') || ' ' || COALESCE(title_zh,'') || ' ' || \
             COALESCE(summary_en,'') || ' ' || COALESCE(summary_zh,'') || ' ' || \
             COALESCE(github_repo,''))"
        } else {
            "LOWER(COALESCE(title_en,'') || ' ' || COALESCE(title_zh,'') || ' ' || \
             COALESCE(github_repo,''))"
        };
        let topic_clause = like_all_clause(haystack, 2, tokens.len());
        let sql = format!(
            "SELECT paper_id, published_date, title_en, title_zh, summary_en, summary_zh,
                    quote, github_repo, project_page, org_name, upvotes, num_comments, author_participating
             FROM papers
             WHERE published_date >= ?1{topic_clause}
             ORDER BY author_participating DESC, (github_repo IS NOT NULL) DESC, upvotes DESC
             LIMIT {SKEPTIC_CANDIDATE_POOL}"
        );
        let mut bind: Vec<String> = vec![cutoff_date];
        bind.extend(
            tokens
                .iter()
                .map(|t| format!("%{}%", escape_sql_like(&t.to_lowercase()))),
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind.iter()), row_to_paper)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut out: Vec<PaperRecord> = rows
            .into_iter()
            .filter(|p| {
                if tokens.is_empty() {
                    return true;
                }
                let (sum_en, sum_zh) = if include_summary {
                    (
                        p.summary_en.as_deref().unwrap_or(""),
                        p.summary_zh.as_deref().unwrap_or(""),
                    )
                } else {
                    ("", "")
                };
                let hay = format!(
                    "{} {} {} {} {}",
                    p.title_en,
                    p.title_zh.as_deref().unwrap_or(""),
                    sum_en,
                    sum_zh,
                    p.github_repo.as_deref().unwrap_or("")
                )
                .to_lowercase();
                tokens
                    .iter()
                    .all(|t| contains_token_bounded(&hay, &t.to_lowercase()))
            })
            .collect();
        out.truncate(limit);
        Ok(out)
    }

    pub fn collect_diagnostics(&self) -> Result<StoreDiagnostics> {
        let (
            total_stories,
            bilingual_stories,
            digest_only_stories,
            summary_ready_stories,
            sealed_stories,
            bookmarked_stories,
            oldest_story_date,
            latest_story_date,
        ) = self.conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN title_en IS NOT NULL AND title_zh IS NOT NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN hydration_state = 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN hydration_state = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN hydration_state = 2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN bookmarked = 1 THEN 1 ELSE 0 END), 0),
                MIN(first_seen_date),
                MAX(first_seen_date)
             FROM stories
             WHERE edition_slot >= 0",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )?;

        let total_papers: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM papers", [], |r| r.get(0))?;
        let algolia_cache_entries: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM algolia_cache", [], |r| r.get(0))?;

        let mut stmt = self.conn.prepare(
            "SELECT endpoint, last_fetched_at, etag, last_digest_date
             FROM endpoint_state
             ORDER BY endpoint ASC",
        )?;
        let endpoints = stmt
            .query_map([], |r| {
                Ok(EndpointPollInfo {
                    endpoint: r.get(0)?,
                    last_fetched_at: r.get(1)?,
                    etag: r.get(2)?,
                    last_digest_date: r.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(StoreDiagnostics {
            total_stories,
            bilingual_stories,
            digest_only_stories,
            summary_ready_stories,
            sealed_stories,
            bookmarked_stories,
            total_papers,
            algolia_cache_entries,
            oldest_story_date,
            latest_story_date,
            endpoints,
        })
    }

    /// Prunes cold unbookmarked stories, clears matching `synced_digests` flags so historical dates
    /// remain re-fetchable on demand, prunes old papers & Algolia cache, and checkpoints WAL.
    pub fn prune_old_records(&mut self, keep_days: u32, now_ts: i64) -> Result<PruneStats> {
        let clamped_days = keep_days.max(7);
        let cutoff_date = cutoff_date(clamped_days);
        let cache_cutoff_ts = now_ts - 7 * 86_400;

        let tx = self.conn.transaction()?;
        let stories_deleted = tx.execute(
            "DELETE FROM stories WHERE first_seen_date < ?1 AND bookmarked = 0",
            params![cutoff_date],
        )?;
        let digests_deleted = tx.execute(
            "DELETE FROM synced_digests WHERE date < ?1",
            params![cutoff_date],
        )?;
        let papers_deleted = tx.execute(
            "DELETE FROM papers WHERE published_date < ?1",
            params![cutoff_date],
        )?;
        let algolia_cache_deleted = tx.execute(
            // Saved stories keep the only comments they have.
            "DELETE FROM algolia_cache WHERE fetched_at < ?1 AND cache_key NOT IN
                (SELECT ?2 || id FROM stories WHERE bookmarked = 1 AND comments_md IS NULL)",
            params![cache_cutoff_ts, THREAD_KEY],
        )?;
        tx.commit()?;

        let _ = self.conn.execute_batch(
            "INSERT INTO stories_fts(stories_fts) VALUES('optimize');
                 PRAGMA wal_checkpoint(TRUNCATE);
                 PRAGMA optimize;",
        );

        Ok(PruneStats {
            stories_deleted,
            digests_deleted,
            papers_deleted,
            algolia_cache_deleted,
        })
    }
}

/// `today - days` as `YYYY-MM-DD`. Absurdly large windows are capped instead of overflowing chrono.
fn cutoff_date(days: u32) -> String {
    (Utc::now().date_naive() - chrono::Duration::days(i64::from(days.min(MAX_LOOKBACK_DAYS))))
        .format("%Y-%m-%d")
        .to_string()
}

fn ensure_table_column(
    conn: &Connection,
    table: &str,
    col_name: &str,
    col_def: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    if !existing.contains(col_name) {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {col_name} {col_def};"
        ))?;
    }
    Ok(())
}

fn row_to_story(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoryRecord> {
    Ok(StoryRecord {
        id: r.get(0)?,
        first_seen_date: r.get(1)?,
        edition_slot: r.get(2)?,
        edition_rank: r.get(3)?,
        pinned_bucket: r.get(4)?,
        author: r.get(5)?,
        story_type: r.get(6)?,
        orig_url: r.get(7)?,
        orig_domain: r.get(8)?,
        score: r.get(9)?,
        comments_count: r.get(10)?,
        title_en: r.get(11)?,
        title_zh: r.get(12)?,
        summary_en: r.get(13)?,
        summary_zh: r.get(14)?,
        key_quote: r.get(15)?,
        comments_md: r.get(16)?,
        etag: r.get(17)?,
        hydration_state: HydrationState::from_i64(r.get(18)?),
        next_retry_at: r.get(19)?,
        user_checked: r.get::<_, i64>(20)? != 0,
        submitted_date: r.get(21)?,
        submitted_ts: r.get(22)?,
        bookmarked: r.get::<_, i64>(23)? != 0,
        top_rebuttal_md: r.get(24)?,
        original_comments_md: None,
    })
}

fn row_to_paper(r: &rusqlite::Row<'_>) -> rusqlite::Result<PaperRecord> {
    Ok(PaperRecord {
        paper_id: r.get(0)?,
        published_date: r.get(1)?,
        title_en: r.get(2)?,
        title_zh: r.get(3)?,
        summary_en: r.get(4)?,
        summary_zh: r.get(5)?,
        quote: r.get(6)?,
        github_repo: r.get(7)?,
        project_page: r.get(8)?,
        org_name: r.get(9)?,
        upvotes: r.get(10)?,
        num_comments: r.get(11)?,
        author_participating: r.get::<_, i64>(12)? != 0,
    })
}

pub fn split_search_tokens(query: &str) -> Vec<String> {
    let trimmed = query.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);

    without_scheme
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '/' | ':'
                )
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// SQL expression lower-casing the searchable story columns (optionally `alias.`-prefixed).
fn story_haystack_sql(alias: &str) -> String {
    format!(
        "LOWER(COALESCE({a}title_en,'') || ' ' || COALESCE({a}title_zh,'') || ' ' || \
         COALESCE({a}orig_domain,'') || ' ' || COALESCE({a}summary_en,'') || ' ' || \
         COALESCE({a}summary_zh,'') || ' ' || COALESCE({a}key_quote,'') || ' ' || \
         COALESCE({a}comments_md,''))",
        a = alias
    )
}

/// Builds ` AND <haystack> LIKE ?N ESCAPE '\'` for `count` consecutive positional parameters
/// starting at `first_param`.
fn like_all_clause(haystack_sql: &str, first_param: usize, count: usize) -> String {
    let mut out = String::new();
    for i in 0..count {
        out.push_str(&format!(
            " AND {haystack_sql} LIKE ?{} ESCAPE '\\'",
            first_param + i
        ));
    }
    out
}

pub fn escape_sql_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Candidate rows fetched from SQL before Rust-side word-boundary filtering and ranking.
const SKEPTIC_CANDIDATE_POOL: usize = 400;

fn title_matches_all_tokens(story: &StoryRecord, tokens: &[String]) -> bool {
    let title = format!(
        "{} {} {}",
        story.title_en.as_deref().unwrap_or(""),
        story.title_zh.as_deref().unwrap_or(""),
        story.orig_domain.as_deref().unwrap_or("")
    )
    .to_lowercase();
    tokens
        .iter()
        .all(|t| contains_token_bounded(&title, &t.to_lowercase()))
}

fn matches_all_tokens(story: &StoryRecord, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {} {}",
        story.title_en.as_deref().unwrap_or(""),
        story.title_zh.as_deref().unwrap_or(""),
        story.orig_domain.as_deref().unwrap_or(""),
        story.summary_en.as_deref().unwrap_or(""),
        story.summary_zh.as_deref().unwrap_or(""),
        story.key_quote.as_deref().unwrap_or(""),
        story.comments_md.as_deref().unwrap_or("")
    )
    .to_lowercase();
    tokens
        .iter()
        .all(|t| contains_token_bounded(&haystack, &t.to_lowercase()))
}

/// Word-boundary aware containment for search tokens (both arguments already lower-cased).
///
/// When a token starts (ends) with an ASCII letter or digit, the character right before (after) the
/// match must NOT be ASCII alphanumeric. This rejects in-word hits such as `uv` in "Vesuvius",
/// `go` in "ago", `bun` in "Ubuntu" or `nix` in "Unix", while keeping `Nix` in "绕过Nix评估",
/// `bun` in "bun.sh" and `zed` in "github.com/zed-industries/zed". Pure CJK tokens keep plain
/// substring matching.
pub fn contains_token_bounded(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    let check_start = token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let check_end = token
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if !check_start && !check_end {
        return haystack.contains(token);
    }
    haystack.match_indices(token).any(|(idx, m)| {
        let before_ok = !check_start
            || !haystack[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        let after_ok = !check_end
            || !haystack[idx + m.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        before_ok && after_ok
    })
}

pub fn is_story_mature(
    submitted_ts: Option<i64>,
    submitted_date: Option<&str>,
    mature_hours: i64,
    now_ts: i64,
) -> bool {
    if let Some(ts) = submitted_ts.filter(|&t| t > 0) {
        return (now_ts - ts) >= mature_hours.saturating_mul(3600);
    }
    let Some(date_str) = submitted_date else {
        return false;
    };
    let Ok(parsed) = NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d") else {
        return false;
    };
    let Some(end_of_day) = parsed.and_hms_opt(23, 59, 59) else {
        return false;
    };
    let conservative_ts = end_of_day.and_utc().timestamp();
    (now_ts - conservative_ts) >= mature_hours.saturating_mul(3600)
}
