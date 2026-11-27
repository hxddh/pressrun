# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

Single-binary Hacker News **Movable-Type Markdown Digest Daemon** (`today.md` + `saved.md`) and **Skeptic & Radar MCP Server** (`stdio` JSON-RPC 2.0), powered by [Zeli](https://zeli.app/docs) (`https://zeli.app/skill.md` · `https://zeli.app/llms.txt`) with official [HN Algolia](https://hn.algolia.com/api) story & comment-level fallback.

## Why `pressrun`?

1. **Calm, Slot-Pinned Morning Edition (`today.md`)**: Syncs English and Chinese Hacker News digests into one local SQLite WAL store, locking each story's section (`Focus`, `High Controversy`, `Front Page`, `Folded`) and `(edition_slot, edition_rank)` on first arrival so hourly score swings never scramble your reading scroll position.
2. **Interactive `[x]` Comment Hydration & Sticky Bookmarks (`saved.md`)**: Check `- [x] 展开社区高赞长评 #hn-{id}` in any Markdown editor (Obsidian, Vim, VS Code, Zed) to lazily hydrate curated community comments inline and automatically save the item to `saved.md`. Unchecking `[ ]` in `today.md` folds comments back up without losing your bookmark.
3. **Production Field-Report Guardrail for Coding Agents (`pressrun mcp`)**: Exposes two focused MCP tools (`hn_skeptic_audit` and `hn_recent_radar`) over `stdio` (`NDJSON` & `Content-Length` dual framing) so Claude Code, Cursor, or Codex can check real-world HN production postmortems, maintainer 2nd-level rebuttals, benchmark critiques, and `Ask HN` war stories before recommending a library or service.

## Architecture Principles

- **Zero Async Runtime / Zero SDK Bloat**: Pure synchronous Rust (`rusqlite` bundled SQLite + FTS5 `trigram`, pooled `ureq` Keep-Alive TLS, `notify`, `clap`), 11 direct crate dependencies, single self-contained binary.
- **macOS `launchd` Native**: Built-in `flock` single-instance lock, `SIGTERM`/`SIGINT` WAL-checkpoint shutdown, `O_APPEND`-safe UTF-8 `copytruncate` log rotation, 24h morning carryover right after `00:00 UTC`, and exponential Wi-Fi wake backoff.

## Installation

### From Source

```bash
git clone https://github.com/hxddh/pressrun.git
cd pressrun
cargo install --path .
```

### Prebuilt Binaries

Download the latest archive for macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`) or Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`) from [GitHub Releases](https://github.com/hxddh/pressrun/releases).

## Quick Start

```bash
# 1. Seed the last 30 days of bilingual archives + Show HN / Daily Papers radar
pressrun sync --backfill-days 30 --with-radar

# 2. Check daemon, SQLite WAL coverage & upstream poll diagnostics
pressrun status

# 3. Audit a library/runtime/service from CLI (supports slash slugs & CJK)
pressrun audit "rust/tokio" --days 90
pressrun radar --kind all --days 14
```

## macOS `launchd` Background Daemon

```bash
pressrun service install-launchd
launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"
launchctl kickstart -k gui/$(id -u)/local.pressrun.daemon
```

## MCP Server Configuration (Claude Code / Cursor / Codex)

```json
{
  "mcpServers": {
    "pressrun": {
      "command": "pressrun",
      "args": ["mcp"]
    }
  }
}
```

## Development & Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Attribution & License

Digest summaries and comment translations are fetched from [Zeli](https://zeli.app/docs) with long-tail & 2nd-level reply fallback via the [Hacker News Algolia API](https://hn.algolia.com/api). Released under the [MIT License](LICENSE).
