use serde::{Deserialize, Serialize};

use crate::error::{PressrunError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestEntry {
    pub id: i64,
    pub rank: u32,
    pub title: String,
    pub score: i64,
    pub comments_count: i64,
    pub orig_url: Option<String>,
    pub orig_domain: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDigest {
    pub date: Option<String>,
    pub language: Option<String>,
    pub entries: Vec<DigestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentHighlight {
    pub author: String,
    pub comment_url: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStoryDetail {
    pub id: i64,
    pub title: String,
    pub original_title: Option<String>,
    pub language: Option<String>,
    pub submitted_date: Option<String>,
    pub author: Option<String>,
    pub score: i64,
    pub comments_count: i64,
    pub orig_url: Option<String>,
    pub orig_domain: Option<String>,
    pub summary: String,
    pub key_quote: Option<String>,
    pub comments: Vec<CommentHighlight>,
    pub comments_md: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HnContentItem {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub score: i64,
    #[serde(default)]
    pub descendants: i64,
    #[serde(rename = "type", default)]
    pub story_type: Option<String>,
    #[serde(rename = "abstract", default)]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub quote: Option<String>,
    #[serde(default)]
    pub story_text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaperMeta {
    pub id: String,
    #[serde(default)]
    pub upvotes: i64,
    #[serde(rename = "githubRepo", default)]
    pub github_repo: Option<String>,
    #[serde(rename = "projectPage", default)]
    pub project_page: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaperOrg {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fullname: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DailyPaperItem {
    pub paper: PaperMeta,
    pub title: String,
    #[serde(rename = "translatedTitle", default)]
    pub translated_title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(rename = "translatedSummary", default)]
    pub translated_summary: Option<String>,
    #[serde(default)]
    pub quote: Option<String>,
    #[serde(rename = "publishedAt", default)]
    pub published_at: Option<String>,
    #[serde(rename = "numComments", default)]
    pub num_comments: i64,
    #[serde(rename = "isAuthorParticipating", default)]
    pub is_author_participating: bool,
    #[serde(default)]
    pub organization: Option<PaperOrg>,
}

/// Parses a Zeli daily or rolling digest Markdown document (`digest/latest.md` or `digest/YYYY-MM-DD.md`).
pub fn parse_digest_md(raw: &str) -> Result<ParsedDigest> {
    let mut date = None;
    let mut language = None;
    let mut entries = Vec::new();

    let mut current_rank: u32 = 0;
    let mut current_title: Option<String> = None;
    let mut current_meta_line: Option<String> = None;
    let mut summary_lines: Vec<String> = Vec::new();
    let mut numbered_headings = 0usize;

    let flush_entry = |rank: u32,
                       title_opt: &mut Option<String>,
                       meta_opt: &mut Option<String>,
                       sum_lines: &mut Vec<String>,
                       out: &mut Vec<DigestEntry>| {
        if let (Some(title), Some(meta)) = (title_opt.take(), meta_opt.take()) {
            if let Some((id, score, comments_count, orig_url)) = parse_digest_meta_line(&meta) {
                let summary = sum_lines.join("\n").trim().to_string();
                let orig_domain = orig_url.as_deref().and_then(extract_searchable_domain);
                out.push(DigestEntry {
                    id,
                    rank,
                    title,
                    score,
                    comments_count,
                    orig_url,
                    orig_domain,
                    summary,
                });
            }
        }
        sum_lines.clear();
    };

    for raw_line in raw.lines() {
        let line = raw_line.trim_end();
        if let Some(rest) = line.strip_prefix("# Hacker News Daily Digest") {
            if let Some((_, d)) = rest.split_once('·') {
                let d_trim = d.trim();
                if !d_trim.is_empty() {
                    date = Some(d_trim.to_string());
                }
            }
            continue;
        }
        // The rolling `latest.md` ("Hacker News · Past 24 Hours") has no date in its H1, only
        // `> Refreshed: YYYY-MM-DD HH:MM UTC`.
        if current_title.is_none() && date.is_none() {
            if let Some(rest) = line.strip_prefix("> Refreshed: ") {
                date = rest
                    .get(0..10)
                    .filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
                    .map(ToString::to_string);
                continue;
            }
        }
        if current_title.is_none() && line.starts_with('>') && line.contains("language:") {
            if let Some((_, lang_part)) = line.split_once("language:") {
                let code = lang_part
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('·')
                    .trim();
                if !code.is_empty() {
                    language = Some(code.to_string());
                }
            }
            continue;
        }
        if let Some(h2) = line.strip_prefix("## ") {
            flush_entry(
                current_rank,
                &mut current_title,
                &mut current_meta_line,
                &mut summary_lines,
                &mut entries,
            );
            if h2
                .split_once(". ")
                .is_some_and(|(n, _)| n.trim().parse::<u32>().is_ok())
            {
                numbered_headings += 1;
            }
            let (rank, title) = parse_numbered_heading(h2, (entries.len() as u32) + 1);
            current_rank = rank;
            current_title = Some(title);
            continue;
        }
        if current_title.is_some() && current_meta_line.is_none() {
            if line.trim().is_empty() {
                continue;
            }
            if line.contains('▲') && line.contains('[') {
                current_meta_line = Some(line.trim().to_string());
                continue;
            }
        }
        if current_title.is_some() && current_meta_line.is_some() {
            summary_lines.push(line.to_string());
        }
    }

    flush_entry(
        current_rank,
        &mut current_title,
        &mut current_meta_line,
        &mut summary_lines,
        &mut entries,
    );

    // Upstream format drift (renamed `HN` link label, changed `▲` meta line, ...) must surface as an
    // error, never as an "empty" digest that gets marked synced or pins an ETag with zero stories.
    if numbered_headings > 0 && entries.is_empty() {
        return Err(PressrunError::Parse(format!(
            "digest format drift: {numbered_headings} numbered story headings but no parsable \
             `▲ … [HN](…)` meta line"
        )));
    }

    Ok(ParsedDigest {
        date,
        language,
        entries,
    })
}

fn is_footer_thematic_break(lines: &[&str], idx: usize) -> bool {
    if lines[idx] != "---" {
        return false;
    }
    match lines[idx + 1..].iter().find(|l| !l.trim().is_empty()) {
        None => true,
        Some(next_non_empty) => {
            next_non_empty.starts_with("## Cite")
                || next_non_empty.starts_with("## Other languages")
        }
    }
}

/// Parses a Zeli individual story Markdown mirror (`story/{id}.md` or `{lang}/story/{id}.md`).
pub fn parse_story_md(raw: &str) -> Result<ParsedStoryDetail> {
    #[derive(PartialEq, Eq)]
    enum Section {
        Header,
        Summary,
        KeyQuote,
        Discussion,
        Footer,
    }

    let mut title: Option<String> = None;
    let mut original_title: Option<String> = None;
    let mut id: Option<i64> = None;
    let mut language: Option<String> = None;
    let mut submitted_date: Option<String> = None;
    let mut author: Option<String> = None;
    let mut score: i64 = 0;
    let mut comments_count: i64 = 0;
    let mut orig_url: Option<String> = None;

    let mut summary_lines: Vec<String> = Vec::new();
    let mut quote_lines: Vec<String> = Vec::new();
    let mut comments: Vec<CommentHighlight> = Vec::new();
    let mut active_comment_author: Option<(String, String)> = None;
    let mut active_comment_lines: Vec<String> = Vec::new();

    let flush_comment = |active: &mut Option<(String, String)>,
                         lines: &mut Vec<String>,
                         out: &mut Vec<CommentHighlight>| {
        if let Some((c_author, c_url)) = active.take() {
            let cleaned = strip_blockquote_markers(lines);
            if !cleaned.is_empty() {
                out.push(CommentHighlight {
                    author: c_author,
                    comment_url: c_url,
                    body: cleaned,
                });
            }
        }
        lines.clear();
    };

    let all_lines: Vec<&str> = raw.lines().map(str::trim_end).collect();
    let mut section = Section::Header;

    for (idx, &line) in all_lines.iter().enumerate() {
        if line.starts_with("## Cite")
            || line.starts_with("## Other languages")
            || is_footer_thematic_break(&all_lines, idx)
        {
            flush_comment(
                &mut active_comment_author,
                &mut active_comment_lines,
                &mut comments,
            );
            section = Section::Footer;
            continue;
        }

        if line == "## Summary" {
            section = Section::Summary;
            continue;
        }
        if line == "## Key quote" {
            section = Section::KeyQuote;
            continue;
        }
        if line.starts_with("## HN discussion") {
            section = Section::Discussion;
            continue;
        }

        match section {
            Section::Header => {
                if title.is_none() {
                    if let Some(h1) = line.strip_prefix("# ") {
                        title = Some(unescape_markdown_brackets(h1.trim()));
                        continue;
                    }
                }
                if let Some(orig) = line.strip_prefix("Original title:") {
                    original_title = Some(unescape_markdown_brackets(orig.trim()));
                    continue;
                }
                if line.starts_with("> Hacker News story ") {
                    parse_story_header_blockquote(
                        line,
                        &mut id,
                        &mut language,
                        &mut submitted_date,
                    );
                    continue;
                }
                if line.starts_with('▲') {
                    parse_story_stats_line(line, &mut score, &mut author, &mut comments_count);
                    continue;
                }
                if line.contains('[') && line.contains("news.ycombinator.com/item?id=") {
                    for (label, url) in extract_markdown_links(line) {
                        if label == "original" {
                            orig_url = normalize_orig_url(&url, id);
                        } else if id.is_none() && url.contains("item?id=") {
                            id = extract_hn_id_from_url(&url);
                        }
                    }
                }
            }
            Section::Summary => {
                summary_lines.push(line.to_string());
            }
            Section::KeyQuote => {
                quote_lines.push(line.to_string());
            }
            Section::Discussion => {
                if let Some(h3) = line.strip_prefix("### ") {
                    flush_comment(
                        &mut active_comment_author,
                        &mut active_comment_lines,
                        &mut comments,
                    );
                    let links = extract_markdown_links(h3);
                    if let Some((c_author, c_url)) = links.into_iter().next() {
                        active_comment_author = Some((c_author, c_url));
                    }
                } else if active_comment_author.is_some() {
                    active_comment_lines.push(line.to_string());
                }
            }
            Section::Footer => {
                if id.is_none() && line.contains("news.ycombinator.com/item?id=") {
                    id = extract_hn_id_from_url(line);
                }
            }
        }
    }

    flush_comment(
        &mut active_comment_author,
        &mut active_comment_lines,
        &mut comments,
    );

    let story_id =
        id.ok_or_else(|| PressrunError::Parse("Missing HN story id in story Markdown".into()))?;
    let story_title =
        title.ok_or_else(|| PressrunError::Parse("Missing H1 title in story Markdown".into()))?;
    let summary = summary_lines.join("\n").trim().to_string();
    let quote_clean = strip_blockquote_markers(&quote_lines);
    let key_quote = if quote_clean.is_empty() {
        None
    } else {
        Some(quote_clean)
    };

    let orig_url = orig_url.and_then(|u| normalize_orig_url(&u, Some(story_id)));
    let orig_domain = orig_url.as_deref().and_then(extract_searchable_domain);

    let comments_md = if comments.is_empty() {
        None
    } else {
        let mut rendered = Vec::with_capacity(comments.len());
        for c in &comments {
            let quoted = c
                .body
                .lines()
                .map(|l| {
                    if l.is_empty() {
                        ">".to_string()
                    } else {
                        format!("> {l}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            rendered.push(format!("**[{}]({})**\n{}", c.author, c.comment_url, quoted));
        }
        Some(rendered.join("\n\n"))
    };

    Ok(ParsedStoryDetail {
        id: story_id,
        title: story_title,
        original_title,
        language,
        submitted_date,
        author,
        score,
        comments_count,
        orig_url,
        orig_domain,
        summary,
        key_quote,
        comments,
        comments_md,
    })
}

pub fn parse_daily_papers_json(raw: &str) -> Result<Vec<DailyPaperItem>> {
    Ok(serde_json::from_str(raw)?)
}

pub fn parse_hn_content_json(raw: &str) -> Result<Vec<HnContentItem>> {
    Ok(serde_json::from_str(raw)?)
}

/// Normalizes an `http(s)://` URL into a searchable key: `github.com/owner/repo` (also GitLab /
/// Codeberg, with any trailing `.git` stripped) or the bare lower-cased host without `www.`.
pub fn extract_searchable_domain(url: &str) -> Option<String> {
    let trimmed = strip_angle_brackets(url.trim());
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let without_www = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);
    let path_clean = without_www
        .split(['?', '#'])
        .next()
        .unwrap_or(without_www)
        .trim_end_matches('/');

    let mut segs = path_clean.split('/');
    let host = segs.next()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    if host == "github.com" || host == "gitlab.com" || host == "codeberg.org" {
        if let (Some(owner), Some(repo_raw)) = (segs.next(), segs.next()) {
            let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
            if !owner.is_empty() && !repo.is_empty() {
                return Some(format!("{host}/{owner}/{repo}").to_ascii_lowercase());
            }
        }
    }
    Some(host)
}

pub fn strip_angle_brackets(s: &str) -> &str {
    let t = s.trim();
    if t.starts_with('<') && t.ends_with('>') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn unescape_markdown_brackets(s: &str) -> String {
    s.replace("\\[", "[").replace("\\]", "]")
}

fn strip_blockquote_markers(lines: &[String]) -> String {
    let mut out = Vec::with_capacity(lines.len());
    for l in lines {
        let t = l.trim_end();
        if let Some(rest) = t.strip_prefix("> ") {
            out.push(rest.to_string());
        } else if t == ">" {
            out.push(String::new());
        } else {
            out.push(t.to_string());
        }
    }
    out.join("\n").trim().to_string()
}

fn parse_numbered_heading(h2: &str, fallback_rank: u32) -> (u32, String) {
    if let Some((num_part, rest)) = h2.split_once(". ") {
        if let Ok(n) = num_part.trim().parse::<u32>() {
            return (n, unescape_markdown_brackets(rest.trim()));
        }
    }
    (fallback_rank, unescape_markdown_brackets(h2.trim()))
}

fn parse_digest_meta_line(line: &str) -> Option<(i64, i64, i64, Option<String>)> {
    let mut score: i64 = 0;
    let mut comments: i64 = 0;
    for part in line.split('·') {
        let p = part.trim();
        if let Some(s) = p.strip_prefix('▲') {
            score = parse_first_int(s).unwrap_or(0);
        } else if let Some(c) = p.strip_prefix('💬') {
            comments = parse_first_int(c).unwrap_or(0);
        }
    }

    let links = extract_markdown_links(line);
    let mut hn_id: Option<i64> = None;
    let mut raw_orig: Option<String> = None;

    for (label, url) in links {
        if label == "HN" {
            hn_id = extract_hn_id_from_url(&url);
        } else if label == "summary" && hn_id.is_none() {
            hn_id = url
                .rsplit('/')
                .next()
                .and_then(|seg| seg.trim_end_matches(".md").parse::<i64>().ok());
        } else if label == "original" {
            raw_orig = Some(url);
        }
    }

    let id = hn_id?;
    let orig_url = raw_orig.and_then(|u| normalize_orig_url(&u, Some(id)));
    Some((id, score, comments, orig_url))
}

fn normalize_orig_url(url: &str, story_id: Option<i64>) -> Option<String> {
    let clean = strip_angle_brackets(url).trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(sid) = story_id {
        if clean.contains(&format!("news.ycombinator.com/item?id={sid}")) {
            return None;
        }
    }
    Some(clean.to_string())
}

fn parse_story_header_blockquote(
    line: &str,
    id: &mut Option<i64>,
    language: &mut Option<String>,
    submitted_date: &mut Option<String>,
) {
    let body = line.trim_start_matches('>').trim();
    for part in body.split('·') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("Hacker News story ") {
            *id = parse_first_int(rest);
        } else if let Some(rest) = p.strip_prefix("language:") {
            let code = rest.trim();
            if !code.is_empty() {
                *language = Some(code.to_string());
            }
        } else if let Some(rest) = p.strip_prefix("submitted ") {
            let d = rest.trim();
            if !d.is_empty() {
                *submitted_date = Some(d.to_string());
            }
        }
    }
}

fn parse_story_stats_line(
    line: &str,
    score: &mut i64,
    author: &mut Option<String>,
    comments_count: &mut i64,
) {
    for part in line.split('·') {
        let p = part.trim();
        if let Some(s) = p.strip_prefix('▲') {
            *score = parse_first_int(s).unwrap_or(0);
        } else if let Some(b) = p.strip_prefix("by ") {
            let links = extract_markdown_links(b);
            if let Some((name, _)) = links.into_iter().next() {
                *author = Some(name);
            } else if !b.trim().is_empty() {
                *author = Some(b.trim().to_string());
            }
        } else if let Some(c) = p.strip_prefix('💬') {
            *comments_count = parse_first_int(c).unwrap_or(0);
        }
    }
}

fn parse_first_int(s: &str) -> Option<i64> {
    let digits: String = s
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<i64>().ok()
}

pub fn extract_hn_id_from_url(s: &str) -> Option<i64> {
    let (_, after) = s.split_once("item?id=")?;
    parse_first_int(after)
}

fn find_balanced_link_close(url_start: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (idx, ch) in url_start.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            c if c.is_whitespace() => break,
            _ => {}
        }
    }
    None
}

/// Trims any preceding unlinked `[tag]` bracket groups inside `raw_label` (e.g. when a line reads
/// `[Ask HN] details at [original](https://...)` so the extracted label is `"original"`, not `"Ask HN] details at [original"`).
fn trim_preceding_unlinked_brackets(raw_label: &str) -> &str {
    let mut last_unescaped_open = None;
    let mut escaped = false;
    for (idx, ch) in raw_label.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '[' => last_unescaped_open = Some(idx),
            _ => {}
        }
    }
    match last_unescaped_open {
        Some(pos) => &raw_label[pos + 1..],
        None => raw_label,
    }
}

pub fn extract_markdown_links(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open_bracket) = rest.find('[') {
        let after_open = &rest[open_bracket + 1..];
        let Some(close_rel) = after_open.find("](") else {
            break;
        };
        let label = trim_preceding_unlinked_brackets(&after_open[..close_rel]);
        let url_start = &after_open[close_rel + 2..];
        if let Some(stripped_angle) = url_start.strip_prefix('<') {
            if let Some(end_angle) = stripped_angle.find(">)") {
                let url = &stripped_angle[..end_angle];
                out.push((label.to_string(), url.trim().to_string()));
                rest = &stripped_angle[end_angle + 2..];
                continue;
            }
        }
        if let Some(close_paren) = find_balanced_link_close(url_start) {
            let url = strip_angle_brackets(&url_start[..close_paren]);
            out.push((label.to_string(), url.trim().to_string()));
            rest = &url_start[close_paren + 1..];
        } else {
            break;
        }
    }
    out
}
