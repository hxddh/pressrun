use std::io::Read;
use std::time::Duration;

use chrono::Utc;

use crate::algolia::fetch_thread_comments;
use crate::config::{AppConfig, APP_NAME};
use crate::daemon::is_shutdown_requested;
use crate::db::{HydrationState, Store, StoryRecord};
use crate::error::{PressrunError, Result};
use crate::parser::{
    parse_daily_papers_json, parse_digest_md, parse_hn_content_json, parse_story_md,
};

pub const MAX_HTTP_BODY_BYTES: u64 = 8 * 1024 * 1024;

pub const SHOW_FEED: &str = "/api/hn-content?type=show&locale=zh";
pub const SHOW_TTL_SECS: i64 = 900;
pub const PAPERS_FEED: &str = "/api/daily-papers-content?locale=zh";
pub const PAPERS_TTL_SECS: i64 = 3_600;

/// How far back [`ZeliClient::settle_recent_days`] looks. Matches the minimum `prune` retention, so
/// it never downloads days that `prune` just removed.
pub const SETTLE_WINDOW_DAYS: i64 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    Ok { body: String, etag: Option<String> },
    NotModified,
    NotFound,
}

/// Reads an HTTP body up to `max_bytes` into raw bytes BEFORE UTF-8 validation so an oversized
/// response sliced mid-codepoint always reports a clear byte-cap error instead of a bogus UTF-8 error.
pub fn read_bounded_utf8_body<R: Read>(reader: R, max_bytes: u64, url: &str) -> Result<String> {
    let mut bytes = Vec::new();
    ShutdownAwareReader { inner: reader }
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| PressrunError::Http(format!("Failed reading body from {url}: {e}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(PressrunError::Http(format!(
            "Response from {url} exceeded {max_bytes} bytes cap"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|e| PressrunError::Http(format!("Invalid UTF-8 body from {url}: {e}")))
}

/// Connection-pooled HTTP client loading OS native root certificates once at startup and reusing
/// HTTP/1.1 Keep-Alive TLS sessions across Zeli and Algolia requests.
#[derive(Clone)]
pub struct ZeliClient {
    base_url: String,
    user_agent: String,
    fast_timeout_ms: u64,
    sync_agent: ureq::Agent,
    fast_agent: ureq::Agent,
}

impl ZeliClient {
    pub fn new(cfg: &AppConfig) -> Result<Self> {
        cfg.validate_user_agent()?;
        let sync_ms = cfg.sync_timeout_ms.max(500);
        let fast_ms = cfg.mcp_hydration_timeout_ms.max(250);

        let builder = || match proxy_from_env().filter(|_| cfg.base_url.starts_with("https://")) {
            Some(proxy) => ureq::AgentBuilder::new().proxy(proxy),
            None => ureq::AgentBuilder::new(),
        };
        let sync_agent = builder()
            .timeout_connect(Duration::from_millis(sync_ms))
            .timeout_read(Duration::from_millis(sync_ms))
            .timeout(Duration::from_millis(sync_ms.saturating_add(500)))
            .build();

        let fast_agent = builder()
            .timeout_connect(Duration::from_millis(fast_ms))
            .timeout_read(Duration::from_millis(fast_ms))
            .timeout(Duration::from_millis(fast_ms.saturating_add(400)))
            .build();

        Ok(Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            user_agent: cfg.user_agent.clone(),
            fast_timeout_ms: fast_ms,
            sync_agent,
            fast_agent,
        })
    }

    pub fn fast_agent(&self) -> &ureq::Agent {
        &self.fast_agent
    }

    /// The most-discussed untranslated comments of a thread, via Algolia.
    pub fn fetch_original_comments(
        &self,
        cfg: &AppConfig,
        story_id: i64,
        timeout_ms: u64,
    ) -> Result<String> {
        fetch_thread_comments(
            &self.sync_agent,
            &cfg.algolia_base_url,
            &self.user_agent,
            story_id,
            Duration::from_millis(timeout_ms),
        )
    }

    fn agent_for_timeout(&self, timeout_ms: u64) -> &ureq::Agent {
        if timeout_ms <= self.fast_timeout_ms {
            &self.fast_agent
        } else {
            &self.sync_agent
        }
    }

    pub fn fetch_path(
        &self,
        path: &str,
        if_none_match: Option<&str>,
        timeout_ms: u64,
    ) -> Result<FetchOutcome> {
        let url = format!("{}{}", self.base_url, path);
        let agent = self.agent_for_timeout(timeout_ms);

        let mut req = agent.get(&url).set("User-Agent", &self.user_agent);
        if let Some(tag) = if_none_match {
            if !tag.is_empty() {
                req = req.set("If-None-Match", tag);
            }
        }

        match req.call() {
            Ok(resp) => {
                if resp.status() == 304 {
                    return Ok(FetchOutcome::NotModified);
                }
                let etag = resp.header("ETag").map(ToString::to_string);
                let body = read_bounded_utf8_body(resp.into_reader(), MAX_HTTP_BODY_BYTES, &url)?;
                Ok(FetchOutcome::Ok { body, etag })
            }
            Err(ureq::Error::Status(304, _)) => Ok(FetchOutcome::NotModified),
            Err(ureq::Error::Status(404, _)) => Ok(FetchOutcome::NotFound),
            Err(ureq::Error::Status(code, resp)) => {
                let mut raw = Vec::new();
                let _ = resp.into_reader().take(512).read_to_end(&mut raw);
                let snippet = String::from_utf8_lossy(&raw);
                Err(PressrunError::Http(format!(
                    "HTTP {code} from {url}: {}",
                    snippet.chars().take(120).collect::<String>()
                )))
            }
            Err(ureq::Error::Transport(t)) => Err(PressrunError::Http(format!(
                "Transport error on {url}: {t}"
            ))),
        }
    }

    pub fn sync_day(
        &self,
        store: &Store,
        cfg: &AppConfig,
        target_date: Option<&str>,
        force: bool,
    ) -> Result<String> {
        self.sync_day_with_timeout(store, target_date, force, cfg.sync_timeout_ms)
    }

    /// [`Self::sync_day`] with an explicit per-request timeout (MCP passes the short
    /// `mcp_hydration_timeout_ms` so a weak network never blocks the stdio loop for long).
    /// Stops issuing further requests as soon as a `SIGTERM` / `SIGINT` is pending.
    pub fn sync_day_with_timeout(
        &self,
        store: &Store,
        target_date: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> Result<String> {
        let now_ts = Utc::now().timestamp();
        let today_utc = Utc::now().format("%Y-%m-%d").to_string();

        if let Some(date) = target_date.filter(|d| *d != today_utc) {
            // The story list closes with the UTC day, but scores settle during the following day, so
            // a digest is only final (never fetched again) once two UTC midnights have passed.
            let immutable = date < days_before_today(1).as_str();
            let existing_max = store.current_max_digest_slot(date)?;
            let en_done = store.is_any_digest_synced(date, "en")?;
            let zh_done = store.is_any_digest_synced(date, "zh")?;
            // Reuse current slot when completing a partially synced historical date
            let slot = if existing_max >= 1 && (en_done ^ zh_done) {
                existing_max
            } else {
                existing_max + 1
            };

            for (lang, path) in [
                ("en", format!("/digest/{date}.md")),
                ("zh", format!("/zh/digest/{date}.md")),
            ] {
                if !force && store.is_immutable_digest_synced(date, lang)? {
                    continue;
                }
                abort_if_shutdown()?;
                if let FetchOutcome::Ok { body, .. } = self.fetch_path(&path, None, timeout_ms)? {
                    let parsed = parse_digest_md(&body)?;
                    store.ingest_digest_entries(date, lang, &parsed.entries, slot, now_ts)?;
                    store.mark_digest_synced(
                        date,
                        lang,
                        immutable,
                        parsed.entries.len(),
                        now_ts,
                    )?;
                }
            }
            return Ok(date.to_string());
        }

        let mut resolved_date: Option<String> = None;
        let next_today_slot = store.next_edition_slot(&today_utc)?;

        for (lang, path) in [("en", "/digest/latest.md"), ("zh", "/zh/digest/latest.md")] {
            let state = store.get_endpoint_state(path)?;
            let prev_etag = if force {
                None
            } else {
                state.as_ref().and_then(|(_, etag, _)| etag.as_deref())
            };
            let prev_date = state.as_ref().and_then(|(_, _, d)| d.clone());

            let min_interval = if prev_date.as_deref() == Some(today_utc.as_str()) {
                3600
            } else {
                300
            };

            if !force {
                if let Some((last_ts, _, _)) = state {
                    if now_ts - last_ts < min_interval {
                        bump_resolved_date(&mut resolved_date, prev_date);
                        continue;
                    }
                }
            }

            abort_if_shutdown()?;
            match self.fetch_path(path, prev_etag, timeout_ms)? {
                FetchOutcome::Ok { body, etag } => {
                    let parsed = parse_digest_md(&body)?;
                    let feed_date = parsed.date.unwrap_or_else(|| today_utc.clone());
                    let cur_max = store.current_max_digest_slot(&feed_date)?;

                    // If this locale hasn't synced `feed_date` yet while the sibling locale already
                    // established `cur_max >= 1` (either earlier in this loop or before a transient
                    // retry), join `cur_max` instead of inflating `[印次 #2]`!
                    let actual_slot =
                        if prev_date.as_deref() != Some(feed_date.as_str()) && cur_max >= 1 {
                            cur_max
                        } else if feed_date == today_utc {
                            next_today_slot
                        } else {
                            cur_max + 1
                        };

                    store.ingest_digest_entries(
                        &feed_date,
                        lang,
                        &parsed.entries,
                        actual_slot,
                        now_ts,
                    )?;
                    store.record_endpoint_poll_with_date(
                        path,
                        etag.as_deref(),
                        Some(&feed_date),
                        now_ts,
                    )?;
                    // A delayed sibling locale (e.g. the zh feed still serving yesterday right after
                    // `00:00 UTC`) must never drag `today.md` back to an older edition.
                    bump_resolved_date(&mut resolved_date, Some(feed_date));
                }
                FetchOutcome::NotModified => {
                    store.record_endpoint_poll_with_date(
                        path,
                        prev_etag,
                        prev_date.as_deref(),
                        now_ts,
                    )?;
                    bump_resolved_date(&mut resolved_date, prev_date);
                }
                FetchOutcome::NotFound => {}
            }
        }

        if let Some(d) = resolved_date {
            return Ok(d);
        }
        if !store.list_stories_for_date(&today_utc)?.is_empty() {
            return Ok(today_utc);
        }
        Ok(store.latest_digest_story_date()?.unwrap_or(today_utc))
    }

    /// Completes the archive from the dated digests: fetches yesterday once it has closed, any day of
    /// the last [`SETTLE_WINDOW_DAYS`] the daemon missed (laptop asleep, offline), and each day a
    /// second time when its scores are final. Never reaches back before the oldest archived day.
    ///
    /// Returns the dates that were fetched. Failures are logged and retried by the next sync.
    pub fn settle_recent_days(&self, store: &Store, cfg: &AppConfig) -> Result<Vec<String>> {
        let oldest = store.oldest_digest_story_date()?;
        let mut settled = Vec::new();
        for n in 1..=SETTLE_WINDOW_DAYS {
            let date = days_before_today(n);
            if n > 1 && oldest.as_deref().is_none_or(|o| date.as_str() < o) {
                break;
            }
            let is_final = store.is_immutable_digest_synced(&date, "en")?
                && store.is_immutable_digest_synced(&date, "zh")?;
            let is_synced = store.is_any_digest_synced(&date, "en")?
                && store.is_any_digest_synced(&date, "zh")?;
            if is_final || (n == 1 && is_synced) {
                continue;
            }
            if is_shutdown_requested() {
                break;
            }
            if !settled.is_empty() {
                std::thread::sleep(Duration::from_millis(cfg.backfill_delay_ms));
            }
            if let Err(e) = self.sync_day(store, cfg, Some(&date), false) {
                eprintln!("[{APP_NAME}] archive completion warning for {date}: {e}");
                break;
            }
            settled.push(date);
        }
        Ok(settled)
    }

    pub fn sync_radar_feeds(&self, store: &Store, cfg: &AppConfig, force: bool) -> Result<()> {
        self.sync_radar_feeds_with(store, force, RadarFeeds::ALL, cfg.sync_timeout_ms)
    }

    /// Refreshes only the requested radar feeds (each TTL-gated: Show HN 15 min, papers 1 h) using
    /// `timeout_ms` per request.
    pub fn sync_radar_feeds_with(
        &self,
        store: &Store,
        force: bool,
        feeds: RadarFeeds,
        timeout_ms: u64,
    ) -> Result<()> {
        let now_ts = Utc::now().timestamp();
        let today_utc = Utc::now().format("%Y-%m-%d").to_string();

        let show_path = SHOW_FEED;
        if feeds.show && (force || store.should_poll_endpoint(show_path, SHOW_TTL_SECS, now_ts)?) {
            abort_if_shutdown()?;
            let prev_etag = if force {
                None
            } else {
                store.get_endpoint_state(show_path)?.and_then(|(_, e, _)| e)
            };
            match self.fetch_path(show_path, prev_etag.as_deref(), timeout_ms)? {
                FetchOutcome::Ok { body, etag } => {
                    let items = parse_hn_content_json(&body)?;
                    store.ingest_hn_json_items(&today_utc, &items, now_ts)?;
                    store.record_endpoint_poll(show_path, etag.as_deref(), now_ts)?;
                }
                FetchOutcome::NotModified => {
                    store.record_endpoint_poll(show_path, prev_etag.as_deref(), now_ts)?;
                }
                FetchOutcome::NotFound => {}
            }
        }

        let papers_path = PAPERS_FEED;
        if feeds.papers
            && (force || store.should_poll_endpoint(papers_path, PAPERS_TTL_SECS, now_ts)?)
        {
            abort_if_shutdown()?;
            let prev_etag = if force {
                None
            } else {
                store
                    .get_endpoint_state(papers_path)?
                    .and_then(|(_, e, _)| e)
            };
            match self.fetch_path(papers_path, prev_etag.as_deref(), timeout_ms)? {
                FetchOutcome::Ok { body, etag } => {
                    let papers = parse_daily_papers_json(&body)?;
                    store.ingest_papers(&today_utc, &papers, now_ts)?;
                    store.record_endpoint_poll(papers_path, etag.as_deref(), now_ts)?;
                }
                FetchOutcome::NotModified => {
                    store.record_endpoint_poll(papers_path, prev_etag.as_deref(), now_ts)?;
                }
                FetchOutcome::NotFound => {}
            }
        }
        Ok(())
    }

    pub fn hydrate_story(
        &self,
        store: &Store,
        story_id: i64,
        timeout_ms: u64,
        mature_hours: i64,
        force: bool,
    ) -> Result<HydrationState> {
        let existing = store.get_story(story_id)?;
        if let Some(rec) = existing.as_ref().filter(|r| !force && !is_story_due(r)) {
            return Ok(rec.hydration_state);
        }
        let etag = existing.and_then(|r| r.etag).filter(|_| !force);
        let outcome = self.fetch_story(story_id, etag.as_deref(), timeout_ms)?;
        apply_story_outcome(store, story_id, outcome, mature_hours)
    }

    pub(crate) fn fetch_story(
        &self,
        story_id: i64,
        etag: Option<&str>,
        timeout_ms: u64,
    ) -> Result<FetchOutcome> {
        self.fetch_path(&format!("/zh/story/{story_id}.md"), etag, timeout_ms)
    }
}

/// Whether Zeli should be asked for this story now.
pub(crate) fn is_story_due(rec: &StoryRecord) -> bool {
    rec.hydration_state != HydrationState::Sealed && Utc::now().timestamp() >= rec.next_retry_at
}

pub(crate) fn apply_story_outcome(
    store: &Store,
    story_id: i64,
    outcome: FetchOutcome,
    mature_hours: i64,
) -> Result<HydrationState> {
    let now_ts = Utc::now().timestamp();
    match outcome {
        FetchOutcome::Ok { body, etag } => {
            let parsed = parse_story_md(&body)?;
            return store.apply_story_detail(&parsed, etag.as_deref(), mature_hours, now_ts);
        }
        FetchOutcome::NotModified => {
            store.record_story_not_modified(story_id, mature_hours, now_ts)?;
        }
        FetchOutcome::NotFound => store.record_story_not_found(story_id, now_ts)?,
    }
    Ok(store
        .get_story(story_id)?
        .map_or(HydrationState::DigestOnly, |s| s.hydration_state))
}

/// Which radar feeds [`ZeliClient::sync_radar_feeds_with`] should refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadarFeeds {
    pub show: bool,
    pub papers: bool,
}

