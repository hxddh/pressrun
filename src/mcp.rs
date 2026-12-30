use std::io::{BufRead, Write};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::audit::build_skeptic_audit_report;
use crate::briefing::markdown_link_target;
use crate::client::{
    RadarFeeds, ZeliClient, PAPERS_FEED, PAPERS_TTL_SECS, SHOW_FEED, SHOW_TTL_SECS,
};
use crate::config::{AppConfig, APP_NAME};
use crate::db::{PaperRecord, Store, StoryRecord};
use crate::error::{PressrunError, Result};

const MAX_OUTPUT_CHARS: usize = 5_800;
pub const MAX_MCP_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_MCP_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_HEADER_LINE_BYTES: usize = 16 * 1024;

const RADAR_KINDS: [&str; 4] = ["all", "show", "papers", "ratioed"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcFraming {
    LineDelimited,
    ContentLength,
}

/// Builds the radar report. When `client` is set, only the feeds `kind` needs are refreshed
/// on demand (TTL-gated) with `fetch_timeout_ms` per request: MCP passes the short
/// `mcp_hydration_timeout_ms`, the CLI passes `sync_timeout_ms`.
///
/// | `kind`    | Show HN feed | Daily Papers feed | seed `latest.md` when no digest yet |
/// |-----------|--------------|-------------------|-------------------------------------|
/// | `all`     | yes          | yes               | yes                                 |
/// | `show`    | yes          | no                | no                                  |
/// | `papers`  | no           | yes               | no                                  |
/// | `ratioed` | no           | no                | yes                                 |
pub fn build_recent_radar_report(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    topic: Option<&str>,
    kind: &str,
    days: u32,
    fetch_timeout_ms: u64,
) -> Result<String> {
    if !RADAR_KINDS.contains(&kind) {
        return Err(PressrunError::Config(format!(
            "unknown radar kind `{kind}` (expected one of: {})",
            RADAR_KINDS.join(", ")
        )));
    }
    let include_stories = matches!(kind, "all" | "show" | "ratioed");
    let include_papers = matches!(kind, "all" | "papers");

    if let Some(cli) = client {
        let feeds = RadarFeeds {
            show: matches!(kind, "all" | "show"),
            papers: include_papers,
        };
        if feeds.show || feeds.papers {
            if let Err(e) = cli.sync_radar_feeds_with(store, false, feeds, fetch_timeout_ms) {
                eprintln!("[{APP_NAME}] radar on-demand sync warning: {e}");
            }
        }
        if matches!(kind, "all" | "ratioed") && store.latest_digest_story_date()?.is_none() {
            if let Err(e) = cli.sync_day_with_timeout(store, None, false, fetch_timeout_ms) {
                eprintln!("[{APP_NAME}] radar latest.md seed warning: {e}");
            }
        }
    }

    let stories = if include_stories {
        store.search_radar_stories(topic, kind == "show", kind == "ratioed", days, 5)?
    } else {
        Vec::new()
    };

    let papers = if include_papers {
        store.search_radar_papers(topic, days, 5)?
    } else {
        Vec::new()
    };

    let stale = stale_radar_note(store, client.is_some(), kind)?;
    if stories.is_empty() && papers.is_empty() {
        let scope = topic.unwrap_or("全部主题");
        return Ok(format!(
            "近 {days} 天本地雷达缓存中未找到匹配 \"{scope}\" (kind={kind}) 的记录。\n\n{}{stale}\n数据归因: via Zeli ({})",
            radar_coverage(store, kind)?,
            cfg.base_url
        ));
    }

    Ok(format_radar_results(
        topic,
        kind,
        days,
        &stories,
        &papers,
        &stale,
        &cfg.base_url,
    ))
}

/// The feeds `kind` depends on: display name, endpoint and freshness window.
fn radar_feeds_for(kind: &str) -> Vec<(&'static str, &'static str, i64)> {
    let mut feeds = Vec::new();
    if matches!(kind, "all" | "show") {
        feeds.push(("Show HN 榜", SHOW_FEED, SHOW_TTL_SECS));
    }
    if matches!(kind, "all" | "papers") {
        feeds.push(("每日论文", PAPERS_FEED, PAPERS_TTL_SECS));
    }
    feeds
}

/// Warns when a feed is older than its freshness window, i.e. offline or the refresh just failed.
/// Empty when everything is fresh.
fn stale_radar_note(store: &Store, online: bool, kind: &str) -> Result<String> {
    let now_ts = Utc::now().timestamp();
    let mut stale = Vec::new();
    for (name, path, ttl) in radar_feeds_for(kind) {
        if store.should_poll_endpoint(path, ttl, now_ts)? {
            stale.push(name);
        }
    }
    if stale.is_empty() {
        return Ok(String::new());
    }
    let why = if online {
        "本次刷新失败"
    } else {
        "离线模式，未刷新"
    };
    Ok(format!(
        "> ⚠ {why}：{}。结果只反映本地缓存。\n",
        stale.join("、")
    ))
}

/// What an empty result was searched in, so "not synced" is never mistaken for "does not exist".
/// Stories and papers come from different feeds and are listed separately.
fn radar_coverage(store: &Store, kind: &str) -> Result<String> {
    let range = |r: Option<(String, String)>| {
        r.map_or("尚无数据".to_string(), |(a, b)| format!("{a} .. {b}"))
    };
    let mut parts = Vec::new();
    if kind != "papers" {
        let digests = store
            .oldest_digest_story_date()?
            .zip(store.latest_digest_story_date()?);
        parts.push(format!("日报帖子 {}", range(digests)));
    }
    if matches!(kind, "all" | "papers") {
        parts.push(format!("论文 {}", range(store.paper_date_range()?)));
    }
    for (name, path, _) in radar_feeds_for(kind) {
        let last = store
            .get_endpoint_state(path)?
            .and_then(|(ts, _, _)| DateTime::from_timestamp(ts, 0))
            .map_or("从未成功".to_string(), |d| {
                d.format("%Y-%m-%d %H:%M UTC").to_string()
            });
        parts.push(format!("{name}上次刷新 {last}"));
    }
    Ok(format!("> 本地覆盖：{}\n", parts.join(" · ")))
}

pub fn serve_mcp_stdio<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
) -> Result<()> {
    while let Some((raw_payload, framing)) = read_next_rpc_frame(&mut reader)? {
        let msg: Value = match serde_json::from_str(&raw_payload) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_rpc_frame(&mut writer, &err_resp, framing)?;
                continue;
            }
        };

        let Some(req_id) = msg.get("id").cloned() else {
            continue;
        };

        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let response = handle_rpc_request(req_id, method, &params, store, client, cfg);
        write_rpc_frame(&mut writer, &response, framing)?;
    }
    Ok(())
}

