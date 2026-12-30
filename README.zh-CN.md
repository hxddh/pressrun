# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

把 Hacker News 变成本地的双语 Markdown 晨报：打开 `today.md`，勾选想细读的帖子，评论译文就会展开，帖子同时收进 `saved.md`。它还能让 AI 编程助手在推荐某个库之前，先查查 HN 用户怎么说。

## 三步开始

1. **安装**：见[下文](#安装)，只有一个文件。
2. **运行**：

   ```bash
   pressrun
   ```

   它会写好 `~/Briefings/today.md`，并持续更新、响应勾选。按 Ctrl-C 停止。
3. **勾选**：用任意编辑器打开 `today.md`，把 `- [ ] 展开社区高赞长评` 改成 `[x]` **并保存**。开头的“上一期”链接可以打开昨天那期，那里也能勾选。

在 `today.md` 取消勾选只是收起评论，在 `saved.md` 取消勾选才会移出收藏。这两个文件会自动重写，自己的批注请写在别的文件里。

**勾选后没反应？** 按这个顺序排查：

1. **保存了吗？** 只以磁盘上的文件为准。编辑器如果不会自动重新加载，请重新打开文件查看结果。
2. **pressrun 在运行吗？** 用 `pressrun status` 查看。没有运行就执行 `pressrun`，它会补上已保存的勾选。
3. **文件对吗？** `today.md`、`saved.md` 和 `archive/` 里的勾选有效，复制到别处的文件不算。
4. **评论就绪了吗？** 译文常常要等一两天。在那之前，展开块会先显示几条 HN 原文评论；保持勾选，译文就绪后会自动替换。有些帖子 Zeli 一直不翻译，两周后 pressrun 会停止查询并注明。

## 安装

### 预编译二进制（推荐）

从 [GitHub Releases](https://github.com/hxddh/pressrun/releases) 下载对应平台的压缩包：`aarch64-apple-darwin`（Apple 芯片）、`x86_64-unknown-linux-gnu` 或 `aarch64-unknown-linux-gnu`。每个版本都附带 `SHA256SUMS.txt`。Intel Mac 请[用 Cargo 安装](#使用-cargo)。

```bash
VERSION=v1.2.2
TARGET=aarch64-apple-darwin   # 按你的平台选择
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/pressrun-${VERSION}-${TARGET}.tar.gz"
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/SHA256SUMS.txt"
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
tar -xzf "pressrun-${VERSION}-${TARGET}.tar.gz"
mkdir -p ~/.local/bin
install -m 755 "pressrun-${VERSION}-${TARGET}/pressrun" ~/.local/bin/pressrun
```

如果终端提示 `command not found: pressrun`，把这个目录加入 PATH，再打开一个新终端：

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc   # bash 用 ~/.bashrc
```

### 使用 Cargo

```bash
cargo install --locked --git https://github.com/hxddh/pressrun --tag v1.2.2
```

## 后台常驻

macOS 上一条命令即可，登录后自动运行；升级后再执行一次就会换上新版本：

```bash
pressrun service install-launchd
```

停止：`launchctl bootout gui/$(id -u)/local.pressrun.daemon`。Linux 上用任意进程管理器运行 `pressrun`。

## 给 AI 编程助手用

```json
{
  "mcpServers": {
    "pressrun": { "command": "pressrun", "args": ["mcp"] }
  }
}
```

| 工具 | 参数 | 返回内容 |
|---|---|---|
| `hn_skeptic_audit` | `subject`（字符串，必填；名称、slug、`http(s)://` URL 或 CVE；请保留大写，写 `Linear` 而不是 `linear`；名字有歧义时可追加限定词，如 `neon postgres`），`days`（整数，默认 180，范围 1–3650） | 最多 6 条点名该对象的 HN 评论引文（本地归档 + 一次 HN Algolia 评论检索，缓存 1 小时）、标题或域名点名它的归档帖子，以及关联论文；某个来源不可用时会明确说明 |
| `hn_recent_radar` | `topic`（字符串，可选），`kind`（`all` · `show` · `papers` · `ratioed`，默认 `all`），`days`（整数，默认 14，范围 1–365） | 近期 Show HN 新项目、高争议讨论与每日论文（优先列出开源仓库） |

两个工具都返回 Markdown。除非以 `pressrun mcp --offline` 运行，缺失或过期的数据会按需从上游拉取；刷新失败时会在结果里注明。

## 文件与配置

| 内容 | 默认路径 | 覆盖方式 |
|---|---|---|
| 晨报 | `~/Briefings/today.md` | `briefings_dir` / `--briefings-dir` |
| 收藏夹 | `~/Briefings/saved.md` | 同上 |
| 每日归档 | `~/Briefings/archive/YYYY-MM-DD.md` | 同上 |
| SQLite 数据库 | `~/.local/share/pressrun/pressrun.sqlite3` | `data_dir` / `--data-dir` |
| 配置文件（可选） | `~/.config/pressrun/config.toml` | `--config` |
| 守护进程日志 | `~/Library/Logs/pressrun/`（macOS）· `<data_dir>/logs/`（Linux） | |

可以从 [`config.example.toml`](config.example.toml) 开始配置。配置值和命令行路径参数中开头的 `~/` 会自动展开。环境变量 `PRESSRUN_BASE_URL`、`PRESSRUN_ALGOLIA_URL`、`PRESSRUN_USER_AGENT` 会覆盖对应的配置项。在终端里运行时，会使用 `HTTPS_PROXY` 或 `ALL_PROXY` 里的 HTTP 代理；macOS 后台服务读不到终端里设置的变量。

**在 Obsidian 里阅读：** 把 `briefings_dir` 指向 vault 内的一个文件夹：

```toml
# ~/.config/pressrun/config.toml
briefings_dir = "~/Obsidian/MyVault/Briefings"
```

在 `today.md`、`saved.md` 或 `archive/` 里的往期照常勾选即可，保存后一秒内就会响应。

<details>
<summary>全部配置项与默认值</summary>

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

## 全部命令

日常只需要 `pressrun`，它等同于 `pressrun sync --watch`。

全局参数（所有子命令都可用）：`--config`、`--data-dir`、`--briefings-dir`、`--base-url`、`--user-agent`。

| 命令 | 用途 | 主要参数 |
|---|---|---|
| `sync` | 同步双语日报，写入 `today.md` 与 `archive/`；`--date` 指定往日时只写归档 | `--date`、`--backfill-days N`、`--with-radar`、`--force`、`--watch`、`--interval-secs`（≥ 900） |
| `reconcile` | 应用一次复选框修改（默认 `today.md`；对 `saved.md` 只同步收藏） | `--file`、`--date` |
| `audit <subject>` | 引用点名某个库、服务、域名、仓库 slug、URL 或 CVE 的 HN 评论 | `--days`（180）、`--offline` |
| `radar` | 近期 Show HN、高争议讨论与每日论文 | `--topic`、`--kind all\|show\|papers\|ratioed`、`--days`（14）、`--offline` |
| `status`（`doctor`） | 守护进程、数据库、工作区与日志诊断 | `--json` |
| `prune` | 删除 N 天前未收藏的帖子、论文、Algolia 缓存与 `archive/*.md` 文件 | `--keep-days`（90，最少 7） |
| `mcp` | 以 stdio 方式运行 MCP Server | `--offline` |
| `service print-plist` / `install-launchd` | 打印或安装 macOS LaunchAgent | `--label`、`--bin-path`、`--output`、`--interval-secs` |

## 设计取舍

- **纯同步、体积小。** 不用异步运行时，不引入 SDK：`rusqlite`（内嵌 SQLite，FTS5 trigram 索引）、带连接池的 `ureq`、`notify`、`clap`。共 11 个直接依赖，一个自包含的二进制。
- **归档完整。** 每次同步会补齐最近一周内漏掉的日期，并在分数定稿后把每一天再抓取一次。
- **焦点只看标题。** `focus_keywords` 与 `fold_keywords` 只匹配标题，不匹配摘要；`focus_domains` 匹配链接域名。
- **为 launchd 常驻而设计。** `flock` 单实例锁、收到 `SIGTERM` / `SIGINT` 时做 WAL checkpoint、`O_APPEND` 安全的日志轮转、`00:00 UTC` 后 24 小时内带上昨日焦点，以及 Wi-Fi 唤醒后的指数退避重试。

## 开发

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

架构红线与贡献约定见 [`AGENTS.md`](AGENTS.md)。

## 数据归因与开源协议

摘要与评论译文来自 [Zeli](https://zeli.app/zh/docs)，全站评论检索来自 [Hacker News Algolia API](https://hn.algolia.com/api)。本项目以 [MIT License](LICENSE) 开源。
