# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

Hacker News as a local, bilingual (Chinese and English) Markdown briefing: open `today.md`, tick the stories you want to read closely, and their translated comments unfold while the story is kept in `saved.md`. It also lets coding agents check what HN commenters said about a library before recommending it.

## Start in three steps

1. **Install** the single binary, [see below](#installation).
2. **Run** it:

   ```bash
   pressrun
   ```

   It writes `~/Briefings/today.md`, then keeps it fresh and responds to ticked boxes. Ctrl-C stops it.
3. **Tick**: open `today.md` in any editor, change `- [ ] 展开社区高赞长评` to `[x]` **and save**. The link at the top opens yesterday's edition, where boxes work too.

Unticking in `today.md` only folds the comments; unticking in `saved.md` removes the bookmark. Both files are regenerated, so keep your own notes in another file.

**A ticked box does nothing?** Check in this order:

1. **Saved?** Only the file on disk counts. If the editor does not reload changed files, reopen it to see the result.
2. **Is pressrun running?** See `pressrun status`. If not, run `pressrun`; it picks up boxes you already saved.
3. **Right file?** Boxes count in `today.md`, `saved.md` and `archive/`, not in copies elsewhere.
4. **Comments ready?** Translations often take a day or two. Until then the expanded block shows a few original HN comments; keep the box ticked and later syncs replace them with the translation. Zeli never translates some threads; after two weeks pressrun stops asking and says so.

## Installation

### Prebuilt binaries (recommended)

Download the archive for your platform from [GitHub Releases](https://github.com/hxddh/pressrun/releases): `aarch64-apple-darwin` (Apple silicon), `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. Each release includes `SHA256SUMS.txt`. On an Intel Mac, build it [with Cargo](#with-cargo).

```bash
VERSION=v1.2.2
TARGET=aarch64-apple-darwin   # pick your platform
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/pressrun-${VERSION}-${TARGET}.tar.gz"
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/SHA256SUMS.txt"
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
tar -xzf "pressrun-${VERSION}-${TARGET}.tar.gz"
mkdir -p ~/.local/bin
install -m 755 "pressrun-${VERSION}-${TARGET}/pressrun" ~/.local/bin/pressrun
```

If the shell then says `command not found: pressrun`, add the folder to your PATH and open a new terminal:

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc   # bash: ~/.bashrc
```

### With Cargo

```bash
cargo install --locked --git https://github.com/hxddh/pressrun --tag v1.2.2
```

## Keep it running

On macOS one command is enough. It starts at login; run it again after an upgrade to switch to the new version:

```bash
pressrun service install-launchd
```

To stop it: `launchctl bootout gui/$(id -u)/local.pressrun.daemon`. On Linux, run `pressrun` under any process supervisor.

## For coding agents

```json
{
  "mcpServers": {
    "pressrun": { "command": "pressrun", "args": ["mcp"] }
  }
}
```

| Tool | Arguments | Returns |
|---|---|---|
| `hn_skeptic_audit` | `subject` (string, required; a name, slug, `http(s)://` URL or CVE; write it with its capitals, `Linear` rather than `linear`; further words narrow an ambiguous name, e.g. `neon postgres`), `days` (integer, default 180, 1–3650) | Up to 6 quotes from HN comments that name the subject (local archive + one HN Algolia comment search, cached for an hour), archived stories whose title or domain names it, and related papers. States when a source was unavailable |
| `hn_recent_radar` | `topic` (string, optional), `kind` (`all` · `show` · `papers` · `ratioed`, default `all`), `days` (integer, default 14, 1–365) | Recent Show HN launches, ratioed threads and Daily Papers (open-source repos first) |

Both tools return Markdown. Unless the server runs with `pressrun mcp --offline`, they fetch missing or expired data from upstream on demand, and they say so when a refresh failed.

## Files and settings

| What | Default path | Override |
|---|---|---|
| Morning briefing | `~/Briefings/today.md` | `briefings_dir` / `--briefings-dir` |
| Bookmark ledger | `~/Briefings/saved.md` | same |
| Daily archives | `~/Briefings/archive/YYYY-MM-DD.md` | same |
| SQLite store | `~/.local/share/pressrun/pressrun.sqlite3` | `data_dir` / `--data-dir` |
| Config file (optional) | `~/.config/pressrun/config.toml` | `--config` |
| Daemon logs | `~/Library/Logs/pressrun/` (macOS) · `<data_dir>/logs/` (Linux) | |

Start from [`config.example.toml`](config.example.toml). A leading `~/` is expanded in config values and CLI paths. `PRESSRUN_BASE_URL`, `PRESSRUN_ALGOLIA_URL` and `PRESSRUN_USER_AGENT` override the matching config keys. An HTTP proxy in `HTTPS_PROXY` or `ALL_PROXY` is used when pressrun runs in a terminal; the macOS background service does not see variables set in your shell.

**Reading in Obsidian:** point `briefings_dir` at a folder inside your vault:

```toml
# ~/.config/pressrun/config.toml
briefings_dir = "~/Obsidian/MyVault/Briefings"
```

Check boxes in `today.md`, `saved.md` or an earlier edition in `archive/` as usual; pressrun picks up each save within a second.

<details>
<summary>All settings and their defaults</summary>

```toml
# SQLite WAL store (pressrun.sqlite3) and daemon lock. Linux daemon logs go to <data_dir>/logs;
# macOS logs go to ~/Library/Logs/pressrun/.
data_dir = "~/.local/share/pressrun"

# Markdown output: today.md, saved.md and archive/YYYY-MM-DD.md.
# Point it inside an Obsidian vault to read briefings there, e.g. "~/Obsidian/Vault/Briefings".
briefings_dir = "~/Briefings"

base_url = "https://zeli.app"
algolia_base_url = "https://hn.algolia.com"
algolia_fallback = true            # Read HN comments through Algolia: `audit`, and ticked stories without a translation
include_papers_in_briefing = false # Keep today.md pure HN by default; set true to append Daily Papers
user_agent = "pressrun/1.2.2 (+https://zeli.app/docs)"
mcp_hydration_timeout_ms = 2500
sync_timeout_ms = 15000
mature_hours = 36
backfill_delay_ms = 650            # Polite pause between backfilled dates (skipped for locally sealed dates)
morning_min_stories = 15
max_log_bytes = 5242880            # 5 MiB O_APPEND-safe copytruncate cap

[triage]
focus_keywords = [
  "rust", "golang", "zig", "s3", "object storage", "sqlite", "postgres",
  "linux", "kernel", "ebpf", "wasm", "agent", "mcp", "compiler",
  "filesystem", "self-hosting", "自托管", "内核", "编译器", "存储",
]
focus_domains = ["github.com", "arxiv.org", "openwall.com", "lwn.net"]
fold_keywords = ["happy thanksgiving", "thanksgiving 快乐", "merry christmas"]
controversy_ratio_threshold = 0.60
controversy_min_comments = 30
```

</details>

## All commands

Day to day you only need `pressrun`, which is `pressrun sync --watch`.

Global flags (accepted by every subcommand): `--config`, `--data-dir`, `--briefings-dir`, `--base-url`, `--user-agent`.

| Command | Purpose | Key flags |
|---|---|---|
| `sync` | Sync bilingual digests and write `today.md` + `archive/`; an earlier `--date` only writes its archive file | `--date`, `--backfill-days N`, `--with-radar`, `--force`, `--watch`, `--interval-secs` (≥ 900) |
| `reconcile` | Apply checkbox edits once (`today.md` by default; `saved.md` syncs bookmarks only) | `--file`, `--date` |
| `audit <subject>` | Quotes from HN comments that name a library, service, domain, repo slug, URL or CVE | `--days` (180), `--offline` |
| `radar` | Recent Show HN, ratioed threads and Daily Papers | `--topic`, `--kind all\|show\|papers\|ratioed`, `--days` (14), `--offline` |
| `status` (`doctor`) | Daemon, store, workspace and log diagnostics | `--json` |
| `prune` | Delete unbookmarked stories, papers, Algolia cache and `archive/*.md` files older than N days | `--keep-days` (90, minimum 7) |
| `mcp` | Run the MCP server over stdio | `--offline` |
| `service print-plist` / `install-launchd` | Print or install the macOS LaunchAgent | `--label`, `--bin-path`, `--output`, `--interval-secs` |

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
