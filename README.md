# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

A single-binary Hacker News **Markdown briefing daemon** (`today.md` + `saved.md`) and **Skeptic & Radar MCP server** (stdio JSON-RPC 2.0). Bilingual digests and comment translations come from [Zeli](https://zeli.app/docs), and HN-wide comment search from the official [HN Algolia API](https://hn.algolia.com/api).

## Why pressrun?

1. **A calm, slot-pinned morning edition (`today.md`).** English and Chinese digests are merged into one local SQLite WAL store. Each story's section (Focus, High Controversy, Front Page, Folded) and position are fixed when it first arrives, so hourly score changes never move what you are reading.
2. **Expand comments with `[x]`; bookmarks persist (`saved.md`).** In any editor (Obsidian, Vim, VS Code, Zed), change `- [ ] 展开社区高赞长评 #hn-{id}` to `[x]`. pressrun fetches curated community comments inline and saves the story to `saved.md`. Unchecking in `today.md` only folds the comments; unchecking in `saved.md` removes the bookmark. Both files are regenerated: only these checkboxes are read back, so keep your own notes in another file.
3. **A field-report check for coding agents (`pressrun mcp`).** Two focused MCP tools let Claude Code, Cursor or Codex see what HN commenters said about a library or service before recommending it. Every quoted passage names the subject and links to its comment.

## Installation

### Prebuilt binaries (recommended)

Download the archive for your platform from [GitHub Releases](https://github.com/hxddh/pressrun/releases): `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. Each release includes `SHA256SUMS.txt`.

```bash
VERSION=v0.5.1
TARGET=aarch64-apple-darwin   # pick your platform
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/pressrun-${VERSION}-${TARGET}.tar.gz"
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/SHA256SUMS.txt"
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
tar -xzf "pressrun-${VERSION}-${TARGET}.tar.gz"
install -m 755 "pressrun-${VERSION}-${TARGET}/pressrun" ~/.local/bin/pressrun   # or /usr/local/bin
```

### With Cargo

```bash
cargo install --locked --git https://github.com/hxddh/pressrun --tag v0.5.1
```

## Quick start

```bash
pressrun sync --backfill-days 30 --with-radar   # seed 30 days of archives + Show HN / Daily Papers radar
pressrun status                                 # daemon, archive coverage and upstream poll state
pressrun audit "rust/tokio" --days 90           # HN comments that name a library (slug or URL works)
pressrun audit "uv python"                      # ambiguous name? add a qualifier
pressrun radar --kind show --days 14            # recent Show HN launches
```

Daily use: keep `pressrun sync --watch` running ([launchd](#macos-launchd-daemon) on macOS, any process supervisor on Linux), open `today.md`, tick a box **and save**.

**A ticked box does nothing?** Check in this order:

1. **Saved?** Only the file on disk counts. If the editor does not reload changed files, reopen it to see the result.
2. **Daemon running?** See `pressrun status`. Without it, run `pressrun reconcile` after saving.
3. **Right file?** Only `today.md` and `saved.md` are watched. For an archive file, run `pressrun reconcile --file <path>`.
4. **Comments ready?** The expanded block says whether the story page or its comments are still missing upstream. Later syncs retry while the box stays ticked, and the comments then appear in `saved.md`.

## Where files live

| What | Default path | Override |
|---|---|---|
| Morning briefing | `~/Briefings/today.md` | `briefings_dir` / `--briefings-dir` |
| Bookmark ledger | `~/Briefings/saved.md` | same |
| Daily archives | `~/Briefings/archive/YYYY-MM-DD.md` | same |
| SQLite store | `~/.local/share/pressrun/pressrun.sqlite3` | `data_dir` / `--data-dir` |
| Config file (optional) | `~/.config/pressrun/config.toml` | `--config` |
| Daemon logs | `~/Library/Logs/pressrun/` (macOS) · `<data_dir>/logs/` (Linux) | |

Start from [`config.example.toml`](config.example.toml). A leading `~/` is expanded in config values and CLI paths. `PRESSRUN_BASE_URL`, `PRESSRUN_ALGOLIA_URL` and `PRESSRUN_USER_AGENT` override the matching config keys.

**Reading in Obsidian:** point `briefings_dir` at a folder inside your vault:

```toml
# ~/.config/pressrun/config.toml
briefings_dir = "~/Obsidian/MyVault/Briefings"
```

Check boxes in `today.md` or `saved.md` as usual. The `--watch` daemon picks up each save within a second. Files in `archive/` are copies: they are not watched, and a later sync may rewrite them.

## macOS launchd daemon

```bash
pressrun service install-launchd   # writes ~/Library/LaunchAgents/local.pressrun.daemon.plist (absolute paths)
launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"
launchctl kickstart -k gui/$(id -u)/local.pressrun.daemon
```

To remove it: `launchctl bootout gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"`. [`contrib/launchd/`](contrib/launchd/local.pressrun.daemon.plist) has a hand-editable template.

## CLI reference

Global flags (accepted by every subcommand): `--config`, `--data-dir`, `--briefings-dir`, `--base-url`, `--user-agent`.

| Command | Purpose | Key flags |
|---|---|---|
| `sync` | Sync bilingual digests and write `today.md` + `archive/` | `--date`, `--backfill-days N`, `--with-radar`, `--force`, `--watch`, `--interval-secs` (≥ 900) |
| `reconcile` | Apply checkbox edits once (`today.md` by default; `saved.md` syncs bookmarks only) | `--file`, `--date` |
| `audit <subject>` | Quotes from HN comments that name a library, service, domain, repo slug, URL or CVE | `--days` (180), `--offline` |
| `radar` | Recent Show HN, ratioed threads and Daily Papers | `--topic`, `--kind all\|show\|papers\|ratioed`, `--days` (14), `--offline` |
| `status` (`doctor`) | Daemon, store, workspace and log diagnostics | `--json` |
| `prune` | Delete unbookmarked stories, papers, Algolia cache and `archive/*.md` files older than N days | `--keep-days` (90, minimum 7) |
| `mcp` | Run the MCP server over stdio | `--offline` |
| `service print-plist` / `install-launchd` | Print or install the macOS LaunchAgent | `--label`, `--bin-path`, `--output`, `--interval-secs` |

## MCP server

```json
{
  "mcpServers": {
    "pressrun": { "command": "pressrun", "args": ["mcp"] }
  }
}
```

| Tool | Arguments | Returns |
|---|---|---|
| `hn_skeptic_audit` | `subject` (string, required; a name, slug, `http(s)://` URL or CVE; further words narrow an ambiguous name, e.g. `neon postgres`), `days` (integer, default 180, 1–3650) | Up to 6 quotes from HN comments that name the subject (local archive + one HN Algolia comment search, cached for an hour), archived stories whose title or domain names it, and related papers. States when a source was unavailable |
| `hn_recent_radar` | `topic` (string, optional), `kind` (`all` · `show` · `papers` · `ratioed`, default `all`), `days` (integer, default 14, 1–365) | Recent Show HN launches, ratioed threads and Daily Papers (open-source repos first) |

Both tools return Markdown. Unless the server runs with `pressrun mcp --offline`, they fetch missing or expired data from upstream on demand, and they say so when a refresh failed.

## Design

- **Synchronous and small.** No async runtime and no SDKs: `rusqlite` (bundled SQLite with an FTS5 trigram index), pooled `ureq`, `notify` and `clap`. 11 direct dependencies, one self-contained binary.
- **A complete archive.** Each sync also fetches closed days it missed within the past week, and fetches every day once more when its scores are final.
- **Focus means the headline.** `focus_keywords` and `fold_keywords` match story titles, not summaries; `focus_domains` match the link's domain.
- **Built for `launchd`.** A `flock` single-instance lock, a WAL checkpoint on `SIGTERM` / `SIGINT`, `O_APPEND`-safe log rotation, a 24-hour carryover after `00:00 UTC`, and exponential backoff after Wi-Fi wake.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

See [`AGENTS.md`](AGENTS.md) for architecture rules and contribution conventions.

## Attribution and license

Digest summaries and comment translations come from [Zeli](https://zeli.app/docs); HN-wide comment search comes from the [Hacker News Algolia API](https://hn.algolia.com/api). Released under the [MIT License](LICENSE).
