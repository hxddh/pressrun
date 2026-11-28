use std::io::{BufRead, Write};
use std::thread;

use chrono::Utc;
use serde_json::{json, Value};

use crate::algolia::{
    compact_inline_markdown, fetch_algolia_long_tail_bundle, fetch_top_comment_rebuttal_with_agent,
    first_comment_id_in_markdown, format_rebuttal_markdown_line,
    splice_rebuttal_line_under_first_comment, AlgoliaLongTailBundle,
};
use crate::briefing::markdown_link_target;
use crate::client::{FetchOutcome, RadarFeeds, ZeliClient};
use crate::config::{AppConfig, APP_NAME};
use crate::db::{HydrationState, PaperRecord, SkepticHit, Store, StoryRecord};
use crate::error::{PressrunError, Result};
use crate::parser::{extract_searchable_domain, parse_story_md};

const MAX_OUTPUT_CHARS: usize = 5_800;
pub const MAX_MCP_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_MCP_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_HEADER_LINE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcFraming {
    LineDelimited,
    ContentLength,
}

pub fn build_skeptic_audit_report(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    subject: &str,
    days: u32,
) -> Result<String> {
    let normalized_subject = normalize_audit_subject(subject);
    let subject_trimmed = normalized_subject.as_str();
    if subject_trimmed.is_empty() {
        return Ok("参数错误：`subject` 不能为空。".to_string());
    }

    let now_ts = Utc::now().timestamp();
    let related_papers = store
        .search_related_papers(subject_trimmed, days, 2)
        .unwrap_or_default();
    let mut hits = store.search_skeptic(subject_trimmed, days, 3)?;

    if hits.is_empty() {
        if let Ok(Some(cached_bundle)) =
            store.load_algolia_bundle(subject_trimmed, days, 3600, client.is_none(), now_ts)
        {
            if !cached_bundle.is_empty() {
                return Ok(format_algolia_fallback_bundle(
                    subject_trimmed,
                    days,
                    &cached_bundle,
                    &related_papers,
                    true,
                ));
            }
        }

        if let Some(cli) = client.filter(|_| cfg.algolia_fallback) {
            match fetch_algolia_long_tail_bundle(
                cfg,
                Some(cli.fast_agent()),
                subject_trimmed,
                days,
                3,
            ) {
                Ok(bundle) if !bundle.is_empty() => {
                    let _ = store.save_algolia_bundle(subject_trimmed, days, &bundle, now_ts);
                    return Ok(format_algolia_fallback_bundle(
                        subject_trimmed,
                        days,
                        &bundle,
                        &related_papers,
                        false,
                    ));
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[{APP_NAME} mcp] algolia fallback warning: {e}");
                }
            }
        }

        if !related_papers.is_empty() {
            let mut out = format!(
                "# 社区与开源论文审视报告：`{subject_trimmed}`（HN 讨论零匹配，命中 {} 篇关联论文）\n\n",
                related_papers.len()
            );
            append_related_papers_section(&mut out, &related_papers);
            out.push_str(&format!("\n*数据归因: via Zeli ({})*", cfg.base_url));
            return Ok(out);
        }

        return Ok(format!(
            "未在本地近 {days} 天双语归档与长尾检索中找到关于 \"{subject_trimmed}\" 的 Hacker News 讨论记录（零匹配，请勿推断或编造社区评价）。\n\n数据归因: via Zeli ({})",
            cfg.base_url
        ));
    }

    if let Some(cli) = client {
        let tasks: Vec<(usize, i64, Option<String>)> = hits
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                h.story.hydration_state != HydrationState::Sealed && now_ts >= h.story.next_retry_at
            })
            .map(|(idx, h)| (idx, h.story.id, h.story.etag.clone()))
            .collect();

        let pre_existing_rebuttal_cid: Option<i64> = if cfg.algolia_fallback
            && hits[0].story.top_rebuttal_md.is_none()
            && should_refresh_rebuttal(&hits[0].story, now_ts)
        {
            hits[0]
                .story
                .comments_md
                .as_deref()
                .and_then(first_comment_id_in_markdown)
        } else {
            None
        };

        if !tasks.is_empty() || pre_existing_rebuttal_cid.is_some() {
            let timeout_ms = cfg.mcp_hydration_timeout_ms;
            let shared_agent = cli.fast_agent();
            let (fetched, concurrent_reb) = thread::scope(|s| {
                let zeli_handles: Vec<_> = tasks
                    .into_iter()
                    .map(|(idx, sid, etag)| {
                        s.spawn(move || {
                            let path = format!("/zh/story/{sid}.md");
                            let res = cli.fetch_path(&path, etag.as_deref(), timeout_ms);
                            (idx, sid, res)
                        })
                    })
                    .collect();

                let reb_handle = pre_existing_rebuttal_cid.map(|cid| {
                    s.spawn(move || {
                        fetch_top_comment_rebuttal_with_agent(cfg, Some(shared_agent), cid)
                    })
                });

                let zeli_results: Vec<_> = zeli_handles
                    .into_iter()
                    .filter_map(|jh| jh.join().ok())
                    .collect();
                let reb_res = reb_handle.and_then(|jh| jh.join().ok()).flatten();
                (zeli_results, reb_res)
            });

            for (idx, sid, outcome_res) in fetched {
                match outcome_res {
                    Ok(FetchOutcome::Ok { body, etag }) => {
                        if let Ok(parsed) = parse_story_md(&body) {
                            let _ = store.apply_story_detail(
                                &parsed,
                                etag.as_deref(),
                                cfg.mature_hours,
                                now_ts,
                            );
                        }
                    }
                    Ok(FetchOutcome::NotModified) => {
                        let _ = store.record_story_not_modified(sid, cfg.mature_hours, now_ts);
                    }
                    Ok(FetchOutcome::NotFound) => {
                        let _ = store.record_story_404_backoff(sid, 900, now_ts);
                    }
                    Err(e) => {
                        eprintln!("[{APP_NAME} mcp] lazy hydration fallback for story {sid}: {e}");
                    }
                }
                if let Ok(Some(refreshed)) = store.get_story(sid) {
                    hits[idx].story = refreshed;
                }
            }

            if pre_existing_rebuttal_cid.is_some() {
                let reb_md = concurrent_reb.as_ref().map(format_rebuttal_markdown_line);
                let _ = store.save_story_rebuttal(hits[0].story.id, reb_md.as_deref(), now_ts);
                if let Some(md) = reb_md {
                    hits[0].story.top_rebuttal_md = Some(md);
                }
                hits[0].story.rebuttal_fetched_at = now_ts;
            }
        }

        if pre_existing_rebuttal_cid.is_none()
            && cfg.algolia_fallback
            && hits[0].story.top_rebuttal_md.is_none()
            && should_refresh_rebuttal(&hits[0].story, now_ts)
        {
            if let Some(c_id) = hits[0]
                .story
                .comments_md
                .as_deref()
                .and_then(first_comment_id_in_markdown)
            {
                let reb = fetch_top_comment_rebuttal_with_agent(cfg, Some(cli.fast_agent()), c_id);
                let reb_md = reb.as_ref().map(format_rebuttal_markdown_line);
                let _ = store.save_story_rebuttal(hits[0].story.id, reb_md.as_deref(), now_ts);
                if let Some(md) = reb_md {
                    hits[0].story.top_rebuttal_md = Some(md);
                }
                hits[0].story.rebuttal_fetched_at = now_ts;
            }
        }
    }

    Ok(format_skeptic_hits(
        subject_trimmed,
        days,
        &hits,
        &related_papers,
        &cfg.base_url,
    ))
}

