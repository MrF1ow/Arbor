//! Full-text search over a library's `search_index` table (written by the Python indexer).

use rusqlite::params;
use std::path::Path;

use crate::db::with_connection;
use crate::error::ApiError;
use crate::log::LogWriter;

#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub struct SearchHit {
    pub course: String,
    pub path: String,
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub page_range: Option<String>,
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
}

/// Study rows are stored as `<course>/study/<file>.json#<id>`; a `#` in a class name
/// must not turn a digest row into an item.
fn item_id_from_path(kind: &str, path: &str) -> Option<String> {
    if !matches!(kind, "card" | "question" | "concept") {
        return None;
    }
    let (head, id) = path.rsplit_once('#')?;
    let (_, file) = head.rsplit_once("/study/")?;
    if !file.ends_with(".json") || id.is_empty() {
        return None;
    }
    Some(id.to_string())
}

/// The best `limit` hits for `query` in the library at `knowledge_root`, on a connection that
/// lasts for this call. The query is searched as one phrase over title and body; an empty one, or
/// one of nothing but spaces and `"`, has no hits and does not open the database.
pub fn search_documents(
    knowledge_root: &Path,
    log: &LogWriter,
    query: &str,
    limit: u32,
) -> Result<Vec<SearchHit>, ApiError> {
    let phrase = query
        .replace('"', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if phrase.is_empty() {
        return Ok(Vec::new());
    }
    // One FTS5 phrase over title and body: the words must be adjacent and in order.
    // `"` is stripped, so nothing typed can end the phrase or add syntax.
    let fts_query = format!("{{title body}} : \"{phrase}\"");
    with_connection(knowledge_root, log, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT course, path, kind, title,
                        snippet(search_index, 4, '', '', '…', 48) AS snippet,
                        page_range, source_path
                 FROM search_index
                 WHERE search_index MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            .map_err(io)?;
        let rows = stmt
            .query_map(params![fts_query, limit], |row| {
                let path: String = row.get(1)?;
                let kind: String = row.get(2)?;
                Ok(SearchHit {
                    course: row.get(0)?,
                    path: path.clone(),
                    item_id: item_id_from_path(&kind, &path),
                    kind,
                    title: row.get(3)?,
                    snippet: plain_snippet(&row.get::<_, String>(4)?),
                    page_range: row.get(5)?,
                    source_path: row.get(6)?,
                })
            })
            .map_err(io)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(io)
    })
}

fn io(error: rusqlite::Error) -> ApiError {
    ApiError::io(error.to_string())
}

/// An FTS snippet of Markdown source as plain text: no heading, list or emphasis
/// markers, no `<!-- … -->` comments (page markers), table borders and separator rows
/// dropped, links and images reduced to their text, whitespace collapsed.
pub fn plain_snippet(snippet: &str) -> String {
    let snippet = strip_comments(snippet);
    let mut out = String::with_capacity(snippet.len());
    for line in snippet.lines() {
        let line = strip_table_syntax(line);
        let line = strip_line_marker(line.trim_start());
        out.push_str(&strip_inline(line));
        out.push(' ');
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drops `<!-- … -->` spans, a cut-off `<!--` tail, and a cut-off `… -->` head (the FTS
/// snippet window can start or end inside a comment).
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("<!--") {
        // A `-->` before the first `<!--` closes a comment the window started inside.
        if let Some(close) = cut_comment_head(&rest[..open]) {
            rest = &rest[close + 3..];
            continue;
        }
        out.push_str(&rest[..open]);
        match rest[open + 4..].find("-->") {
            Some(close) => rest = &rest[open + 4 + close + 3..],
            None => return out,
        }
    }
    match cut_comment_head(rest) {
        Some(close) => out.push_str(&rest[close + 3..]),
        None => out.push_str(rest),
    }
    out
}

/// Where a comment the snippet window started inside ends: a `-->` whose text before it
/// looks like the tail of a marker comment (`…pages:1-6 `), not prose with an arrow in it.
fn cut_comment_head(text: &str) -> Option<usize> {
    let close = text.find("-->")?;
    let head = text[..close].trim_start_matches('…').trim();
    let marker_like = head.len() <= 40
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/:-_".contains(c))
        && (head.contains("pages")
            || head.contains(':')
            || head.chars().all(|c| c.is_ascii_digit() || c == '-'));
    marker_like.then_some(close)
}

/// On a line with `|` cell borders: borders become spaces and `---`/`:---:` separator cells go.
fn strip_table_syntax(line: &str) -> String {
    if !line.contains('|') {
        return line.to_string();
    }
    line.replace('|', " ")
        .split_whitespace()
        .filter(|cell| {
            let dashes = cell.trim_matches(':');
            !(dashes.len() >= 3 && dashes.chars().all(|c| c == '-'))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Removes a leading `#` heading marker (and closing `#`s) or a `- `/`* `/`+ `/`1. ` list marker.
fn strip_line_marker(line: &str) -> &str {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes > 0 && (line.len() == hashes || line[hashes..].starts_with(char::is_whitespace)) {
        let rest = line[hashes..].trim();
        let closed = rest.trim_end_matches('#');
        return if closed.len() != rest.len()
            && (closed.is_empty() || closed.ends_with(char::is_whitespace))
        {
            closed.trim_end()
        } else {
            rest
        };
    }
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return rest;
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        if let Some(rest) = line[digits..].strip_prefix(". ") {
            return rest;
        }
    }
    line
}

/// `![alt](url)` and `[text](url)` become the alt or text; `*` and `` ` `` are dropped, and
/// `_` too when it opens or closes a word (so `snake_case` keeps its underscores).
fn strip_inline(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let before = rest[..open].strip_suffix('!').unwrap_or(&rest[..open]);
        let after = &rest[open + 1..];
        let link = after.find("](").and_then(|close| {
            let label = &after[..close];
            let tail = &after[close + 2..];
            (!label.contains('[')).then_some(())?;
            let end = tail.find(')')?;
            Some((label, &tail[end + 1..]))
        });
        match link {
            Some((label, tail)) => {
                text.push_str(before);
                text.push_str(label);
                rest = tail;
            }
            None => {
                text.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    text.push_str(rest);

    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, c) in chars.iter().enumerate() {
        match c {
            '*' | '`' => {}
            '_' => {
                let word_before = i > 0 && chars[i - 1].is_alphanumeric();
                let word_after = chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
                if word_before && word_after {
                    out.push('_');
                }
            }
            _ => out.push(*c),
        }
    }
    out
}
