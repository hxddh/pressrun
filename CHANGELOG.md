# Changelog

All notable changes to `pressrun` are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [1.2.2] - 2026-12-30

Ticking several stories in a row no longer looks stuck. No new commands, settings or dependencies.

### Changed

- A ticked story is written to `saved.md` at once, before its comments are downloaded.
- Comments of several ticked stories are fetched together, up to four at a time, instead of one by one.
- When HN Algolia is slow, a tick waits five seconds at most for the original comments. A later sync
  adds them.

### Removed

- Prebuilt binaries for Intel Macs. `cargo install` still works there.

## [1.2.1] - 2026-12-30

Existing features keep their promises. No new commands, settings or dependencies.

### Changed

- `audit` prefers comments that spell the name with the capitals you typed, so `Linear` no longer
  returns linear algebra. Names that are also common words may get fewer quotes, but better ones.
- A ticked story that Zeli never translates is checked daily after three days and no longer after two
  weeks. Its block then says so, and `status` stops counting it as waiting.
- An HTTP proxy in `HTTPS_PROXY` or `ALL_PROXY` is used.

### Fixed

- Removing a story in `saved.md` right after ticking another one is no longer lost when the ledger is
  long.
- A box ticked in the moment between the first write of `today.md` and the end of start-up is no
  longer missed until the next sync.
- A tag such as `<textarea>` between two stray backticks in different paragraphs is escaped too.
- The README's install steps create `~/.local/bin` and explain how to add it to the PATH.

## [1.2.0] - 2026-12-29

A ticked story almost always has something to read. No new commands, settings or dependencies.

### Added

- When Zeli has not translated a ticked story's comments yet, which is usual on the first day, up to
  five original HN comments are shown instead: the top-level ones with the most replies, via HN
  Algolia. The translation replaces them once it exists. `algolia_fallback = false` turns this off.

### Changed

- `status` starts with what matters: whether pressrun is running, when it last synced and how many
  ticked stories wait for a translation. `--json` keeps its fields and gains `waiting_stories`.
- `radar` with a topic lists stories whose title names it before those that only mention it.

### Fixed

- Translations that arrive late also reach the story's file in `archive/`, not only `saved.md`.
- An HTML tag in a title, summary or comment, such as `<textarea>`, can no longer hide the rest of the
  page.
- `audit` no longer attributes text that a commenter quotes (`> …`) to that commenter.
- `sync --date` with an earlier date writes that day's archive file and leaves `today.md` alone.
- File errors name the path, and config errors name the config file.

## [1.1.0] - 2026-12-29

Yesterday's edition can be read and ticked like today's. No new commands, settings or dependencies.

### Added

- Boxes in `archive/` work: a saved tick expands the comments and bookmarks the story, also when it
  was made while pressrun was not running. They used to be ignored, then erased when the file was
  rewritten.
- `today.md` links to the previous edition at the top.

### Changed

- An empty box folds a story only when its expanded block is still below it. The same story can be in
  `today.md` and in the archive, and an older copy can no longer undo a tick.

### Fixed

- A first run without a network connection no longer asks to tick a box in a file that does not exist.
- Unknown settings in the config file, usually typos, are reported instead of silently ignored.

## [1.0.0] - 2026-12-25

Easier to start, with less to learn. Briefings, bookmarks, the MCP tools and the database are
unchanged, and every existing command, flag and config key still works.

### Changed

- **`pressrun` without a command now runs `sync --watch`**: it writes `today.md` and keeps responding
  to ticked boxes. It used to print the help, which is still at `pressrun --help`. If pressrun is
  already running, it says so and exits.
- **`service install-launchd` starts the daemon** on macOS, or restarts it after an upgrade. It used
  to print the `launchctl` commands to run. With `--output` it still only writes the file.
- `--help` lists `audit`, `status`, `mcp` and `service`, and names the other commands below them.
- `config.example.toml` holds the two settings most people change. The README lists all of them.
- The READMEs start with install, run, tick.

## [0.5.1] - 2026-12-24

Makes it clear why a ticked box or a radar query shows nothing. No new dependencies, subcommands,
config keys, MCP tools or database columns.

### Changed

- The placeholder in an expanded story tells "story page not received" from "no translated comments
  yet", and points to `saved.md`, where late comments arrive. It used to promise an automatic
  refresh that archive files never got.
- `today.md` and `saved.md` say that a tick counts once the file is saved. Archive files say that
  they are not watched and name the `reconcile --file` command that works on them.
- The READMEs describe daily use and a four-step check for ticks that seem to do nothing.

### Fixed

- **`hn_recent_radar` / `radar` no longer hides a failed refresh.** The report names the feeds that
  could not be refreshed, and an empty result lists the local coverage of stories and papers.
- Ticked stories that never get comments no longer keep older ones from being retried: each sync
  tries ten stories, now the longest-waiting instead of the newest.
- A recovered day whose archive file could not be written is fetched and written again by the next
  sync.

## [0.5.0] - 2026-12-23

`audit` now quotes comments instead of threads, and the archive and checkboxes no longer lose data.
No new dependencies, subcommands, config keys or MCP tools; tool names and parameters are unchanged
and existing databases open as they are.

### Changed

- **`hn_skeptic_audit` / `audit` was rewritten around comments.** It used to print the top comments of
  threads that matched somewhere, and most of them never mentioned the subject. Every quote now
  contains the subject's name. Candidates come from the local archive and one HN-wide Algolia
  comment search (cached for an hour), are ranked by signs of first-hand experience, and are
  de-duplicated; job threads are skipped. Passing mentions are labelled as such.
- **Further words in `subject` are qualifiers**: `uv python`, `neon postgres`. Use one when a name is
  ambiguous; a bare `uv` still mixes in ultraviolet light.
- The report says which sources were searched, cached, offline or unavailable, so a failed search no
  longer reads like "nobody discussed this".
- `audit` no longer downloads Zeli story pages or Algolia comment trees. 2nd-level replies already
  stored for bookmarks still appear in `saved.md`; new ones are not fetched.
- **Focus and Folded keywords match titles only**, not summaries. Stories that already have a
  section keep it.

### Added

- **The archive completes itself.** Each sync fetches closed days it missed during the past week
  (never earlier than your oldest day), and fetches each day once more when its scores are final.
  Previously a day the machine slept through was lost unless you ran a backfill, and yesterday could
  be sealed with unfinished scores.

### Fixed

- **Boxes ticked while pressrun was fetching were overwritten.** `today.md` is re-read before every
  rewrite.
- **Upstream text could tick boxes.** Only pressrun's own checkbox lines are read back, so a
  `- [x] … #hn-N` line inside a summary no longer bookmarks story N.
- `sync --date` rejects anything but a real `YYYY-MM-DD` date, and a date without a digest is an
  error; both used to replace `today.md` with an empty edition.
- The date of the rolling "Past 24 Hours" `latest.md` is read from its `Refreshed` line.
- An undecodable or oversized line no longer ends the MCP session; it is answered with `-32700`.
- Unknown `radar` kinds are an error instead of an empty result, and huge `--days` / `--keep-days`
  values no longer panic.
- `today.md` and `saved.md` state that they are regenerated and that notes belong elsewhere.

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
