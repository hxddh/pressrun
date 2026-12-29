# AGENTS.md — working on the pressrun repository

Guidance for coding agents (and humans) who change pressrun itself. Agents that only *use*
pressrun need the MCP contract below and [`README.md`](README.md).

**pressrun is one synchronous Rust binary.** It turns bilingual Zeli Hacker News digests into
Markdown briefings (`today.md`, `saved.md`, `archive/`) and serves two MCP tools over stdio.

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked          # all tests: tests/integration_suite.rs (filter by name, e.g. `v041`)
```

**Offline only.** Tests never touch the network or your files: each one uses a `TempDir` for
`data_dir` / `briefings_dir`, and upstream calls go to an in-process `tiny_http` server or to the
closed port `127.0.0.1:9`. CLI behaviour is tested by spawning `env!("CARGO_BIN_EXE_pressrun")`.

## Architecture red lines

- **Purely synchronous.** No async runtime, no SDKs. Use `ureq` agents (`ZeliClient`) for HTTP and
  `std::thread::scope` for parallel fetches.
- **Zero heavy dependencies.** Do not add crates; the 11 in `Cargo.toml` are the whole budget.
- **Keep the surface small.** No new subcommands, MCP tools or config keys. The answer is usually no.
  A bare `pressrun` is the everyday command (`sync --watch`). `--help` lists only `audit`, `status`,
  `mcp` and `service`, and `config.example.toml` only two keys; the rest is in the README reference.
- **Two-table isolation.** `stories` (and its FTS5 index) holds only Zeli data. Algolia results
  live only in `algolia_cache` as JSON bundles, including the original comments shown while a
  translation is missing (`StoryRecord::original_comments_md` is filled from there on read).
  Never write placeholder Algolia rows into `stories`.
- **Slots are pinned.** `first_seen_date`, `edition_slot` and `pinned_bucket` are set once. Slot `0`
  is Show HN radar and slot `99` is ad-hoc hydration; neither should inflate the `[印次 #N]` count.
- **Quotes name the subject.** `audit` never prints an excerpt that does not contain the subject's
  name, and always states which sources it could not reach.
- **Checkbox semantics.** `today.md` `[x]` sets `user_checked` and bookmarks only on the 0 → 1
  transition, and so does `archive/*.md`. Both hold copies of the same stories, so only a box that
  disagrees with its expanded block is an edit (`parse_checkbox_edits`). Only `saved.md` clears
  `bookmarked`. `SelfWriteGuard` stops the watcher from looping
  on pressrun's own writes. Re-read the file right before rewriting it: users tick boxes while
  pressrun waits for the network.

## Source map

| Path | What |
|---|---|
| `src/main.rs` | clap tree, `sync` / `--watch` loop, backfill, `service` |
| `src/client.rs` | `ZeliClient`: fetches, ETag/304, `sync_day`, radar feeds, hydration |
| `src/db.rs` | SQLite schema and migrations, FTS5 search, radar queries, prune, diagnostics |
| `src/briefing.rs` | Rendering `today.md` / `saved.md`, checkbox reconcile, atomic writes |
| `src/mcp.rs` | JSON-RPC framing (NDJSON + `Content-Length`), the two tools, safe truncation |
| `src/audit.rs` | `hn_skeptic_audit`: subject parsing, evidence ranking, report |
| `src/algolia.rs` | HN comment search, `strip_hn_html` |
| `src/parser.rs` | Zeli digest/story Markdown and JSON parsers, link and domain helpers |
| `src/{config,daemon,launchd}.rs` | Config and paths, signals/lock/log rotation, plist rendering |

## MCP tool contract (stable)

- `hn_skeptic_audit { subject: string (required), days?: integer = 180, clamped to 1..=3650 }`
- `hn_recent_radar { topic?: string, kind?: "all"|"show"|"papers"|"ratioed" = "all", days?: integer = 14, clamped to 1..=365 }`
- Both return one Markdown block, never fabricate data on a zero match, end with attribution and stay
  under ~6k chars. Both are annotated read-only / idempotent; `openWorldHint` is false with `--offline`.

## Conventions

- Every fix gets an offline regression test that fails without the fix.
- Briefing Markdown is Chinese-first; code and commits are English (`fix(briefing): …`, `docs: …`).
- Bump the version in `Cargo.toml`, `Cargo.lock` and `DEFAULT_USER_AGENT` together, and add a
  `CHANGELOG.md` entry.
