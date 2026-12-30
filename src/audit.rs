//! `hn_skeptic_audit`: comment-level evidence that actually names the audited subject.
//!
//! Every audit looks at two sources: comments and story titles in the local archive, and one HN
//! comment full-text search on Algolia (cached for an hour). A comment is only quoted when the
//! quoted passage itself contains the subject's name.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::algolia::{compact_inline_markdown, search_comments, CommentHit};
use crate::briefing::markdown_link_target;
use crate::client::ZeliClient;
use crate::config::{AppConfig, APP_NAME};
use crate::db::{contains_token_bounded, split_search_tokens, SkepticHit, Store, StoryRecord};
use crate::error::Result;
use crate::mcp::{append_related_papers_section, truncate_chars, truncate_markdown_safe};
use crate::parser::{extract_hn_id_from_url, extract_markdown_links, extract_searchable_domain};

const MAX_REPORT_CHARS: usize = 5_800;
const MAX_QUOTES: usize = 6;
const MAX_QUOTES_PER_THREAD: usize = 2;
const MAX_THREADS: usize = 3;
/// Quotes kept per cached Algolia search (wider than a report, narrower than the raw pool).
const CACHED_QUOTES: usize = 12;
/// Below this score a comment only mentions the subject in passing.
const SOLID_SCORE: u32 = 3;
/// Passing mentions shown when nothing solid was found.
const MAX_WEAK_QUOTES: usize = 2;
const MIN_EXACT_QUOTES: usize = 3;
const EXCERPT_CHARS: usize = 420;
const MIN_COMMENT_CHARS: usize = 80;
const MIN_LOCAL_COMMENT_CHARS: usize = 30;
const CACHE_TTL_SECS: i64 = 3_600;

/// English word stems that mark first-hand operational experience (matched at word starts).
const CUE_STEMS: &[&str] = &[
    "migrat",
    "switch",
    "crash",
    "outage",
    "slow",
    "latenc",
    "memory",
    "leak",
    "broke",
    "regress",
    "benchmark",
    "pricing",
    "cost",
    "gotcha",
    "footgun",
    "corrupt",
    "fail",
    "issue",
    "downside",
    "problem",
    "bug",
    "production",
];
/// Phrases, matched anywhere.
const CUE_PHRASES: &[&str] = &[
    "in prod",
    "we use",
    "we run",
    "we ran",
    "we hit",
    "we moved",
    "i use",
    "i've used",
    "i ran",
    "i moved",
    "生产",
    "线上",
    "迁移",
    "切换",
    "崩溃",
    "内存",
    "泄漏",
    "延迟",
    "故障",
    "成本",
    "计费",
    "踩坑",
    "性能",
    "我们用",
    "我用",
];
/// Monthly job threads list technologies without saying anything about them.
const JOB_THREADS: &[&str] = &["who is hiring", "who wants to be hired", "freelancer"];

/// What to look for. The first word is the subject, further words only narrow the search:
/// `uv python`, `neon postgres`. For slugs the last path segment is the name: `rust/tokio`,
/// `github.com/astral-sh/uv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    /// Lower-cased spellings of the name (`cloudflare-workers` also matches `cloudflare workers`).
    pub names: Vec<String>,
    /// Lower-cased words that must appear in the comment or its thread title.
    pub qualifiers: Vec<String>,
    /// Lower-cased slug owner / ecosystem: preferred, never required.
    pub hints: Vec<String>,
    /// The name as typed, if it has a capital: `Linear` is a tool, `linear` is mostly just a word.
    pub cased: Option<String>,
}

impl Subject {
    pub fn parse(normalized: &str) -> Option<Self> {
        let cased = normalized
            .split_whitespace()
            .next()
            .filter(|w| !w.contains('/') && w.chars().any(char::is_uppercase))
            .map(|w| w.replace('"', ""));
        let lower = normalized.to_lowercase().replace('"', " ");
        let mut words = lower.split_whitespace();
        let mut segments = split_search_tokens(words.next()?);
        let name = segments.pop()?;
        let mut names = vec![name.clone()];
        let spaced = name.replace(['-', '_'], " ").trim().to_string();
        if spaced != name && !spaced.is_empty() {
            names.push(spaced);
        }
        segments.retain(|s| !s.contains('.'));
        Some(Self {
            names,
            qualifiers: words.flat_map(split_search_tokens).collect(),
            hints: segments,
            cased,
        })
    }

