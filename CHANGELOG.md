# Changelog

All notable changes to `pressrun` are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.4.1] - 2026-11-27

A convergence release: bug fixes and docs only. No new dependencies, subcommands or MCP tools.

### Fixed

- **Bookmarks and checkboxes**
  - `pressrun reconcile --file saved.md` now only syncs bookmarks. It no longer writes a morning
    briefing into `saved.md`.
  - Checking `[x]` in `today.md` bookmarks a story only on the first check (unchecked → checked). A
    bookmark you remove in `saved.md` no longer comes back while `today.md` still shows `[x]`.
  - `pressrun prune` now deletes expired stories that are not bookmarked, even if they were once
    expanded (`user_checked`).
  - In `--watch` mode, editing `saved.md` redraws `today.md` straight away, so stale
    `★ 已入收藏夹` badges disappear.
  - Each `saved.md` entry now includes the story's community comments (and any cached 2nd-level
    rebuttal) in a collapsed `<details>` block, so the ledger reads fully offline.
- **HTML cleanup and truncation**
  - HN comment HTML is now entity-decoded once, after tags are stripped. Text such as `x &lt; 0` or
    `Vec&lt;T&gt;` inside a link no longer swallows the rest of the comment.
  - Markdown truncation backs off only for a genuinely unclosed `[label](url` link (URLs with
    balanced parentheses are supported). It no longer cuts at ordinary brackets like `arr[0]`, and
    it closes a dangling ```` ``` ```` code fence.
- **Search**
  - Skeptic search now applies short tokens (1–2 characters, e.g. two-character Chinese words) in
    SQL before the 120-row candidate limit. Radar applies `show` / `ratioed` / `topic` filters
    before its limit too, so 14–365 day windows are no longer cut short by unrelated recent rows.
  - `audit` / `hn_skeptic_audit` accept `http(s)://` URLs as the subject. A URL is reduced to
    `github.com/owner/repo` (with any trailing `.git` removed) or to its bare host before searching.
- **Sync and daemon**
  - Bilingual `latest.md` sync keeps the newest edition date. A Chinese feed that lags behind after
    `00:00 UTC` no longer rolls `today.md` back to yesterday.
  - `pressrun radar` and `hn_recent_radar` now fetch radar data on demand when it has never been
    synced or has expired, and seed one `latest.md` edition when the archive is empty. This fixes
    empty results on first run. `pressrun radar --offline` keeps the old local-only behaviour.
  - Signal handlers no longer set `SA_RESTART`, so `SIGTERM` / `SIGINT` interrupts slow requests.
    `--backfill-days` and `--watch` now exit cleanly with a WAL checkpoint and do not log the
    interruption as an error.
  - `--backfill-days` skips `backfill_delay_ms` for dates already stored locally, and keeps any
    checkbox edits in `archive/*.md` when it rewrites them.
- **Paths and rendering**
  - A leading `~/` is expanded in config-file paths and CLI path arguments.
  - `service print-plist` / `install-launchd` write absolute paths to the plist.
  - A `*` or `_` in an English title no longer breaks the italic `Original:` line.
  - URLs that contain parentheses or spaces are wrapped in `<...>`.

### Docs

- Updated both READMEs: prebuilt-binary install, default paths, an Obsidian example, and a
  CLI/MCP quick reference.
- Added `AGENTS.md`. Documented `data_dir`, `briefings_dir` and the `PRESSRUN_*` environment
  variables in `config.example.toml`. Replaced the sandbox paths in the launchd template with
  `/Users/<you>/...` examples.

## [0.4.0] - 2026-11-27

First public release.

### Added

- **Morning briefing (`today.md`)**: merges the English and Chinese Zeli digests into one local
  SQLite (WAL + FTS5 trigram) store. Each story's section (Focus / High Controversy / Front Page /
  Folded) and position are fixed when it first arrives, so hourly refreshes never reshuffle your
  reading position. Sparse early-UTC editions carry over yesterday's highlights.
- **Interactive comments and bookmarks**: check `[x]` in any editor to fetch curated community
  comments inline; checked stories are saved to `saved.md`. Unchecking in `today.md` only folds the
  comments; unchecking in `saved.md` removes the bookmark. Comments that are still being generated
  are filled in on a later refresh.
- **MCP server (`pressrun mcp`)**: two stdio tools, `hn_skeptic_audit` and `hn_recent_radar`
  (NDJSON and `Content-Length` framing). When the local archive has nothing, the audit falls back
  to HN Algolia stories, Ask HN comments and 2nd-level replies, and caches the results.
- **Daemon and operations**: `sync --watch` with a single-instance `flock` lock, sleep-aware
  exponential backoff, a WAL checkpoint on `SIGTERM` / `SIGINT`, and `O_APPEND`-safe log rotation.
  Also adds `pressrun status` (`doctor`, `--json`), `pressrun prune`, and macOS `launchd` plist
  generation (`pressrun service`).
- Prebuilt archives for macOS (arm64, x86_64) and Linux (x86_64, arm64), with `SHA256SUMS.txt`.