/// Turns `http(s)://` URL subjects into the same searchable key the archive stores in `orig_domain`
/// (`github.com/owner/repo` without `.git`, or the bare host), leaving every other subject untouched.
pub fn normalize_audit_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let scheme_len = if lower.starts_with("https://") { 8 } else { 7 };
        let canonical = format!("{}{}", &lower[..scheme_len], &trimmed[scheme_len..]);
        if let Some(key) = extract_searchable_domain(&canonical) {
            return key;
        }
    }
    trimmed.to_string()
}

fn should_refresh_rebuttal(story: &StoryRecord, now_ts: i64) -> bool {
    if story.rebuttal_fetched_at == 0 {
        return true;
    }
    if story.hydration_state == HydrationState::Sealed {
        return false;
    }
    now_ts - story.rebuttal_fetched_at >= 900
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

    if stories.is_empty() && papers.is_empty() {
        let scope = topic.unwrap_or("全部主题");
        return Ok(format!(
            "近 {days} 天本地雷达缓存中未找到匹配 \"{scope}\" (kind={kind}) 的记录。\n\n数据归因: via Zeli ({})",
            cfg.base_url
        ));
    }

    Ok(format_radar_results(
        topic,
        kind,
        days,
        &stories,
        &papers,
        &cfg.base_url,
    ))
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

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    out.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(out.len());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = nl_pos + 1;
            if out.len() + take_len > max_bytes {
                reader.consume(take_len);
                return Err(PressrunError::Parse(format!(
                    "MCP input line exceeded {max_bytes} bytes limit"
                )));
            }
            out.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            return Ok(out.len());
        }
        let chunk_len = available.len();
        if out.len() + chunk_len > max_bytes {
            reader.consume(chunk_len);
            return Err(PressrunError::Parse(format!(
                "MCP input line exceeded {max_bytes} bytes limit"
            )));
        }
        out.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