    fn is_named_in(&self, lower: &str) -> bool {
        self.names.iter().any(|n| contains_token_bounded(lower, n))
    }

    fn is_spelled_in(&self, text: &str) -> bool {
        self.cased
            .as_ref()
            .is_some_and(|c| contains_token_bounded(text, c))
    }

    fn algolia_query(&self) -> String {
        let mut q = format!("\"{}\"", self.names[0]);
        for w in &self.qualifiers {
            q.push(' ');
            q.push_str(w);
        }
        q
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    pub comment_id: i64,
    pub story_id: i64,
    pub story_title: String,
    pub author: String,
    pub date: String,
    pub excerpt: String,
    pub score: u32,
    /// The excerpt spells the name with the capitals the user typed.
    #[serde(default)]
    pub exact: bool,
}

/// Where the HN-wide half of the evidence came from. Always printed, so a zero match caused by a
/// failed search is never mistaken for "nobody discussed this".
enum Coverage {
    Live,
    Cached(i64),
    Unavailable,
    Offline,
    Disabled,
}

impl Coverage {
    fn describe(&self) -> String {
        match self {
            Self::Live => "HN 评论全文（Algolia，实时）".into(),
            Self::Cached(ts) => format!(
                "HN 评论全文（Algolia，本地 SQLite 缓存 {}）",
                DateTime::from_timestamp(*ts, 0)
                    .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                    .unwrap_or_default()
            ),
            Self::Unavailable => "⚠ HN 评论搜索本次不可用，结果不完整".into(),
            Self::Offline => "⚠ 离线模式且无缓存，未检索 HN 评论全文".into(),
            Self::Disabled => "⚠ 配置已关闭 HN 评论检索".into(),
        }
    }
}

pub fn build_skeptic_audit_report(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    subject: &str,
    days: u32,
) -> Result<String> {
    let label = normalize_audit_subject(subject);
    let Some(target) = Subject::parse(&label) else {
        return Ok("参数错误：`subject` 不能为空。".to_string());
    };

    let local = search_local(store, &target, days)?;
    let mut quotes: Vec<Quote> = local
        .iter()
        .flat_map(|h| local_quotes(&target, &h.story))
        .collect();
    let (remote, coverage) = algolia_quotes(store, client, cfg, &target, days);
    quotes.extend(remote);
    let quotes = select_quotes(quotes, MAX_QUOTES);
    let weak = !quotes.is_empty() && quotes.iter().all(|q| q.score < SOLID_SCORE);

    let threads: Vec<&StoryRecord> = local
        .iter()
        .map(|h| &h.story)
        .filter(|s| target.is_named_in(&title_haystack(s)))
        .take(MAX_THREADS)
        .collect();
    let paper_query = std::iter::once(target.names[0].as_str())
        .chain(target.qualifiers.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let papers = store
        .search_related_papers(&paper_query, days, 2)
        .unwrap_or_default();

    let base = cfg.base_url.trim_end_matches('/');
    let mut out = format!(
        "# HN 提及核查：`{label}`（近 {days} 天）\n\n> 检索范围：本地 Zeli 双语归档 · {}\n\n",
        coverage.describe()
    );
    if quotes.is_empty() {
        out.push_str(&format!(
            "没有找到点名 \"{label}\" 的 Hacker News 评论（零匹配，请勿推断或编造社区评价）。\n\n"
        ));
    } else {
        render_quotes(&mut out, &quotes, weak);
    }
    if !threads.is_empty() {
        render_threads(&mut out, &threads, base);
    }
    append_related_papers_section(&mut out, &papers);
    if out.chars().count() > MAX_REPORT_CHARS {
        out = truncate_markdown_safe(&out, MAX_REPORT_CHARS);
    }
    out.push_str(&format!(
        "\n*引文是第三方发言，只作线索，可能含厂商自荐；引用前请打开 HN 原帖核对 · 评论检索 via HN Algolia (https://hn.algolia.com) · 摘要与译文 via Zeli ({base})*"
    ));
    Ok(out)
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

fn search_local(store: &Store, target: &Subject, days: u32) -> Result<Vec<SkepticHit>> {
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for name in &target.names {
        let query = format!("{name} {}", target.qualifiers.join(" "));
        for hit in store.search_skeptic(&query, days, 60)? {
            if seen.insert(hit.story.id) {
                hits.push(hit);
            }
        }
    }
    hits.sort_by(|a, b| b.skeptic_score.total_cmp(&a.skeptic_score));
    Ok(hits)
}

fn title_haystack(s: &StoryRecord) -> String {
    format!(
        "{} {} {}",
        s.title_en.as_deref().unwrap_or(""),
        s.title_zh.as_deref().unwrap_or(""),
        s.orig_domain.as_deref().unwrap_or("")
    )
    .to_lowercase()
}

/// Quotes from the translated comments of stories hydrated through `today.md`
/// (`**[author](url)**` headers followed by `> ` lines).
fn local_quotes(target: &Subject, s: &StoryRecord) -> Vec<Quote> {
    let Some(md) = s.comments_md.as_deref() else {
        return Vec::new();
    };
    let titles = title_haystack(s);
    md.split("\n\n**[")
        .filter_map(|block| {
            let (header, body) = block.split_once('\n')?;
            let header = format!("**[{}", header.trim_start_matches("**["));
            let (author, url) = extract_markdown_links(&header).into_iter().next()?;
            let text = body
                .lines()
                .map(|l| l.strip_prefix('>').unwrap_or(l).trim())
                .collect::<Vec<_>>()
                .join("\n");
            let hit = CommentHit {
                comment_id: extract_hn_id_from_url(&url)?,
                story_id: s.id,
                story_title: s.display_title_zh().to_string(),
                author,
                created_date: s
                    .submitted_date
                    .clone()
                    .unwrap_or_else(|| s.first_seen_date.clone()),
                text,
            };
            quote_from_comment(target, &hit, &titles, MIN_LOCAL_COMMENT_CHARS)
        })
        .collect()
}

fn algolia_quotes(
    store: &Store,
    client: Option<&ZeliClient>,
    cfg: &AppConfig,
    target: &Subject,
    days: u32,
) -> (Vec<Quote>, Coverage) {
    if !cfg.algolia_fallback {
        return (Vec::new(), Coverage::Disabled);
    }
    let now_ts = Utc::now().timestamp();
    let query = target.algolia_query();
    let mut key = format!("quotes-v2::{query}::{}::{days}", target.hints.join(" "));
    if let Some(cased) = &target.cased {
        key.push_str(&format!("::{cased}"));
    }
    // An unreadable cache row is simply a miss.
    let cached = store.load_algolia_cache::<Vec<Quote>>(&key).ok().flatten();
    if let Some((quotes, ts)) = cached
        .as_ref()
        .filter(|(_, ts)| client.is_none() || now_ts - ts <= CACHE_TTL_SECS)
    {
        return (quotes.clone(), Coverage::Cached(*ts));
    }
    let Some(cli) = client else {
        return (Vec::new(), Coverage::Offline);
    };
    match search_comments(
        cli.fast_agent(),
        &cfg.algolia_base_url,
        &cfg.user_agent,
        &query,
        days,
    ) {
        Ok(hits) => {
            let quotes = select_quotes(
                hits.iter()
                    .filter_map(|h| {
                        let title = h.story_title.to_lowercase();
                        quote_from_comment(target, h, &title, MIN_COMMENT_CHARS)
                    })
                    .collect(),
                CACHED_QUOTES,
            );
            let _ = store.save_algolia_cache(&key, &quotes, now_ts);
            (quotes, Coverage::Live)
        }
        Err(e) => {
            eprintln!("[{APP_NAME}] HN comment search warning: {e}");
            match cached {
                Some((quotes, ts)) => (quotes, Coverage::Cached(ts)),
                None => (Vec::new(), Coverage::Unavailable),
            }
        }
    }
}

/// Turns a comment into a scored quote, or `None` when it is too short, comes from a job thread,
/// misses a qualifier, or its excerpt would not name the subject.
fn quote_from_comment(
    target: &Subject,
    hit: &CommentHit,
    thread_haystack: &str,
    min_chars: usize,
) -> Option<Quote> {
    let text = drop_quoted_lines(&hit.text);
    if text.chars().count() < min_chars || JOB_THREADS.iter().any(|t| thread_haystack.contains(t)) {
        return None;
    }
    let lower = text.to_lowercase();
    let appears = |w: &String| {
        contains_token_bounded(&lower, w) || contains_token_bounded(thread_haystack, w)
    };
    if !target.qualifiers.iter().all(appears) {
        return None;
    }

    let sentences = split_sentences(&text);
    let mentions: Vec<usize> = (0..sentences.len())
        .filter(|&i| target.is_named_in(&sentences[i].to_lowercase()))
        .collect();
    let first = *mentions
        .iter()
        .find(|&&i| target.is_spelled_in(&sentences[i]))
        .or(mentions.first())?;
    let excerpt = excerpt_around(target, &sentences, first)?;

    let near: HashSet<usize> = mentions
        .iter()
        .flat_map(|&i| i.saturating_sub(1)..(i + 2).min(sentences.len()))
        .collect();
    let mut near: Vec<usize> = near.into_iter().collect();
    near.sort_unstable();
    let near_text = near
        .iter()
        .map(|&i| sentences[i].to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    // Repeating a name is not evidence: mentions alone never reach `SOLID_SCORE`.
    let mut score = count_cues(&near_text) + mentions.len().min(2) as u32;
    if target.is_named_in(thread_haystack) {
        score += 3;
    }
    if target.hints.iter().any(appears) {
        score += 1;
    }

    Some(Quote {
        comment_id: hit.comment_id,
        story_id: hit.story_id,
        story_title: hit.story_title.clone(),
        author: hit.author.clone(),
        date: hit.created_date.clone(),
        exact: target.is_spelled_in(&excerpt),
        excerpt,
        score,
    })
}

/// Drops lines a commenter quotes from someone else (`> …`): they are not that commenter's words.
/// `>90% of …` is a figure, not a quote.
fn drop_quoted_lines(text: &str) -> String {
    text.lines()
        .filter(|l| {
            let l = l.trim_start();
            !l.strip_prefix("\\>")
                .or_else(|| l.strip_prefix('>'))
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn count_cues(lower: &str) -> u32 {
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let stems = CUE_STEMS
        .iter()
        .filter(|s| words.iter().any(|w| w.starts_with(**s)))
        .count();
    let phrases = CUE_PHRASES
        .iter()
        .filter(|p| contains_token_bounded(lower, p))
        .count();
    (stems + phrases) as u32
}

/// Splits on line breaks, CJK full stops and `.` / `!` / `?` followed by whitespace (so `fly.io`
/// and `v1.2` stay whole).
fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        cur.push(c);
        let ends = match c {
            '\n' | '。' | '！' | '？' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|n| n.is_whitespace()),
            _ => false,
        };
        if ends {
            out.push(std::mem::take(&mut cur));
        }
    }
    out.push(cur);
    out.retain(|s| !s.trim().is_empty());
    out
}

/// Excerpt starting one sentence before the first mention. When long sentences would push the name
/// past the cut, the window slides forward until the excerpt itself names the subject.
fn excerpt_around(target: &Subject, sentences: &[String], first: usize) -> Option<String> {
    let passage = sentences[first.saturating_sub(1)..(first + 3).min(sentences.len())].join(" ");
    let flat = passage.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = flat.chars().collect();
    for start in (0..chars.len()).step_by(60) {
        // Do not start in the middle of a word.
        let aligned = if start == 0 {
            0
        } else {
            let limit = (start + 20).min(chars.len());
            (start..limit)
                .find(|&i| chars[i - 1].is_whitespace())
                .unwrap_or(start)
        };
        let tail: String = chars[aligned..].iter().collect();
        let excerpt = compact_inline_markdown(&tail, EXCERPT_CHARS);
        if target.is_named_in(&excerpt.to_lowercase()) {
            return Some(if aligned > 0 {
                format!("…{excerpt}")
            } else {
                excerpt
            });
        }
    }
    None
}

/// Ranks quotes, drops duplicates and copy-pasted text, caps each thread, and keeps weak passing
/// mentions only when nothing solid exists.
fn select_quotes(mut quotes: Vec<Quote>, limit: usize) -> Vec<Quote> {
    // `render it` does not name Render: other spellings only fill in when the exact one is rare.
    if quotes.iter().filter(|q| q.exact).count() >= MIN_EXACT_QUOTES {
        quotes.retain(|q| q.exact);
    }
    quotes.sort_by(|a, b| {
        (b.exact, b.score)
            .cmp(&(a.exact, a.score))
            .then_with(|| b.date.cmp(&a.date))
    });
    let limit = if quotes.first().is_some_and(|q| q.score >= SOLID_SCORE) {
        quotes.retain(|q| q.score >= SOLID_SCORE);
        limit
    } else {
        MAX_WEAK_QUOTES
    };

    let mut ids = HashSet::new();
    let mut openings = HashSet::new();
    let mut per_thread: HashMap<i64, usize> = HashMap::new();
    let mut out = Vec::new();
    for q in quotes {
        if out.len() == limit {
            break;
        }
        let opening: String = q
            .excerpt
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(60)
            .collect();
        let in_thread = per_thread.entry(q.story_id).or_default();
        if *in_thread >= MAX_QUOTES_PER_THREAD
            || !ids.insert(q.comment_id)
            || !openings.insert(opening)
        {
            continue;
        }
        *in_thread += 1;
        out.push(q);
    }
    out
}

fn escape_link_label(s: &str) -> String {
    s.replace('[', "\\[").replace(']', "\\]")
}

fn render_quotes(out: &mut String, quotes: &[Quote], weak: bool) {
    let threads: HashSet<i64> = quotes.iter().map(|q| q.story_id).collect();
    out.push_str(&format!(
        "## 点名评论（{} 条，来自 {} 个讨论串）\n\n",
        quotes.len(),
        threads.len()
    ));
    if weak {
        out.push_str("> 只找到顺带提及，不足以支持结论。名字有歧义时，请加限定词重查（如 `uv python`、`neon postgres`）。\n\n");
    }
    for q in quotes {
        out.push_str(&format!(
            "- **[{}](https://news.ycombinator.com/item?id={})** 于《[{}](https://news.ycombinator.com/item?id={})》（`{}`）：{}\n",
            escape_link_label(&q.author),
            q.comment_id,
            escape_link_label(&q.story_title),
            q.story_id,
            q.date,
            q.excerpt
        ));
    }
    out.push('\n');
}

fn render_threads(out: &mut String, threads: &[&StoryRecord], base: &str) {
    out.push_str("## 标题或域名点名的帖子（本地归档）\n\n");
    for s in threads {
        out.push_str(&format!("- **{}**", s.display_title_zh()));
        if let (Some(en), Some(zh)) = (&s.title_en, &s.title_zh) {
            if en != zh {
                out.push_str(&format!(" ({en})"));
            }
        }
        out.push_str(&format!(
            "（`{}` · ▲ {} · 💬 {}）— {} ",
            s.first_seen_date,
            s.score,
            s.comments_count,
            truncate_chars(&s.display_summary().replace('\n', " "), 200)
        ));
        if let Some(ref u) = s.orig_url {
            out.push_str(&format!("[原文]({}) · ", markdown_link_target(u)));
        }
        out.push_str(&format!(
            "[HN](https://news.ycombinator.com/item?id={0}) · [Zeli]({base}/zh/story/{0})\n",
            s.id
        ));
    }
    out.push('\n');
}