impl RadarFeeds {
    pub const ALL: Self = Self {
        show: true,
        papers: true,
    };
}

/// The HTTP proxy for `https://` requests. `ureq` would try `ALL_PROXY` first, which is often a
/// `socks5://` address it cannot use next to a working `HTTPS_PROXY`.
fn proxy_from_env() -> Option<ureq::Proxy> {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|url| url.starts_with("http://") || (!url.is_empty() && !url.contains("://")))
        .find_map(|url| ureq::Proxy::new(url).ok())
}

fn days_before_today(n: i64) -> String {
    (Utc::now().date_naive() - chrono::Duration::days(n))
        .format("%Y-%m-%d")
        .to_string()
}

fn abort_if_shutdown() -> Result<()> {
    if is_shutdown_requested() {
        return Err(PressrunError::Http("shutdown requested".into()));
    }
    Ok(())
}

/// Keeps the resolved edition date monotonic across the bilingual `latest.md` feeds:
/// `resolved = max(resolved, candidate)` (ISO `YYYY-MM-DD` strings order lexicographically).
fn bump_resolved_date(resolved: &mut Option<String>, candidate: Option<String>) {
    if let Some(c) = candidate {
        if resolved.as_deref().is_none_or(|r| c.as_str() > r) {
            *resolved = Some(c);
        }
    }
}

/// Wraps an HTTP body reader so a `SIGTERM` / `SIGINT` delivered mid-read (surfacing as `EINTR`
/// now that handlers are installed without `SA_RESTART`) aborts the read instead of being retried.
struct ShutdownAwareReader<R> {
    inner: R,
}

impl<R: Read> Read for ShutdownAwareReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if is_shutdown_requested() {
            return Err(std::io::Error::other("shutdown requested"));
        }
        match self.inner.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted && is_shutdown_requested() => {
                Err(std::io::Error::other("shutdown requested"))
            }
            other => other,
        }
    }
}