pub fn read_next_rpc_frame<R: BufRead>(reader: &mut R) -> Result<Option<(String, RpcFraming)>> {
    let mut line_buf = Vec::with_capacity(512);
    loop {
        let n = read_bounded_line(reader, &mut line_buf, MAX_MCP_LINE_BYTES)?;
        if n == 0 {
            return Ok(None);
        }
        let line_str = std::str::from_utf8(&line_buf)
            .map_err(|e| PressrunError::Parse(format!("Invalid UTF-8 in MCP line: {e}")))?;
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
                if hn == 0 {
                    break;
                }
                let hdr_str = std::str::from_utf8(&hdr_buf).map_err(|e| {
                    PressrunError::Parse(format!("Invalid UTF-8 in MCP header: {e}"))
                })?;
                if hdr_str.trim().is_empty() {
                    break;
                }
            }

            let mut body_buf = vec![0u8; content_len];
            reader.read_exact(&mut body_buf)?;
            let body_str = String::from_utf8(body_buf)
                .map_err(|e| PressrunError::Parse(format!("Invalid UTF-8 in MCP frame: {e}")))?;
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
                        "description": "Search bilingual Hacker News archives, top engineer comments (via Zeli), cached 2nd-level rebuttals, long-tail Algolia stories & Ask HN comments, and related open-source papers for real-world production postmortems, benchmark critiques, security lags, and billing gotchas before adopting a library, runtime, or service.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "subject": {
                                    "type": "string",
                                    "description": "Library, binary, service, domain, repo slug (e.g. rust/tokio), or CVE to audit (supports English and Chinese)."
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
                                    "enum": ["all", "show", "papers", "ratioed"],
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

fn append_related_papers_section(out: &mut String, papers: &[PaperRecord]) {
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

fn format_skeptic_hits(
    subject: &str,
    days: u32,
    hits: &[SkepticHit],
    related_papers: &[PaperRecord],
    base_url: &str,
) -> String {
    let base = base_url.trim_end_matches('/');
    let mut out = format!(
        "# HN 生产踩坑与社区审视报告：`{subject}`（近 {days} 天 Top {} 信号）\n\n",
        hits.len()
    );

    let per_hit_comment_budget = 1_150usize;

    for (idx, hit) in hits.iter().enumerate() {
        let s = &hit.story;
        let snap_date = s.submitted_date.as_deref().unwrap_or(&s.first_seen_date);
        let zeli_url = format!("{base}/zh/story/{}", s.id);
        let hn_url = format!("https://news.ycombinator.com/item?id={}", s.id);

        out.push_str(&format!("## [{}] {}", idx + 1, s.display_title_zh()));
        if let (Some(en), Some(zh)) = (&s.title_en, &s.title_zh) {
            if en != zh {
                out.push_str(&format!(" ({en})"));
            }
        }
        out.push('\n');

        out.push_str(&format!(
            "- **快照指标**：`{snap_date}` · ▲ {} · 💬 {}（争议比 `{:.2}`）\n",
            s.score,
            s.comments_count,
            s.controversy_ratio()
        ));
        out.push_str("- **溯源链接**：");
        if let Some(ref u) = s.orig_url {
            out.push_str(&format!("[原文]({}) · ", markdown_link_target(u)));
        }
        out.push_str(&format!(
            "[HN 讨论原帖]({hn_url}) · [Zeli 镜像]({zeli_url})\n"
        ));

        let sum = s.display_summary();
        if !sum.is_empty() {
            out.push_str(&format!(
                "- **【原文核心主张】**：{}\n",
                truncate_chars(sum, 360)
            ));
        }
        if let Some(ref q) = s.key_quote {
            out.push_str(&format!("  > 原文金句：\"{}\"\n", truncate_chars(q, 200)));
        }

        if let Some(ref c_md) = s.comments_md {
            out.push_str("- **【HN 工程师质疑与实测反馈】**：\n");
            let enriched =
                splice_rebuttal_line_under_first_comment(c_md, s.top_rebuttal_md.as_deref());
            let trimmed_comments = truncate_markdown_safe(&enriched, per_hit_comment_budget);
            for line in trimmed_comments.lines() {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str("- **【HN 工程师质疑与实测反馈】**：*（当前仅缓存摘要快照，高赞长评尚未生成或处于离线模式；请结合 HN 原帖核查。）*\n");
        }
        out.push('\n');
    }

    append_related_papers_section(&mut out, related_papers);

    if out.chars().count() > MAX_OUTPUT_CHARS {
        // The budget notice carries its own `…`, so truncate without the default ellipsis.
        out = truncate_markdown_inner(&out, MAX_OUTPUT_CHARS, false);
        out.push_str("\n\n…（已按上下文预算截断）");
    }

    out.push_str(&format!(
        "\n*注：分数与评论数为抓取快照，AI 摘要与评论译文未经人工核查 · via Zeli ({base})*"
    ));
    out
}

fn format_algolia_fallback_bundle(
    subject: &str,
    days: u32,
    bundle: &AlgoliaLongTailBundle,
    related_papers: &[PaperRecord],
    from_cache: bool,
) -> String {
    let total_hits = bundle.stories.len() + bundle.field_comments.len();
    let cache_tag = if from_cache {
        " · 本地 SQLite 缓存"
    } else {
        ""
    };
    let mut out = format!(
        "# HN 长尾社区审视报告：`{subject}`（Zeli 首页归档未收录，经 HN Algolia 近 {days} 天兜底命中 {total_hits} 条{cache_tag}）\n\n"
    );

    for (idx, h) in bundle.stories.iter().enumerate() {
        let hn_url = format!("https://news.ycombinator.com/item?id={}", h.id);
        out.push_str(&format!("## [{}] {}\n", idx + 1, h.title));
        out.push_str(&format!(
            "- **快照指标**：`{}` · ▲ {} · 💬 {}\n",
            h.created_date, h.points, h.num_comments
        ));
        out.push_str("- **溯源链接**：");
        if let Some(ref u) = h.url {
            out.push_str(&format!("[原文]({}) · ", markdown_link_target(u)));
        }
        out.push_str(&format!("[HN 讨论原帖]({hn_url})\n"));

        if !h.top_comments.is_empty() {
            out.push_str("- **【HN 社区评论与二级回应】**：\n");
            for c in &h.top_comments {
                let c_url = format!("https://news.ycombinator.com/item?id={}", c.id);
                out.push_str(&format!(
                    "  **[{}]({c_url})**：{}\n",
                    c.author,
                    compact_inline_markdown(&c.text, 320)
                ));
                if let Some(ref reb) = c.top_reply {
                    let r_url = format!("https://news.ycombinator.com/item?id={}", reb.comment_id);
                    out.push_str(&format!(
                        "  > ↳ **[二楼回应 · {}]({r_url})**：{}\n",
                        reb.author,
                        compact_inline_markdown(&reb.body, 240)
                    ));
                }
            }
        }
        out.push('\n');
    }

    if !bundle.field_comments.is_empty() {
        out.push_str("## 关联讨论串内的工程师实战踩坑评论（Ask HN / 评论全文检索）\n\n");
        for c in &bundle.field_comments {
            let c_url = format!("https://news.ycombinator.com/item?id={}", c.comment_id);
            let s_url = format!("https://news.ycombinator.com/item?id={}", c.story_id);
            out.push_str(&format!(
                "- **[{}]({c_url})** 于《[{}]({s_url})》（`{}`）：{}\n",
                c.author,
                c.story_title,
                c.created_date,
                compact_inline_markdown(&c.text, 360)
            ));
        }
        out.push('\n');
    }

    append_related_papers_section(&mut out, related_papers);

    if out.chars().count() > MAX_OUTPUT_CHARS {
        out = truncate_markdown_safe(&out, MAX_OUTPUT_CHARS);
    }
    out.push_str("\n*数据源: Hacker News Algolia API (https://hn.algolia.com)*");
    out
}

fn format_radar_results(
    topic: Option<&str>,
    kind: &str,
    days: u32,
    stories: &[StoryRecord],
    papers: &[PaperRecord],
    base_url: &str,
) -> String {
    let base = base_url.trim_end_matches('/');
    let scope = topic.unwrap_or("全部");
    let mut out =
        format!("# HN 与每日论文技术雷达（主题：`{scope}` · 类型：`{kind}` · 近 {days} 天）\n\n");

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

fn truncate_chars(s: &str, max_chars: usize) -> String {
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
    truncate_markdown_inner(s, max_chars, true)
}

fn truncate_markdown_inner(s: &str, max_chars: usize, with_ellipsis: bool) -> String {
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
        if with_ellipsis {
            head.push_str("\n…");
        }
        return head;
    }

    if let Some(cut_at) = unclosed_link_start(&head) {
        head.truncate(cut_at);
    }
    let mut out = head.trim_end().to_string();
    if with_ellipsis {
        out.push('…');
    }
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
