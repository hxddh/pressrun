use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::client::read_bounded_utf8_body;
use crate::config::AppConfig;
use crate::error::{PressrunError, Result};
use crate::parser::extract_hn_id_from_url;

const MAX_ALGOLIA_BODY_BYTES: u64 = 8 * 1024 * 1024;
static FALLBACK_ALGOLIA_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

fn default_pooled_algolia_agent(timeout_ms: u64) -> &'static ureq::Agent {
    FALLBACK_ALGOLIA_AGENT.get_or_init(|| {
        let ms = timeout_ms.max(500);
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(ms))
            .timeout_read(Duration::from_millis(ms))
            .timeout(Duration::from_millis(ms.saturating_add(400)))
            .build()
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuttalReply {
    pub comment_id: i64,
    pub author: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlgoliaStoryHit {
    pub id: i64,
    pub title: String,
    pub url: Option<String>,
    pub points: i64,
    pub num_comments: i64,
    pub created_date: String,
    #[serde(default)]
    pub created_ts: Option<i64>,
    pub top_comments: Vec<AlgoliaCommentSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlgoliaCommentSummary {
    pub id: i64,
    pub author: String,
    pub text: String,
    pub top_reply: Option<RebuttalReply>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlgoliaCommentHit {
    pub comment_id: i64,
    pub story_id: i64,
    pub story_title: String,
    pub story_url: Option<String>,
    pub author: String,
    pub created_date: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlgoliaLongTailBundle {
    pub stories: Vec<AlgoliaStoryHit>,
    pub field_comments: Vec<AlgoliaCommentHit>,
}

impl AlgoliaLongTailBundle {
    pub fn is_empty(&self) -> bool {
        self.stories.is_empty() && self.field_comments.is_empty()
    }
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    hits: Vec<SearchHitRaw>,
}

#[derive(Debug, Deserialize)]
struct SearchHitRaw {
    #[serde(rename = "objectID")]
    object_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    points: Option<i64>,
    #[serde(default)]
    num_comments: Option<i64>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    created_at_i: Option<i64>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    comment_text: Option<String>,
    #[serde(default)]
    story_id: Option<i64>,
    #[serde(default)]
    story_title: Option<String>,
    #[serde(default)]
    story_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ItemNode {
    id: i64,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    children: Vec<ItemNode>,
}

pub fn first_comment_id_in_markdown(comments_md: &str) -> Option<i64> {
    for line in comments_md.lines() {
        if line.starts_with("**[") && line.contains("item?id=") {
            if let Some(id) = extract_hn_id_from_url(line) {
                return Some(id);
            }
        }
    }
    None
}

/// Flattens comment text onto one Markdown line and truncates it to `max_chars` without leaving an
/// unbalanced inline-code backtick (multi-line ```` ``` ```` fences collapse to single backticks).
pub fn compact_inline_markdown(text: &str, max_chars: usize) -> String {
    let flat = text
        .replace("```", "`")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = flat.chars();
    let mut head: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    if head.matches('`').count() % 2 == 1 {
        head.push('`');
    }
    if truncated {
        head.push('…');
    }
    head
}

pub fn format_rebuttal_markdown_line(r: &RebuttalReply) -> String {
    let reb_url = format!("https://news.ycombinator.com/item?id={}", r.comment_id);
    let compact_body = compact_inline_markdown(&r.body, 280);
    format!(
        "> ↳ **[二楼回应/补充 · {}]({reb_url})**：{}",
        r.author, compact_body
    )
}

/// Splices a cached 2nd-level rebuttal line directly beneath the first `**[author](url)**` comment block.
pub fn splice_rebuttal_line_under_first_comment(c_md: &str, reb_md: Option<&str>) -> String {
    let Some(r_line) = reb_md.filter(|s| !s.is_empty()) else {
        return c_md.to_string();
    };
    if let Some(split_pos) = c_md.find("\n\n**[") {
        let (first_block, rest) = c_md.split_at(split_pos);
        format!("{first_block}\n{r_line}{rest}")
    } else {
        format!("{c_md}\n{r_line}")
    }
}

pub fn fetch_top_comment_rebuttal(cfg: &AppConfig, comment_id: i64) -> Option<RebuttalReply> {
    fetch_top_comment_rebuttal_with_agent(cfg, None, comment_id)
}

pub fn fetch_top_comment_rebuttal_with_agent(
    cfg: &AppConfig,
    shared_agent: Option<&ureq::Agent>,
    comment_id: i64,
) -> Option<RebuttalReply> {
    if !cfg.algolia_fallback {
        return None;
    }
    let agent =
        shared_agent.unwrap_or_else(|| default_pooled_algolia_agent(cfg.mcp_hydration_timeout_ms));
    let url = format!(
        "{}/api/v1/items/{comment_id}",
        cfg.algolia_base_url.trim_end_matches('/')
    );
    let node: ItemNode = fetch_algolia_json(agent, &url, &cfg.user_agent).ok()?;
    pick_first_substantive_reply(&node.children)
}

pub fn fetch_algolia_long_tail(
    cfg: &AppConfig,
    subject: &str,
    days: u32,
    limit: usize,
) -> Result<Vec<AlgoliaStoryHit>> {
    fetch_algolia_long_tail_with_agent(cfg, None, subject, days, limit)
}

pub fn fetch_algolia_long_tail_with_agent(
    cfg: &AppConfig,
    shared_agent: Option<&ureq::Agent>,
    subject: &str,
    days: u32,
    limit: usize,
) -> Result<Vec<AlgoliaStoryHit>> {
    let agent =
        shared_agent.unwrap_or_else(|| default_pooled_algolia_agent(cfg.mcp_hydration_timeout_ms));
    let cutoff_ts = (Utc::now() - chrono::Duration::days(i64::from(days))).timestamp();
    let encoded_q = percent_encode_query(subject.trim());
    let search_url = format!(
        "{}/api/v1/search?query={encoded_q}&tags=story&numericFilters=created_at_i>{cutoff_ts}&hitsPerPage={limit}",
        cfg.algolia_base_url.trim_end_matches('/')
    );

    let resp: SearchResponse = fetch_algolia_json(agent, &search_url, &cfg.user_agent)?;

    let raw_hits: Vec<SearchHitRaw> = resp.hits.into_iter().take(limit).collect();
    if raw_hits.is_empty() {
        return Ok(Vec::new());
    }

    let base = cfg.algolia_base_url.trim_end_matches('/').to_string();
    let ua = cfg.user_agent.clone();

    let item_trees: Vec<Option<ItemNode>> = thread::scope(|s| {
        let handles: Vec<_> = raw_hits
            .iter()
            .map(|h| {
                let item_url = format!("{base}/api/v1/items/{}", h.object_id);
                let ua_ref = &ua;
                s.spawn(move || fetch_algolia_json::<ItemNode>(agent, &item_url, ua_ref).ok())
            })
            .collect();
        handles
            .into_iter()
            .map(|jh| jh.join().ok().flatten())
            .collect()
    });

    let mut out = Vec::with_capacity(raw_hits.len());
    for (hit, tree_opt) in raw_hits.into_iter().zip(item_trees) {
        let Ok(id) = hit.object_id.parse::<i64>() else {
            continue;
        };
        let Some(title) = hit.title.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        let created_date = hit
            .created_at
            .as_deref()
            .and_then(|s| s.get(0..10))
            .map(ToString::to_string)
            .or_else(|| {
                hit.created_at_i
                    .and_then(|ts| DateTime::from_timestamp(ts, 0))
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
            })
            .unwrap_or_else(|| "unknown".to_string());

        let mut top_comments = Vec::new();
        if let Some(tree) = tree_opt {
            for child in tree.children.iter().take(3) {
                if let (Some(author), Some(raw_html)) = (&child.author, &child.text) {
                    let clean = strip_hn_html(raw_html);
                    if !clean.is_empty() {
                        top_comments.push(AlgoliaCommentSummary {
                            id: child.id,
                            author: author.clone(),
                            text: clean,
                            top_reply: pick_first_substantive_reply(&child.children),
                        });
                    }
                }
            }
        }

        out.push(AlgoliaStoryHit {
            id,
            title,
            url: hit.url.filter(|u| !u.is_empty()),
            points: hit.points.unwrap_or(0),
            num_comments: hit.num_comments.unwrap_or(0),
            created_date,
            created_ts: hit.created_at_i,
            top_comments,
        });
    }

    Ok(out)
}

pub fn fetch_algolia_comment_mentions(
    cfg: &AppConfig,
    shared_agent: Option<&ureq::Agent>,
    subject: &str,
    days: u32,
    limit: usize,
) -> Result<Vec<AlgoliaCommentHit>> {
    let agent =
        shared_agent.unwrap_or_else(|| default_pooled_algolia_agent(cfg.mcp_hydration_timeout_ms));
    let cutoff_ts = (Utc::now() - chrono::Duration::days(i64::from(days))).timestamp();
    let encoded_q = percent_encode_query(subject.trim());
    let comment_url = format!(
        "{}/api/v1/search?query={encoded_q}&tags=comment&numericFilters=created_at_i>{cutoff_ts}&hitsPerPage={}",
        cfg.algolia_base_url.trim_end_matches('/'),
        limit.saturating_mul(2).max(4)
    );

    let resp: SearchResponse = fetch_algolia_json(agent, &comment_url, &cfg.user_agent)?;

    let mut out = Vec::new();
    for hit in resp.hits {
        if out.len() >= limit {
            break;
        }
        let Ok(comment_id) = hit.object_id.parse::<i64>() else {
            continue;
        };
        let Some(raw_comment) = hit.comment_text.as_deref() else {
            continue;
        };
        let clean_text = strip_hn_html(raw_comment);
        if clean_text.chars().count() < 20 {
            continue;
        }
        let story_id = hit.story_id.unwrap_or(comment_id);
        let story_title = hit
            .story_title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("HN Thread #{story_id}"));
        let author = hit.author.unwrap_or_else(|| "hn_user".to_string());
        let created_date = hit
            .created_at
            .as_deref()
            .and_then(|s| s.get(0..10))
            .map(ToString::to_string)
            .or_else(|| {
                hit.created_at_i
                    .and_then(|ts| DateTime::from_timestamp(ts, 0))
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
            })
            .unwrap_or_else(|| "unknown".to_string());

        out.push(AlgoliaCommentHit {
            comment_id,
            story_id,
            story_title,
            story_url: hit.story_url.filter(|u| !u.is_empty()),
            author,
            created_date,
            text: clean_text,
        });
    }
    Ok(out)
}

pub fn fetch_algolia_long_tail_bundle(
    cfg: &AppConfig,
    shared_agent: Option<&ureq::Agent>,
    subject: &str,
    days: u32,
    limit: usize,
) -> Result<AlgoliaLongTailBundle> {
    let stories = fetch_algolia_long_tail_with_agent(cfg, shared_agent, subject, days, limit)?;
    let field_comments = if stories.is_empty() {
        fetch_algolia_comment_mentions(cfg, shared_agent, subject, days, limit).unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(AlgoliaLongTailBundle {
        stories,
        field_comments,
    })
}

fn pick_first_substantive_reply(children: &[ItemNode]) -> Option<RebuttalReply> {
    for child in children {
        let Some(ref author) = child.author else {
            continue;
        };
        let Some(ref raw_text) = child.text else {
            continue;
        };
        let clean = strip_hn_html(raw_text);
        if clean.chars().count() >= 12 {
            return Some(RebuttalReply {
                comment_id: child.id,
                author: author.clone(),
                body: clean,
            });
        }
    }
    None
}

fn fetch_algolia_json<T: for<'de> Deserialize<'de>>(
    agent: &ureq::Agent,
    url: &str,
    user_agent: &str,
) -> Result<T> {
    let resp = agent
        .get(url)
        .set("User-Agent", user_agent)
        .call()
        .map_err(|e| PressrunError::Http(format!("Algolia request failed on {url}: {e}")))?;

    let body = read_bounded_utf8_body(resp.into_reader(), MAX_ALGOLIA_BODY_BYTES, url)?;
    Ok(serde_json::from_str(&body)?)
}

pub fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Finds the earliest ASCII case-insensitive `<a` anchor tag (`<a `, `<A `, `<a\t`, `<a\n`, `<a>`)
/// in `s` without `.or_else` ordering bias.
fn find_earliest_anchor_open(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + 2 <= bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1].eq_ignore_ascii_case(&b'a') && i + 2 < bytes.len() {
            let next = bytes[i + 2];
            if next.is_ascii_whitespace() {
                return Some((i, i + 3));
            }
            if next == b'>' {
                return Some((i, i + 2));
            }
        }
        i += 1;
    }
    None
}

fn find_earliest_anchor_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2].eq_ignore_ascii_case(&b'a')
            && bytes[i + 3] == b'>'
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn expand_anchor_hrefs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some((a_idx, attrs_start)) = find_earliest_anchor_open(rest) {
        out.push_str(&rest[..a_idx]);
        let after_a = &rest[attrs_start..];
        let Some(tag_close) = after_a.find('>') else {
            out.push_str(&rest[a_idx..]);
            return out;
        };
        let attrs = &after_a[..tag_close];
        let after_open_tag = &after_a[tag_close + 1..];

        let Some(close_idx) = find_earliest_anchor_close(after_open_tag) else {
            rest = after_open_tag;
            continue;
        };

        // Keep both the anchor text and the href entity-ENCODED here: decoding `&lt;` / `&gt;` now would
        // re-introduce raw `<` / `>` that the later `strip_raw_tags` pass would treat as a tag opener and
        // swallow the rest of the comment. `strip_hn_html` decodes entities exactly once at the very end.
        let inner_html = &after_open_tag[..close_idx];
        let inner_raw = strip_raw_tags(inner_html);
        let href_opt = extract_href_attr(attrs);

        match href_opt {
            Some(href_raw) if !href_raw.trim().is_empty() => {
                let inner_trimmed = inner_raw.trim();
                let inner_decoded = decode_html_entities(inner_trimmed);
                let href_decoded = decode_html_entities(&href_raw);
                let looks_like_truncated_or_raw_url = inner_decoded.is_empty()
                    || inner_decoded == href_decoded
                    || inner_decoded.contains("...")
                    || inner_decoded.contains('…')
                    || inner_decoded.starts_with("http://")
                    || inner_decoded.starts_with("https://");
                if looks_like_truncated_or_raw_url {
                    out.push_str(&href_raw);
                } else {
                    out.push_str(inner_trimmed);
                    out.push_str(" (");
                    out.push_str(&href_raw);
                    out.push(')');
                }
            }
            _ => out.push_str(inner_raw.trim()),
        }

        rest = &after_open_tag[close_idx + 4..];
    }
    out.push_str(rest);
    out
}

fn extract_href_attr(attrs: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let idx = lower.find("href=")?;
    let after = attrs[idx + 5..].trim_start();
    if let Some(stripped) = after.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        Some(stripped[..end].to_string())
    } else {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        Some(after[..end].to_string())
    }
}

fn strip_raw_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let Some(semi) = after_amp.find(';') else {
            out.push('&');
            rest = after_amp;
            continue;
        };

        if semi > 12 {
            out.push('&');
            rest = after_amp;
            continue;
        }

        let entity = &after_amp[..semi];
        let decoded: Option<char> = if let Some(hex) = entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
        {
            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
        } else if let Some(dec) = entity.strip_prefix('#') {
            dec.parse::<u32>().ok().and_then(char::from_u32)
        } else {
            match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "rsquo" | "lsquo" => Some('\''),
                "rdquo" | "ldquo" => Some('"'),
                _ => None,
            }
        };

        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after_amp[semi + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

/// Converts HN comment HTML into plain text: paragraph/line breaks and code fences first, anchors
/// expanded to `text (href)`, every remaining tag stripped, and HTML entities decoded exactly once last.
pub fn strip_hn_html(raw: &str) -> String {
    let with_breaks = raw
        .replace("<p>", "\n\n")
        .replace("</p>", "")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<pre><code>", "\n```\n")
        .replace("</code></pre>", "\n```\n");

    let expanded = expand_anchor_hrefs(&with_breaks);
    let no_tags = strip_raw_tags(&expanded);
    decode_html_entities(&no_tags).trim().to_string()
}