/// Reads one line into `out`. A line longer than `max_bytes` is consumed up to its newline and
/// reported as `None`, so the stream stays in sync.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<usize>> {
    out.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        let newline = available.iter().position(|&b| b == b'\n');
        let take_len = newline.map_or(available.len(), |p| p + 1);
        oversized |= out.len() + take_len > max_bytes;
        if !oversized {
            out.extend_from_slice(&available[..take_len]);
        }
        reader.consume(take_len);
        if newline.is_some() || take_len == 0 {
            return Ok((!oversized).then_some(out.len()));
        }
    }
}

/// Reads the next request. `Err` means the stream can no longer be framed (bad `Content-Length`);
/// a broken line only yields a payload that fails JSON parsing, which is answered with `-32700`.
pub fn read_next_rpc_frame<R: BufRead>(reader: &mut R) -> Result<Option<(String, RpcFraming)>> {
    let mut line_buf = Vec::with_capacity(512);
    loop {
        match read_bounded_line(reader, &mut line_buf, MAX_MCP_LINE_BYTES)? {
            Some(0) => return Ok(None),
            Some(_) => {}
            None => return Ok(Some((String::new(), RpcFraming::LineDelimited))),
        }
        let line_str = String::from_utf8_lossy(&line_buf);
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(len_str) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let content_len: usize = len_str
                .trim()
                .parse()
                .map_err(|e| PressrunError::Parse(format!("Invalid Content-Length header: {e}")))?;

            if content_len > MAX_MCP_FRAME_BYTES {
                return Err(PressrunError::Parse(format!(
                    "MCP Content-Length {content_len} exceeds safety cap ({MAX_MCP_FRAME_BYTES} bytes)"
                )));
            }

            let mut hdr_buf = Vec::with_capacity(128);
            loop {
                let hn = read_bounded_line(reader, &mut hdr_buf, MAX_MCP_HEADER_LINE_BYTES)?;
                if hn == Some(0) || (hn.is_some() && hdr_buf.trim_ascii().is_empty()) {
                    break;
                }
            }

            let mut body_buf = vec![0u8; content_len];
            reader.read_exact(&mut body_buf)?;
            let body_str = String::from_utf8_lossy(&body_buf).into_owned();
            return Ok(Some((body_str, RpcFraming::ContentLength)));
        }

        return Ok(Some((trimmed.to_string(), RpcFraming::LineDelimited)));
    }
}

