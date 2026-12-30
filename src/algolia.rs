use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::client::read_bounded_utf8_body;
use crate::error::{PressrunError, Result};
use crate::mcp::truncate_markdown_safe;

const MAX_ALGOLIA_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// Comments requested per search. Algolia orders them by its own ranking, so the pool is much wider
/// than a report and `audit` ranks it locally.
const COMMENT_POOL: usize = 200;

/// One HN comment returned by the Algolia comment full-text search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentHit {
    pub comment_id: i64,
    pub story_id: i64,
    pub story_title: String,
    pub author: String,
    pub created_date: String,
    pub text: String,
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
    created_at_i: Option<i64>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    comment_text: Option<String>,
    #[serde(default)]
    story_id: Option<i64>,
    #[serde(default)]
    story_title: Option<String>,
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

/// Splices a 2nd-level reply cached by pressrun < 0.5 directly beneath the first `**[author](url)**` comment block.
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

/// Runs one HN comment full-text search (`tags=comment`, typo tolerance off) over the last `days`.
/// `query` may use Algolia's advanced syntax (`"exact phrase" other words`).
pub fn search_comments(
    agent: &ureq::Agent,
    algolia_base_url: &str,
    user_agent: &str,
    query: &str,
    days: u32,
) -> Result<Vec<CommentHit>> {
    let cutoff_ts = Utc::now().timestamp() - i64::from(days) * 86_400;
    let url = format!(
        "{}/api/v1/search?query={}&tags=comment&advancedSyntax=true&typoTolerance=false\
         &numericFilters=created_at_i%3E{cutoff_ts}&hitsPerPage={COMMENT_POOL}\
         &attributesToHighlight=%5B%5D",
        algolia_base_url.trim_end_matches('/'),
        percent_encode_query(query.trim()),
    );
    let resp: SearchResponse = fetch_algolia_json(agent.get(&url), &url, user_agent)?;

    Ok(resp
        .hits
        .into_iter()
        .filter_map(|hit| {
            let comment_id = hit.object_id.parse::<i64>().ok()?;
            let text = strip_hn_html(hit.comment_text.as_deref()?);
            let story_id = hit.story_id.unwrap_or(comment_id);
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
            Some(CommentHit {
                comment_id,
                story_id,
                story_title: hit
                    .story_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("HN Thread #{story_id}")),
                author: hit.author.unwrap_or_else(|| "hn_user".to_string()),
                created_date,
                text,
            })
        })
        .collect())
}

/// A comment (or the story itself) in the tree Algolia returns for one HN item.
#[derive(Debug, Deserialize)]
struct ItemRaw {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    children: Vec<ItemRaw>,
}

impl ItemRaw {
    fn replies(&self) -> usize {
        self.children.iter().map(|c| 1 + c.replies()).sum()
    }
}

/// Untranslated comments shown while a story has no Zeli translation yet.
const THREAD_COMMENTS: usize = 5;
const THREAD_COMMENT_CHARS: usize = 1_000;
const MIN_THREAD_COMMENT_CHARS: usize = 80;

/// The top-level comments of an HN thread that drew the most replies (Algolia has no comment scores),
/// in the same `**[author](url)**` + blockquote form as Zeli's. Empty when nobody said much yet.
pub fn fetch_thread_comments(
    agent: &ureq::Agent,
    algolia_base_url: &str,
    user_agent: &str,
    story_id: i64,
    timeout: Duration,
) -> Result<String> {
    let url = format!(
        "{}/api/v1/items/{story_id}",
        algolia_base_url.trim_end_matches('/')
    );
    let req = agent.get(&url).timeout(timeout);
    let story: ItemRaw = fetch_algolia_json(req, &url, user_agent)?;
    let mut comments: Vec<(usize, &str, i64, String)> = story
        .children
        .iter()
        .filter_map(|c| {
            let text = strip_hn_html(c.text.as_deref()?);
            (text.chars().count() >= MIN_THREAD_COMMENT_CHARS).then(|| {
                (
                    c.replies(),
                    c.author.as_deref().unwrap_or("hn_user"),
                    c.id,
                    text,
                )
            })
        })
        .collect();
    comments.sort_by_key(|(replies, ..)| std::cmp::Reverse(*replies));
    Ok(comments
        .iter()
        .take(THREAD_COMMENTS)
        .map(|(_, author, id, text)| {
            let body = truncate_markdown_safe(text, THREAD_COMMENT_CHARS)
                .lines()
                .map(|l| format!("> {l}").trim_end().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            format!("**[{author}](https://news.ycombinator.com/item?id={id})**\n{body}")
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn fetch_algolia_json<T: for<'de> Deserialize<'de>>(
    req: ureq::Request,
    url: &str,
    user_agent: &str,
) -> Result<T> {
    let resp = req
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
