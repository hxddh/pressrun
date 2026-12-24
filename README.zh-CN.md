# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

单二进制的 Hacker News **本地“活字晨报”守护进程**（`today.md` + `saved.md`）与 **社区评价核查 MCP Server**（stdio JSON-RPC 2.0）。双语日报与评论译文来自 [Zeli](https://zeli.app/zh/docs)，全站评论检索来自官方 [HN Algolia API](https://hn.algolia.com/api)。

## 为什么用 pressrun？

1. **定版晨报（`today.md`），阅读位置不乱跳。** 英文与中文日报按 HN `item_id` 合并进同一个本地 SQLite WAL 库。每篇帖子在首次入库时就固定栏目（焦点深读 / 社区激辩 / 全榜定版 / 折叠快讯）和顺位，之后整点刷新只更新分数和热度徽章，不会打乱阅读位置。
2. **用 `[x]` 展开长评，收藏长期保留（`saved.md`）。** 在 Obsidian、Vim、VS Code、Zed 等任意编辑器里，把 `- [ ] 展开社区高赞长评 #hn-{id}` 改成 `[x]` 并保存，pressrun 就会拉取精选长评译文展开，同时把该帖存进 `saved.md`。在 `today.md` 改回 `[ ]` 只是收起评论；在 `saved.md` 改回 `[ ]` 才会移出收藏。这两个文件都会自动重写，只识别这些复选框，自己的批注请写在别的文件里。
3. **给 Coding Agent 的踩坑核查（`pressrun mcp`）。** 两个专注的 MCP 工具，让 Claude Code、Cursor、Codex 在推荐某个库或服务之前，先看看 HN 评论怎么说。每条引文都点名了查询对象，并附原评论链接。

## 安装

### 预编译二进制（推荐）

从 [GitHub Releases](https://github.com/hxddh/pressrun/releases) 下载对应平台的压缩包：`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu` 或 `aarch64-unknown-linux-gnu`。每个版本都附带 `SHA256SUMS.txt`。

```bash
VERSION=v0.5.1
TARGET=aarch64-apple-darwin   # 按你的平台选择
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/pressrun-${VERSION}-${TARGET}.tar.gz"
curl -fLO "https://github.com/hxddh/pressrun/releases/download/${VERSION}/SHA256SUMS.txt"
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
tar -xzf "pressrun-${VERSION}-${TARGET}.tar.gz"
install -m 755 "pressrun-${VERSION}-${TARGET}/pressrun" ~/.local/bin/pressrun   # 或 /usr/local/bin
```

### 使用 Cargo

```bash
cargo install --locked --git https://github.com/hxddh/pressrun --tag v0.5.1
```

## 快速上手

```bash
pressrun sync --backfill-days 30 --with-radar   # 回填最近 30 天双语归档，并同步 Show HN / 每日论文雷达
pressrun status                                 # 守护进程、归档覆盖与上游轮询状态
pressrun audit "rust/tokio" --days 90           # 查找点名某个库的 HN 评论（支持 slug、URL）
pressrun audit "uv python"                      # 名字有歧义时，加一个限定词
pressrun radar --kind show --days 14            # 近期 Show HN 新项目
```

日常使用：让 `pressrun sync --watch` 常驻（macOS 用 [launchd](#macos-launchd-后台常驻)，Linux 用任意进程管理器），打开 `today.md`，勾选复选框**并保存**。

**勾选后没反应？** 按这个顺序排查：

1. **保存了吗？** 只以磁盘上的文件为准。编辑器如果不会自动重新加载，请重新打开文件查看结果。
2. **守护进程在运行吗？** 用 `pressrun status` 查看。没有运行时，保存后手动执行 `pressrun reconcile`。
3. **文件对吗？** 只监听 `today.md` 和 `saved.md`。归档文件请执行 `pressrun reconcile --file <路径>`。
4. **评论就绪了吗？** 展开块会说明是详情页还没取到，还是暂无评论译文。保持勾选，后续同步会重试，补到的评论会出现在 `saved.md`。

## 文件位置

| 内容 | 默认路径 | 覆盖方式 |
|---|---|---|
| 晨报 | `~/Briefings/today.md` | `briefings_dir` / `--briefings-dir` |
| 收藏夹 | `~/Briefings/saved.md` | 同上 |
| 每日归档 | `~/Briefings/archive/YYYY-MM-DD.md` | 同上 |
| SQLite 数据库 | `~/.local/share/pressrun/pressrun.sqlite3` | `data_dir` / `--data-dir` |
| 配置文件（可选） | `~/.config/pressrun/config.toml` | `--config` |
| 守护进程日志 | `~/Library/Logs/pressrun/`（macOS）· `<data_dir>/logs/`（Linux） | |

可以从 [`config.example.toml`](config.example.toml) 开始配置。配置值和命令行路径参数中开头的 `~/` 会自动展开。环境变量 `PRESSRUN_BASE_URL`、`PRESSRUN_ALGOLIA_URL`、`PRESSRUN_USER_AGENT` 会覆盖对应的配置项。

**在 Obsidian 里阅读：** 把 `briefings_dir` 指向 vault 内的一个文件夹：

```toml
# ~/.config/pressrun/config.toml
briefings_dir = "~/Obsidian/MyVault/Briefings"
```

照常在 `today.md` 或 `saved.md` 里勾选复选框即可，`--watch` 守护进程会在一秒内响应每次保存。`archive/` 里的文件是副本：不会被监听，之后的同步也可能重写它们。

## macOS launchd 后台常驻

```bash
pressrun service install-launchd   # 写入 ~/Library/LaunchAgents/local.pressrun.daemon.plist（均为绝对路径）
launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"
launchctl kickstart -k gui/$(id -u)/local.pressrun.daemon
```

卸载：`launchctl bootout gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"`。[`contrib/launchd/`](contrib/launchd/local.pressrun.daemon.plist) 里有可手动编辑的模板。

## 命令速查

全局参数（所有子命令都可用）：`--config`、`--data-dir`、`--briefings-dir`、`--base-url`、`--user-agent`。

| 命令 | 用途 | 主要参数 |
|---|---|---|
| `sync` | 同步双语日报，写入 `today.md` 与 `archive/` | `--date`、`--backfill-days N`、`--with-radar`、`--force`、`--watch`、`--interval-secs`（≥ 900） |
| `reconcile` | 应用一次复选框修改（默认 `today.md`；对 `saved.md` 只同步收藏） | `--file`、`--date` |
| `audit <subject>` | 引用点名某个库、服务、域名、仓库 slug、URL 或 CVE 的 HN 评论 | `--days`（180）、`--offline` |
| `radar` | 近期 Show HN、高争议讨论与每日论文 | `--topic`、`--kind all\|show\|papers\|ratioed`、`--days`（14）、`--offline` |
| `status`（`doctor`） | 守护进程、数据库、工作区与日志诊断 | `--json` |
| `prune` | 删除 N 天前未收藏的帖子、论文、Algolia 缓存与 `archive/*.md` 文件 | `--keep-days`（90，最少 7） |
| `mcp` | 以 stdio 方式运行 MCP Server | `--offline` |
| `service print-plist` / `install-launchd` | 打印或安装 macOS LaunchAgent | `--label`、`--bin-path`、`--output`、`--interval-secs` |

## MCP 配置

```json
{
  "mcpServers": {
    "pressrun": { "command": "pressrun", "args": ["mcp"] }
  }
}
```

| 工具 | 参数 | 返回内容 |
|---|---|---|
| `hn_skeptic_audit` | `subject`（字符串，必填；名称、slug、`http(s)://` URL 或 CVE；名字有歧义时可追加限定词，如 `neon postgres`），`days`（整数，默认 180，范围 1–3650） | 最多 6 条点名该对象的 HN 评论引文（本地归档 + 一次 HN Algolia 评论检索，缓存 1 小时）、标题或域名点名它的归档帖子，以及关联论文；某个来源不可用时会明确说明 |
| `hn_recent_radar` | `topic`（字符串，可选），`kind`（`all` · `show` · `papers` · `ratioed`，默认 `all`），`days`（整数，默认 14，范围 1–365） | 近期 Show HN 新项目、高争议讨论与每日论文（优先列出开源仓库） |

两个工具都返回 Markdown。除非以 `pressrun mcp --offline` 运行，缺失或过期的数据会按需从上游拉取；刷新失败时会在结果里注明。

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