fn write_rpc_frame<W: Write>(writer: &mut W, payload: &Value, framing: RpcFraming) -> Result<()> {
    let serialized = serde_json::to_string(payload)?;
    match framing {
        RpcFraming::LineDelimited => {
            writeln!(writer, "{serialized}")?;
        }
        RpcFraming::ContentLength => {
            write!(
                writer,
                "Content-Length: {}\r\n\r\n{}",
                serialized.len(),
                serialized
            )?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn handle_rpc_request(
    id: Value,
    method: &str,
    params: &Value,
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
) -> Value {
    match method {
        "initialize" => {
            let client_proto =
                negotiate_protocol_version(params.get("protocolVersion").and_then(Value::as_str));
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": client_proto,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": APP_NAME,
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "hn_skeptic_audit",
                        "annotations": tool_annotations("HN Skeptic Audit", client.is_some()),
                        "description": "Before adopting a library, runtime or service, check what Hacker News commenters said about it. Searches a local bilingual archive and HN comments (via Algolia) and quotes only passages that name the subject, each linked to its comment: migrations, outages, benchmarks, pricing, maintainer replies. Also lists archived stories whose title names the subject. Quotes are unverified third-party opinions; the report says so when nothing was found or a source was unavailable.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "subject": {
                                    "type": "string",
                                    "description": "Name, domain, repo slug (e.g. rust/tokio), http(s) URL or CVE. The first word is the subject; keep its capitals (`Linear`, not `linear`) and add a qualifier when the name is ambiguous: `uv python`, `neon postgres`. English names work best; Chinese searches the local archive."
                                },
                                "days": {
                                    "type": "integer",
                                    "description": "Lookback window in days (default: 180).",
                                    "default": 180
                                }
                            },
                            "required": ["subject"]
                        }
                    },
                    {
                        "name": "hn_recent_radar",
                        "annotations": tool_annotations("HN Recent Radar", client.is_some()),
                        "description": "Query recent Show HN launches, high-controversy engineering threads, and HuggingFace daily AI papers (highlighting open-source githubRepo links and author participation).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "topic": {
                                    "type": "string",
                                    "description": "Optional topic keyword filter (English or Chinese)."
                                },
                                "kind": {
                                    "type": "string",
                                    "enum": RADAR_KINDS,
                                    "default": "all"
                                },
                                "days": {
                                    "type": "integer",
                                    "default": 14
                                }
                            }
                        }
                    }
                ]
            }
        }),
        "tools/call" => {
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match tool_name {
                "hn_skeptic_audit" => {
                    let subject = args.get("subject").and_then(Value::as_str).unwrap_or("");
                    let days = args
                        .get("days")
                        .and_then(Value::as_u64)
                        .map(|d| d.clamp(1, 3650) as u32)
                        .unwrap_or(180);

                    match build_skeptic_audit_report(store, client, cfg, subject, days) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => tool_err(id, format!("Audit failed: {e}")),
                    }
                }
                "hn_recent_radar" => {
                    let topic = args
                        .get("topic")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty());
                    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("all");
                    let days = args
                        .get("days")
                        .and_then(Value::as_u64)
                        .map(|d| d.clamp(1, 365) as u32)
                        .unwrap_or(14);

                    match build_recent_radar_report(
                        store,
                        client,
                        cfg,
                        topic,
                        kind,
                        days,
                        cfg.mcp_hydration_timeout_ms,
                    ) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => tool_err(id, format!("Radar query failed: {e}")),
                    }
                }
                other => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("Unknown tool: {other}") }
                }),
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {other}") }
        }),
    }
}

