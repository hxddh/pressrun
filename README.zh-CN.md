# pressrun

[English](README.md) · [简体中文](README.zh-CN.md)

单二进制 Hacker News **本地“活字晨报”守护进程**（`today.md` + `saved.md`）与 **生产踩坑护栏 MCP Server**（`stdio` JSON-RPC 2.0）。底层基于 [Zeli](https://zeli.app/zh/docs) 双语镜像与 [HN Algolia API](https://hn.algolia.com/api) 长尾及二级评论回退构建。

## 核心特性

1. **活字定版晨报（`today.md`）与晨间 24h 余温结转**：
   - 将英文（`/digest/*.md`）与中文（`/zh/digest/*.md`）日报按 HN `item_id` 合并进单一本地 SQLite WAL 数据库。
   - 首次入库即锁定栏目分桶（焦点深读 / 社区激辩 / 全榜定版 / 泛快讯折叠）与 `(印次, 顺位)`，后续整点刷新只原地更新分数与热度徽章，绝不打乱阅读视线；跨 `00:00 UTC` 早高峰新帖不足时自动附带昨日焦点结转。
2. **编辑器内 `[x]` 交互展开与永久收藏解耦（`saved.md`）**：
   - 在 Obsidian、Vim、VS Code 或任意编辑器中将 `- [ ] 展开社区高赞长评 #hn-{id}` 改为 `[x]` 保存，后台 `FSEvents` 监听（60ms 防抖合并）即刻按需拉取精选长评译文展开，并自动将该帖沉淀至 `saved.md`；看后在 `today.md` 改回 `[ ]` 仅收起折叠块，不会丢失收藏。
3. **Coding Agent 生产踩坑护栏（`pressrun mcp`）**：
   - 仅暴露 `hn_skeptic_audit` 与 `hn_recent_radar` 两个高信噪比工具（自适应 `NDJSON` 与 `Content-Length` 双帧协议），并发拉取 Zeli 长评与 Algolia 二楼作者辟谣，本地未收录的长尾库自动回退检索 Algolia 主帖与 `Ask HN` 评论全文并落库缓存。

## 极简工程约束

- **零异步运行时、零 SDK 膨胀**：纯同步 Rust 实现（`rusqlite` 内嵌 SQLite FTS5 `trigram` + `ureq` Keep-Alive 连接池 + `std::thread::scope`），仅 11 个直接依赖，单二进制开箱即用。
- **生产级常驻可靠性**：`flock` 单实例排他锁、`SIGTERM`/`SIGINT` WAL 刷盘优雅退出、`O_APPEND` 防稀疏空洞日志轮转、笔记本休眠唤醒指数退避重连，自带 `pressrun status`（`doctor`）诊断与 `pressrun prune` 冷数据清理。

## 安装与快速上手

```bash
git clone https://github.com/hxddh/pressrun.git
cd pressrun
cargo install --path .

# 回填最近 30 天双语不可变归档并同步技术雷达
pressrun sync --backfill-days 30 --with-radar

# 查看守护进程与本地归档健康度（支持 --json）
pressrun status

# 终端审计技术栈踩坑记录（支持 rust/tokio 等复合词与中英文混搜）
pressrun audit "rust/tokio" --days 90
pressrun radar --kind all --days 14
```

## macOS `launchd` 后台常驻配置

```bash
pressrun service install-launchd
launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/local.pressrun.daemon.plist"
launchctl kickstart -k gui/$(id -u)/local.pressrun.daemon
```

## MCP 配置（Claude Code / Cursor / Codex）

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

## 数据归因与开源协议

摘要与精选评论译文数据源于 [Zeli](https://zeli.app/zh/docs)，长尾帖子与二级回复数据源于 [Hacker News Algolia API](https://hn.algolia.com/api)。本项目基于 [MIT License](LICENSE) 开源。
