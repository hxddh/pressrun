# Changelog

All notable changes to `pressrun` are documented in this file.

## [0.4.0] - 2026-11-27

### Fixed & Hardened
- **Recency-Ordered FTS5 Candidate Selection**: Added `ORDER BY s.first_seen_date DESC, raw_bm25 ASC, s.comments_count DESC LIMIT 120` on `stories_fts` queries so recent production postmortems are never truncated behind older low-rowid matches over multi-month windows.
- **Strict Zeli / Algolia Cache Isolation**: Isolated `algolia_cache` from `stories` so repeated and `--offline` long-tail queries preserve all multi-comment 2nd-level rebuttals and `Ask HN` comment hits without fabricating non-existent Zeli story URLs.
- **Automatic Deferred Comment Backfill**: Added `hydrate_pending_checked_stories` during scheduled syncs so checked (`[x]`) young posts whose comments were still generating automatically populate on subsequent refreshes without requiring a second manual file edit.
- **Connection-Pooled HTTP & TLS Reuse**: Reused pre-built `ureq::Agent` pools across Zeli and Algolia requests, loading OS root certificates once at startup and keeping HTTP/1.1 TLS 1.3 sessions warm.
- **Graceful Signal Shutdown & Self-Describing Reconcile**: Added `SIGTERM`/`SIGINT` handlers with SQLite WAL checkpoint on exit, `EnvironmentVariables.HOME` in `launchd` plist output, `(YYYY-MM-DD)` header auto-detection in `pressrun reconcile`, `synced_digests` cleanup during `prune`, byte-first HTTP cap checks, nested bracket link parsing, and link-safe Markdown truncation.
- **Pure-HN Default Briefing**: Set `include_papers_in_briefing = false` by default so `today.md` stays a focused Hacker News edition unless Daily Papers rendering is opted in.

## [0.3.0] - 2026-11-27

### Added & Fixed
- Added `pressrun status` (`doctor` alias, `--json`), `pressrun prune --keep-days`, and sticky `saved.md` bookmarks decoupled from `<details>` collapse/expand in `today.md`.
- Added `O_APPEND` descriptor enforcement and UTF-8 newline alignment for `copytruncate` daemon log rotation under macOS `launchd`.
- Added 300s midnight UTC rollover probe throttling, exact `item.time` UTC date assignment and `edition_slot = 0` isolation for `Show HN` radar items, balanced-parenthesis URL parsing, conservative end-of-day `Sealed` maturity checks, 8 MiB MCP/HTTP frame caps, and `tags=comment` `Ask HN` fallback.

## [0.2.0] - 2026-11-27

### Added
- 24h East-Asia morning carryover window, single-instance `flock` daemon lock, wall-clock sleep-aware exponential backoff scheduler, `FSEvents`/Vim rename coalescing, parallel `std::thread::scope` MCP hydration, `Content-Length` + `NDJSON` dual stdio framing, and HN Algolia long-tail + 2nd-level rebuttal fallback.

## [0.1.0] - 2026-11-27

### Added
- Initial single-binary Rust implementation of bilingual Zeli digest ingestion, SQLite WAL + FTS5 `trigram` store, slot-pinned `today.md` movable-type renderer, checkbox lazy hydration, and `stdio` MCP server (`hn_skeptic_audit`, `hn_recent_radar`).
