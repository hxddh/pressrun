# Changelog

All notable changes to `pressrun` are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.4.3] - 2026-11-28

A small robustness release. No new dependencies, subcommands, config keys or MCP tools.

### Fixed

- **`--watch` debounce no longer drops a `saved.md` edit.** Events queued during the 60 ms debounce
  window were drained without being looked at, so when the first event was `today.md` an unchecked
  `[ ]` in `saved.md` that landed right behind it (sync tools, scripted edits, saving both files
  together) was not reconciled until `saved.md` changed again. Every event in the batch now counts.
- **MCP link targets match the briefing.** `hn_skeptic_audit` (local and Algolia reports) and
  `hn_recent_radar` now wrap source, project, GitHub and paper URLs that contain spaces,
  parentheses or `<` / `>` in `<…>`, exactly like `today.md` already did. Zeli serves such URLs
  (it wraps them in `<…>` itself), and unwrapped they produced broken Markdown links. The
  `today.md` / `saved.md` paper section's GitHub and Project links get the same treatment.
- **Upstream digest format drift is an error, not an empty sync.** A Zeli digest with numbered
  story headings but no parsable `▲ … [HN](…)` meta line used to parse as zero stories: an
  immutable day was then marked synced for good, and `latest.md` pinned its ETag with an empty
  `today.md`. It now fails the sync with `digest format drift`, so it is logged, retried with
  backoff, and picked up again once the parser is fixed. Days with no story headings still parse
  as empty.

## [0.4.2] - 2026-11-27

A precision and protocol release. No new dependencies, subcommands, config keys or MCP tools.

### Fixed

- **Short-name search false positives**
  - Search terms that start or end with an ASCII letter or digit now only match at word boundaries.
    `uv` no longer matches "Vesuvius", nor `go` "ago" / "Google", `zed` "Personalized", `bun`
    "Ubuntu", `nix` "Unix" / "phoronix.com" or `arc` "research".
  - Matches next to punctuation, paths or CJK text still count (`绕过Nix评估`, `bun.sh`,
    `github.com/zed-industries/zed`), and pure CJK terms still match as substrings.
  - The rule applies to `audit` / `hn_skeptic_audit` (including its title boost) and to radar
    stories and papers. The SQL candidate pool grew to 400 rows, so real matches are not crowded
    out by in-word hits.
  - Because those false hits are gone, short names with no real local match now fall back to HN
    Algolia instead of returning noise.
- **Audit related papers** now match only paper titles and `github_repo`. A summary that merely
  mentions a test system ("evaluated on Ubuntu") no longer attaches an unrelated paper. Radar still
  searches summaries.
- **`hn_recent_radar` timeouts and fetching**
  - Over MCP, on-demand fetches use `mcp_hydration_timeout_ms`; `pressrun radar` keeps
    `sync_timeout_ms`.
  - Only the feeds a `kind` needs are fetched: `papers` skips Show HN; `show` skips papers and never
    seeds `latest.md`; only `all` / `ratioed` seed `latest.md` when no digest exists yet.
- **MCP protocol**
  - Both tools now carry `annotations`: `readOnlyHint: true`, `destructiveHint: false`,
    `idempotentHint: true`, and `openWorldHint` false under `--offline`, true otherwise.
  - `initialize` returns the client's protocol version only if the server supports it; otherwise it
    returns the newest supported version (`2025-11-25`).
- **Truncation and layout**
  - A comment header (`**[author](url)**`) left at the end with no body is now removed.
  - Code fences inside `>` quotes or indented blocks are closed with the same prefix.
  - Flattened Algolia comments never leave an unbalanced backtick.
  - Over-budget audit reports end with a single `…`.
- **Shutdown**: `SIGTERM` / `SIGINT` now also stop the request loops in `sync_day`, pending-comment
  hydration and checkbox hydration.
- **Prune**
  - `prune_old_records` now merges FTS5 index segments (`optimize`).
  - `pressrun prune` also deletes expired `archive/YYYY-MM-DD.md` files that hold no bookmarked
    stories.
- **Paths and docs**
  - `absolutize_path` now folds `..` components.
  - README install commands use `curl -fLO`, so an HTTP 404 fails instead of silently saving an
    error page.

### Release tooling

- The Release workflow can also be started manually from `main` with a `tag` input. It checks that
  the tag matches the `Cargo.toml` version and does not exist yet, then creates the tag together
  with the release. Release notes now come from this CHANGELOG.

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