/// MCP protocol revisions this server implements, newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Echoes the client's requested revision when supported; otherwise (or when absent) answers with
/// the newest revision this server supports, as the MCP lifecycle spec prescribes.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_PROTOCOL_VERSIONS.iter().find(|v| **v == r))
        .copied()
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0])
}

/// Tool annotations: both tools only read (and cache) public HN data. `openWorldHint` reflects
/// whether upstream network access is enabled (`pressrun mcp` vs `pressrun mcp --offline`).
fn tool_annotations(title: &str, online: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": online
    })
}

fn tool_ok(id: Value, text: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }
    })
}

fn tool_err(id: Value, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": message }],
            "isError": true
        }
    })
}

pub(crate) fn append_related_papers_section(out: &mut String, papers: &[PaperRecord]) {
    if papers.is_empty() {
        return;
    }
    out.push_str("## 关联开源论文信号（Daily Papers）\n");
    for p in papers {
        let title = p.title_zh.as_deref().unwrap_or(&p.title_en);
        out.push_str(&format!(
            "- **{}** (`arXiv:{}` · 👍 {})",
            title, p.paper_id, p.upvotes
        ));
        if let Some(ref repo) = p.github_repo {
            out.push_str(&format!(" · [GitHub]({})", markdown_link_target(repo)));
        }
        out.push_str(&format!(
            " · [arXiv](https://arxiv.org/abs/{})\n",
            p.paper_id
        ));
    }
    out.push('\n');
}

fn format_radar_results(
    topic: Option<&str>,
    kind: &str,
    days: u32,
    stories: &[StoryRecord],
    papers: &[PaperRecord],
    stale_note: &str,
    base_url: &str,
) -> String {
    let base = base_url.trim_end_matches('/');
    let scope = topic.unwrap_or("全部");
    let mut out =
        format!("# HN 与每日论文技术雷达（主题：`{scope}` · 类型：`{kind}` · 近 {days} 天）\n\n");
    if !stale_note.is_empty() {
        out.push_str(stale_note);
        out.push('\n');
    }

    if !stories.is_empty() {
        out.push_str("## Hacker News 高信号项目与讨论\n\n");
        for s in stories {
            let zeli_url = format!("{base}/zh/story/{}", s.id);
            let hn_url = format!("https://news.ycombinator.com/item?id={}", s.id);
            out.push_str(&format!(
                "- **{}**（`{}` · ▲ {} · 💬 {}）— {} ",
                s.display_title_zh(),
                s.first_seen_date,
                s.score,
                s.comments_count,
                truncate_chars(s.display_summary(), 200)
            ));
            if let Some(ref u) = s.orig_url {
                out.push_str(&format!("[项目/原文]({}) · ", markdown_link_target(u)));
            }
            out.push_str(&format!("[HN]({hn_url}) · [Zeli]({zeli_url})\n"));
        }
        out.push('\n');
    }

    if !papers.is_empty() {
        out.push_str("## HuggingFace 每日 AI 论文（优先开源与作者答疑）\n\n");
        for p in papers {
            let title = p.title_zh.as_deref().unwrap_or(&p.title_en);
            let author_badge = if p.author_participating {
                " · `作者参与答疑`"
            } else {
                ""
            };
            let org = p
                .org_name
                .as_deref()
                .map(|o| format!(" · `{o}`"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- **{}** (`arXiv:{}`{} · 👍 {}{}) — {}",
                title,
                p.paper_id,
                org,
                p.upvotes,
                author_badge,
                truncate_chars(
                    p.summary_zh
                        .as_deref()
                        .or(p.summary_en.as_deref())
                        .unwrap_or(""),
                    200
                )
            ));
            if let Some(ref repo) = p.github_repo {
                out.push_str(&format!(" · [GitHub]({})", markdown_link_target(repo)));
            }
            if let Some(ref page) = p.project_page {
                out.push_str(&format!(" · [Project]({})", markdown_link_target(page)));
            }
            out.push_str(&format!(
                " · [arXiv](https://arxiv.org/abs/{})\n",
                p.paper_id
            ));
        }
        out.push('\n');
    }

    if out.chars().count() > MAX_OUTPUT_CHARS {
        out = truncate_markdown_safe(&out, MAX_OUTPUT_CHARS);
    }
    out.push_str(&format!("\n*数据与译文归因: via Zeli ({base})*"));
    out
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Truncates multi-line Markdown cleanly:
/// - snaps back to the last complete line when it lies within the trailing 25% of the budget, and
///   drops a trailing orphan comment header (`**[author](url)**` whose body was cut away);
/// - otherwise only backs off when the cut lands inside a genuinely unclosed `[label](url` link
///   (balanced-parenthesis URLs supported), never on ordinary brackets such as `arr[0]`;
/// - closes a dangling ```` ``` ```` fence with the same indentation / `>` quote prefix it opened with.
pub fn truncate_markdown_safe(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let mut head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_none() {
        return head;
    }

    let min_keep_bytes = (head.len() * 3) / 4;
    if let Some(nl_pos) = head.rfind('\n').filter(|&p| p >= min_keep_bytes) {
        head.truncate(nl_pos);
        drop_trailing_orphan_headers(&mut head);
        close_dangling_code_fence(&mut head);
        head.push_str("\n…");
        return head;
    }

    if let Some(cut_at) = unclosed_link_start(&head) {
        head.truncate(cut_at);
    }
    let mut out = head.trim_end().to_string();
    out.push('…');
    close_dangling_code_fence(&mut out);
    out
}

/// Removes trailing lines that are only a comment header such as `**[alice](https://…)**`
/// (optionally indented / quoted / followed by `：`), whose body did not survive truncation.
fn drop_trailing_orphan_headers(head: &mut String) {
    loop {
        let trimmed_len = head.trim_end().len();
        head.truncate(trimmed_len);
        let line_start = head.rfind('\n').map_or(0, |p| p + 1);
        let line = head[line_start..].trim_start_matches([' ', '>']).trim_end();
        let core = line.trim_end_matches(['：', ':']);
        let is_orphan_header = core.starts_with("**[") && core.ends_with(")**");
        if !is_orphan_header || line_start == 0 {
            return;
        }
        head.truncate(line_start);
    }
}

/// Returns the byte offset where a trailing, still-open Markdown link begins (including a preceding
/// `**` bold marker), or `None` when every `[label](url)` in `s` is closed.
fn unclosed_link_start(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut search_end = s.len();
    while let Some(rel) = s[..search_end].rfind("](") {
        let url_part = &s[rel + 2..];
        let mut depth = 0usize;
        let mut closed = false;
        let bare_url = match url_part.strip_prefix('<') {
            Some(angle) => {
                closed = angle.contains(">)");
                ""
            }
            None => url_part,
        };
        for ch in bare_url.chars() {
            match ch {
                '(' => depth += 1,
                ')' if depth == 0 => {
                    closed = true;
                    break;
                }
                ')' => depth -= 1,
                c if c.is_whitespace() => {
                    // Whitespace ends a bare link destination: this `](` was not a real link.
                    closed = true;
                    break;
                }
                _ => {}
            }
        }
        if closed {
            break;
        }
        // Walk backwards from `]` to its matching `[` (nested label brackets supported).
        let mut level = 0usize;
        let mut open_at = None;
        for idx in (0..rel).rev() {
            match bytes[idx] {
                b']' => level += 1,
                b'[' if level == 0 => {
                    open_at = Some(idx);
                    break;
                }
                b'[' => level -= 1,
                b'\n' => break,
                _ => {}
            }
        }
        match open_at {
            Some(open) => {
                let start = s[..open].strip_suffix("**").map_or(open, str::len);
                return Some(start);
            }
            None => search_end = rel,
        }
    }

    // A cut inside a bold `**[author` comment header (label never closed) is dropped as well.
    if let Some(open) = s.rfind("**[") {
        if !s[open..].contains(']') {
            return Some(open);
        }
    }
    None
}

fn close_dangling_code_fence(out: &mut String) {
    // Track the prefix (indentation and `>` quote markers) of the currently open fence.
    let mut open_prefix: Option<String> = None;
    for line in out.lines() {
        let rest = line.trim_start_matches([' ', '>']);
        if rest.starts_with("```") {
            let prefix = &line[..line.len() - rest.len()];
            open_prefix = match open_prefix {
                Some(_) => None,
                None => Some(prefix.to_string()),
            };
        }
    }
    if let Some(prefix) = open_prefix {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&prefix);
        out.push_str("```");
    }
}
