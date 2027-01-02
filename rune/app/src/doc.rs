//! Document model for the Read screen (RFC I11, D22, D23, B41–B44, B106).
//!
//! Normalizes raw digest markdown into a single Rune `Markdown` source string with:
//! - UTF-8 BOM stripped and CRLF/CR normalized to LF
//! - Leading H1 extracted as `title` and stripped from the rendered body
//! - Paired `<!-- arbor-pages:S-E --> ... <!-- /arbor-pages:S-E -->` markers converted into
//!   inline sentinel paragraphs `⟦cite:S-E⟧` (pre-existing `⟦cite:` escaped with a ZWSP)
//! - Unpaired, nested, missing-close, or backwards (`S > E`) page markers rendered without
//!   chips and recorded in `marker_warning`
//! - Exact source-byte heading offsets for `Markdown::block_keys` and `slug` matching
//!   Python `chat.py` and `desktop/src/domain/markdown.ts`
//! - Safe link classification (`External`, `Digest`, `Anchor`, `Blocked`), blocked links
//!   rewritten to plain text, and `![alt](url)` rewritten to literal `!` + link (never an image)

use std::collections::HashSet;
use std::path::PathBuf;

pub const SENTINEL_OPEN: &str = "\u{27E6}cite:";
pub const SENTINEL_CLOSE: &str = "\u{27E7}";
const SENTINEL_ESCAPED: &str = "\u{27E6}\u{200B}cite:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub title: Option<String>,
    pub source: String,
    pub segments: Vec<Segment>,
    pub headings: Vec<Heading>,
    pub marker_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub range: String,
    pub label: String,
    pub start_offset: usize,
    pub end_offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    pub slug: String,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    External(String),
    Digest(PathBuf),
    Anchor(String),
    Blocked,
}

impl Document {
    /// Block keys for `rune_kit::Markdown::block_keys`: `(byte_offset, "heading:<slug>")`.
    /// Repeated slugs bind only to the first heading so heading jumps land on the first match.
    /// Headings with an empty slug get no anchor (RFC B106).
    pub fn block_keys(&self) -> Vec<(usize, String)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for h in &self.headings {
            if !h.slug.is_empty() && seen.insert(h.slug.as_str()) {
                out.push((h.offset, heading_block_key(&h.slug)));
            }
        }
        out
    }

    /// Resolves a heading text or slug to its block key, returning the first match.
    pub fn heading_key(&self, target: &str) -> Option<String> {
        let target_slug = slug(target);
        if target_slug.is_empty() {
            return None;
        }
        self.headings
            .iter()
            .find(|h| h.slug == target_slug)
            .map(|h| heading_block_key(&h.slug))
    }

    /// Finds the nearest preceding heading for a selected text snippet.
    pub fn heading_for_text(&self, selected: &str) -> Option<String> {
        let offset = self.find_selection_offset(selected)?;
        self.headings
            .iter()
            .rev()
            .find(|h| h.offset <= offset)
            .map(|h| h.text.clone())
    }

    /// Finds the page range segment containing a selected text snippet.
    pub fn page_for_text(&self, selected: &str) -> Option<String> {
        let offset = self.find_selection_offset(selected)?;
        self.segments
            .iter()
            .find(|s| offset >= s.start_offset && offset <= s.end_offset)
            .map(|s| s.range.clone())
    }

    fn find_selection_offset(&self, selected: &str) -> Option<usize> {
        let trimmed = selected.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(pos) = self.source.find(trimmed) {
            return Some(pos);
        }
        // Fallback: match the first non-empty line or first 40 chars of collapsed words.
        let first_line = trimmed
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(trimmed);
        if let Some(pos) = self.source.find(first_line) {
            return Some(pos);
        }
        let prefix: String = first_line.chars().take(32).collect();
        if prefix.len() >= 4 {
            self.source.find(&prefix)
        } else {
            None
        }
    }
}

pub fn heading_block_key(slug: &str) -> String {
    format!("heading:{slug}")
}

/// Heading slug matching Python `chat.py:159` and `desktop/src/domain/markdown.ts`:
/// lowercase, runs outside `[a-z0-9]` replaced with `-`, trimmed of leading/trailing `-`.
pub fn slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_dash = true;
    for ch in text.chars() {
        for lc in ch.to_lowercase() {
            if lc.is_ascii_lowercase() || lc.is_ascii_digit() {
                out.push(lc);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Format a page/slide citation label matching `desktop/src/components/notes/citation-chips.ts`.
pub fn chip_label(range: &str, source_path: Option<&str>) -> String {
    let slides = is_slide_source(source_path);
    let trimmed = range.trim();
    if let Some((start, end)) = trimmed.split_once('-') {
        let s = start.trim();
        let e = end.trim();
        if !s.is_empty() && !e.is_empty() && s != e {
            return if slides {
                format!("slides {s}\u{2013}{e}")
            } else {
                format!("pages {s}\u{2013}{e}")
            };
        }
        return if slides {
            format!("slide {s}")
        } else {
            format!("page {s}")
        };
    }
    if slides {
        format!("slide {trimmed}")
    } else {
        format!("page {trimmed}")
    }
}

/// Build the digest source summary line (`"lecture-07.pdf · cites 10 pages"`).
pub fn source_summary(source_path: Option<&str>, segments: &[Segment]) -> Option<String> {
    let name = source_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|p| {
            p.rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(p)
        });
    let mut intervals: Vec<(u32, u32)> = segments
        .iter()
        .filter_map(|seg| parse_page_range(&seg.range))
        .collect();
    intervals.sort_unstable();
    let mut count: u64 = 0;
    let mut current: Option<(u32, u32)> = None;
    for (s, e) in intervals {
        match current {
            Some((cs, ce)) if s <= ce.saturating_add(1) => {
                current = Some((cs, ce.max(e)));
            }
            Some((cs, ce)) => {
                count = count.saturating_add(u64::from(ce) - u64::from(cs) + 1);
                current = Some((s, e));
            }
            None => {
                current = Some((s, e));
            }
        }
    }
    if let Some((cs, ce)) = current {
        count = count.saturating_add(u64::from(ce) - u64::from(cs) + 1);
    }
    let slides = is_slide_source(source_path);
    let noun = match (slides, count) {
        (true, 1) => "slide",
        (true, _) => "slides",
        (false, 1) => "page",
        (false, _) => "pages",
    };
    match (name, count) {
        (Some(n), c) if c > 0 => Some(format!("{n} \u{00B7} cites {c} {noun}")),
        (Some(n), _) => Some(n.to_string()),
        (None, c) if c > 0 => Some(format!("cites {c} {noun}")),
        (None, _) => None,
    }
}

pub fn is_slide_source(source_path: Option<&str>) -> bool {
    let Some(path) = source_path else {
        return false;
    };
    let lower = path.trim().to_ascii_lowercase();
    lower.ends_with(".ppt") || lower.ends_with(".pptx")
}

/// Classify a markdown link destination against the Arbor allow-list (RFC I11, B43).
pub fn classify_link(raw: &str) -> LinkTarget {
    let href = raw.trim();
    if href.is_empty() || href.contains("..") {
        return LinkTarget::Blocked;
    }
    let lower = href.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("vbscript:")
    {
        return LinkTarget::Blocked;
    }
    if let Some(digest_path) = match_digest_link(href) {
        return LinkTarget::Digest(PathBuf::from(digest_path));
    }
    if (lower.starts_with("http://") && href.len() > "http://".len())
        || (lower.starts_with("https://") && href.len() > "https://".len())
    {
        return LinkTarget::External(href.to_string());
    }
    if let Some(anchor) = href.strip_prefix('#') {
        if !anchor.is_empty() {
            return LinkTarget::Anchor(anchor.to_string());
        }
    }
    LinkTarget::Blocked
}

/// Matches `(?:\./)?(digests/[^/#\s]+\.md)(?:#.+)?` case-insensitively and drops any `#anchor`.
fn match_digest_link(href: &str) -> Option<&str> {
    let rest = href.strip_prefix("./").unwrap_or(href);
    let path_part = rest.split('#').next().unwrap_or(rest);
    let lower = path_part.to_ascii_lowercase();
    if !lower.starts_with("digests/") || !lower.ends_with(".md") {
        return None;
    }
    let filename = &path_part["digests/".len()..];
    if filename.len() <= ".md".len()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(path_part)
}

/// Collapse whitespace in a user text selection and cap at `max_chars` (matching `desktop`).
pub fn collapse_selection_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut in_space = true;
    let mut count = 0;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space && count < max_chars {
                out.push(' ');
                count += 1;
                in_space = true;
            }
        } else {
            if count >= max_chars {
                break;
            }
            out.push(ch);
            count += 1;
            in_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// The course notes without the title that heads them.
pub fn notes_body(notes: &str) -> &str {
    let body = notes.trim_start();
    if body.starts_with("# ") {
        body.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        body
    }
}

/// The key a citation scrolls to, for each heading of the course notes.
pub fn note_keys(body: &str) -> Vec<(usize, String)> {
    let mut at = 0;
    let mut keys = Vec::new();
    for line in body.split_inclusive('\n') {
        if line.starts_with('#') {
            let heading = line.trim_start_matches('#').trim();
            keys.push((at, heading_block_key(&slug(heading))));
        }
        at += line.len();
    }
    keys
}

/// Parse a digest's markdown into a `Document` ready for Rune `Markdown`.
pub fn parse(markdown: &str, source_path: Option<&str>) -> Document {
    // 1. Strip UTF-8 BOM and normalize CRLF / lone CR to LF (B106).
    let stripped = markdown.strip_prefix('\u{FEFF}').unwrap_or(markdown);
    let normalized = if stripped.contains('\r') {
        stripped.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        stripped.to_string()
    };

    // 2. Escape any pre-existing sentinel prefix in digest text (D22, B43).
    let escaped = normalized.replace(SENTINEL_OPEN, SENTINEL_ESCAPED);

    // 3. Extract and strip leading H1 (skipping blank lines and HTML comments).
    let (title, body) = extract_and_strip_leading_h1(&escaped);

    // 4. Parse page markers: either valid paired segments or stripped with a warning (B44, B106).
    let (with_sentinels, raw_segments, marker_warning) = process_page_markers(&body, source_path);

    // 5. Sanitize markdown images (`![alt](url)` -> `\![alt](url)`) and blocked links
    //    (`[label](bad)` -> `label`), tracking exact byte offsets for segments and headings.
    let (source, segments) = sanitize_markdown_and_map_segments(&with_sentinels, raw_segments);

    // 6. Collect headings with exact byte offsets in `source` (D23).
    let headings = extract_headings(&source);

    Document {
        title,
        source,
        segments,
        headings,
        marker_warning,
    }
}

/// Extract the leading H1 title (skipping leading blank lines and HTML comments) and return
/// the body without that H1 line.
fn extract_and_strip_leading_h1(input: &str) -> (Option<String>, String) {
    let mut offset = 0usize;
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || (trimmed.starts_with("<!--") && trimmed.ends_with("-->")) {
            offset += line.len();
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let title = rest.trim().trim_end_matches('#').trim();
            if !title.is_empty() {
                let mut body = String::with_capacity(input.len());
                body.push_str(&input[..offset]);
                let after = &input[offset + line.len()..];
                body.push_str(after.trim_start_matches('\n'));
                return (Some(title.to_string()), body);
            }
        }
        break;
    }
    (None, input.to_string())
}

#[derive(Clone, Debug)]
struct RawSegment {
    range: String,
    label: String,
    start_offset: usize,
    end_offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MarkerKind {
    Open(String),
    Close(String),
}

fn parse_marker_comment(comment: &str) -> Option<MarkerKind> {
    let inner = comment.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    if let Some(rest) = inner.strip_prefix("arbor-pages:") {
        return Some(MarkerKind::Open(rest.trim().to_string()));
    }
    if let Some(rest) = inner.strip_prefix("/arbor-pages:") {
        return Some(MarkerKind::Close(rest.trim().to_string()));
    }
    None
}

fn parse_page_range(range: &str) -> Option<(u32, u32)> {
    let trimmed = range.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((a, b)) = trimmed.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        let end: u32 = b.trim().parse().ok()?;
        if start == 0 || end < start {
            return None;
        }
        Some((start, end))
    } else {
        let page: u32 = trimmed.parse().ok()?;
        if page == 0 {
            return None;
        }
        Some((page, page))
    }
}

fn canonical_range(range: &str) -> Option<String> {
    let (s, e) = parse_page_range(range)?;
    if s == e {
        Some(s.to_string())
    } else {
        Some(format!("{s}-{e}"))
    }
}

fn process_page_markers(
    input: &str,
    source_path: Option<&str>,
) -> (String, Vec<RawSegment>, Option<String>) {
    // Scan for all `<!-- ... -->` occurrences outside fenced code blocks.
    let mut markers: Vec<(usize, usize, MarkerKind)> = Vec::new();
    let mut in_fence: Option<char> = None;
    let mut line_start = 0usize;
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fc) = in_fence {
            if is_fence_close(trimmed, fc) {
                in_fence = None;
            }
            line_start += line.len();
            continue;
        }
        if let Some(fc) = fence_open_char(trimmed) {
            in_fence = Some(fc);
            line_start += line.len();
            continue;
        }
        let mut cursor = 0usize;
        while let Some(rel_start) = line[cursor..].find("<!--") {
            let abs_start = line_start + cursor + rel_start;
            let search_from = cursor + rel_start + 4;
            if let Some(rel_end) = line[search_from..].find("-->") {
                let abs_end = line_start + search_from + rel_end + 3;
                let comment = &input[abs_start..abs_end];
                if let Some(kind) = parse_marker_comment(comment) {
                    markers.push((abs_start, abs_end, kind));
                }
                cursor = search_from + rel_end + 3;
            } else {
                break;
            }
        }
        line_start += line.len();
    }

    if markers.is_empty() {
        return (input.to_string(), Vec::new(), None);
    }

    // Validate pairing: strict non-nested open/close pairs with valid S <= E ranges.
    let mut open_range: Option<String> = None;
    let mut error: Option<String> = None;
    for (_, _, kind) in &markers {
        match kind {
            MarkerKind::Open(r) => {
                if open_range.is_some() {
                    error = Some(format!("nested arbor-pages marker: {r}"));
                    break;
                }
                if canonical_range(r).is_none() {
                    error = Some(format!("invalid arbor-pages range: {r}"));
                    break;
                }
                open_range = Some(r.clone());
            }
            MarkerKind::Close(r) => match open_range.take() {
                None => {
                    error = Some(format!("unpaired closing arbor-pages marker: {r}"));
                    break;
                }
                Some(opened) => {
                    if canonical_range(&opened) != canonical_range(r) {
                        error = Some(format!(
                            "mismatched arbor-pages markers: opened {opened}, closed {r}"
                        ));
                        break;
                    }
                }
            },
        }
    }
    if error.is_none() {
        if let Some(unclosed) = open_range {
            error = Some(format!("unclosed arbor-pages marker: {unclosed}"));
        }
    }

    if let Some(warning) = error {
        // Strip all marker comments and render without chips (B44).
        let mut stripped = String::with_capacity(input.len());
        let mut last = 0usize;
        for (start, end, _) in &markers {
            stripped.push_str(&input[last..*start]);
            last = *end;
        }
        stripped.push_str(&input[last..]);
        return (stripped, Vec::new(), Some(warning));
    }

    // Valid pairs: strip marker comments and insert sentinel paragraph `⟦cite:RANGE⟧` at each close.
    let mut out = String::with_capacity(input.len() + markers.len() * 20);
    let mut segments = Vec::new();
    let mut last = 0usize;
    let mut current_start = 0usize;
    for (start, end, kind) in &markers {
        out.push_str(&input[last..*start]);
        last = *end;
        match kind {
            MarkerKind::Open(_) => {
                current_start = out.len();
            }
            MarkerKind::Close(r) => {
                let canon = canonical_range(r).unwrap_or_else(|| r.clone());
                let seg_end = out.len();
                let label = chip_label(&canon, source_path);
                if !out.ends_with("\n\n") {
                    if out.ends_with('\n') {
                        out.push('\n');
                    } else {
                        out.push_str("\n\n");
                    }
                }
                out.push_str(SENTINEL_OPEN);
                out.push_str(&canon);
                out.push_str(SENTINEL_CLOSE);
                out.push_str("\n\n");
                segments.push(RawSegment {
                    range: canon,
                    label,
                    start_offset: current_start,
                    end_offset: seg_end,
                });
            }
        }
    }
    out.push_str(&input[last..]);
    (out, segments, None)
}

/// Sanitize `![alt](url)` and blocked `[label](url)` outside code blocks / inline code spans,
/// remapping segment byte offsets to the final `source` string.
fn sanitize_markdown_and_map_segments(
    input: &str,
    raw_segments: Vec<RawSegment>,
) -> (String, Vec<Segment>) {
    let mut out = String::with_capacity(input.len());
    // Track (input_offset, output_offset) deltas for remapping segment bounds.
    let mut offset_map: Vec<(usize, usize)> = vec![(0, 0)];

    let mut in_fence: Option<char> = None;
    let mut line_start = 0usize;

    for line in input.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fc) = in_fence {
            if is_fence_close(trimmed, fc) {
                in_fence = None;
            }
            out.push_str(line);
            line_start += line.len();
            offset_map.push((line_start, out.len()));
            continue;
        }
        if let Some(fc) = fence_open_char(trimmed) {
            in_fence = Some(fc);
            out.push_str(line);
            line_start += line.len();
            offset_map.push((line_start, out.len()));
            continue;
        }

        sanitize_inline_line(line, &mut out);
        line_start += line.len();
        offset_map.push((line_start, out.len()));
    }

    let map_offset = |old: usize| -> usize {
        match offset_map.binary_search_by_key(&old, |&(k, _)| k) {
            Ok(i) => offset_map[i].1,
            Err(i) => {
                if i == 0 {
                    0
                } else {
                    let (old_base, new_base) = offset_map[i - 1];
                    (new_base + (old - old_base)).min(out.len())
                }
            }
        }
    };

    let segments = raw_segments
        .into_iter()
        .map(|s| Segment {
            range: s.range,
            label: s.label,
            start_offset: map_offset(s.start_offset),
            end_offset: map_offset(s.end_offset),
        })
        .collect();

    (out, segments)
}

fn sanitize_inline_line(line: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_code: Option<usize> = None;

    while i < bytes.len() {
        // Inline code spans (backticks).
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let ticks = i - start;
            out.push_str(&line[start..i]);
            match in_code {
                Some(open_ticks) if open_ticks == ticks => in_code = None,
                None => in_code = Some(ticks),
                _ => {}
            }
            continue;
        }

        if in_code.is_some() {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        // Escaped character.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_ch = line[i + 1..].chars().next().unwrap();
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }

        // Image `![alt](url)` or link `[label](url)`.
        let is_image = bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        let is_link = bytes[i] == b'[';
        if is_image || is_link {
            let bracket_start = if is_image { i + 1 } else { i };
            if let Some((label, dest, end_idx)) = parse_inline_link(line, bracket_start) {
                match classify_link(dest) {
                    LinkTarget::Blocked => {
                        if is_image {
                            out.push_str("\\!");
                        }
                        out.push_str(label);
                    }
                    LinkTarget::External(_) | LinkTarget::Digest(_) | LinkTarget::Anchor(_) => {
                        if is_image {
                            // Escape `!` so CommonMark draws literal `!` + clickable link, never an image.
                            out.push_str("\\!");
                        }
                        out.push_str(&line[bracket_start..end_idx]);
                    }
                }
                i = end_idx;
                continue;
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}

/// Parses `[label](dest)` starting at `bracket_start` (pointing at `[`).
/// Returns `(label, dest_url, end_byte_offset_exclusive)`.
fn parse_inline_link(line: &str, bracket_start: usize) -> Option<(&str, &str, usize)> {
    let bytes = line.as_bytes();
    if bytes.get(bracket_start) != Some(&b'[') {
        return None;
    }
    let mut i = bracket_start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'[' {
            depth += 1;
        } else if bytes[i] == b']' {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        i += 1;
    }
    if depth != 0 || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &line[bracket_start + 1..i];
    let mut j = i + 2;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if bytes[j] == b'(' {
            paren_depth += 1;
        } else if bytes[j] == b')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                break;
            }
        }
        j += 1;
    }
    if paren_depth != 0 {
        return None;
    }
    let raw_dest = line[i + 2..j].trim();
    // Strip optional angle brackets `<url>` and optional title `"title"`.
    let dest = if let Some(rest) = raw_dest.strip_prefix('<') {
        rest.split('>').next().unwrap_or(rest)
    } else {
        raw_dest.split_whitespace().next().unwrap_or(raw_dest)
    };
    Some((label, dest, j + 1))
}

/// Extract ATX headings with exact byte offsets in `source` (skipping fenced code blocks).
fn extract_headings(source: &str) -> Vec<Heading> {
    let mut headings = Vec::new();
    let mut in_fence: Option<char> = None;
    let mut offset = 0usize;

    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fc) = in_fence {
            if is_fence_close(trimmed, fc) {
                in_fence = None;
            }
            offset += line.len();
            continue;
        }
        if let Some(fc) = fence_open_char(trimmed) {
            in_fence = Some(fc);
            offset += line.len();
            continue;
        }

        let leading_spaces = line.len() - trimmed.len();
        if leading_spaces <= 3 && trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) {
                let after = &trimmed[hashes..];
                if after.is_empty()
                    || after.starts_with(' ')
                    || after.starts_with('\t')
                    || after.starts_with('\n')
                {
                    let raw_text = after.trim().trim_end_matches('#').trim();
                    if !raw_text.is_empty() {
                        let text = strip_inline_heading_markup(raw_text);
                        let s = slug(&text);
                        headings.push(Heading {
                            level: hashes as u8,
                            text,
                            slug: s,
                            offset,
                        });
                    }
                }
            }
        }
        offset += line.len();
    }
    headings
}

fn strip_inline_heading_markup(raw: &str) -> String {
    raw.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim()
        .to_string()
}

fn fence_open_char(trimmed: &str) -> Option<char> {
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn is_fence_close(trimmed: &str, ch: char) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= 3 && trimmed[count..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_and_crlf_are_normalized() {
        let raw = "\u{FEFF}# Lecture 7\r\n\r\n## Intro\r\nHello world.\r\n";
        let doc = parse(raw, None);
        assert_eq!(doc.title.as_deref(), Some("Lecture 7"));
        assert!(!doc.source.contains('\r'));
        assert!(!doc.source.contains('\u{FEFF}'));
        assert_eq!(doc.headings.len(), 1);
        assert_eq!(doc.headings[0].text, "Intro");
        assert_eq!(doc.headings[0].slug, "intro");
        assert_eq!(&doc.source[doc.headings[0].offset..][..8], "## Intro");
    }

    #[test]
    fn heading_slug_matches_python_and_desktop() {
        assert_eq!(
            slug("ATP & Oxidative Phosphorylation!"),
            "atp-oxidative-phosphorylation"
        );
        assert_eq!(
            slug("  --Section 2.1: Overview--  "),
            "section-2-1-overview"
        );
        assert_eq!(slug("!!!"), "");
    }

    #[test]
    fn repeated_and_empty_slug_headings_follow_b106() {
        let md = "## Summary\nFirst.\n\n## !!!\nSymbols.\n\n## Summary\nSecond.\n";
        let doc = parse(md, None);
        assert_eq!(doc.headings.len(), 3);
        let keys = doc.block_keys();
        // Empty-slug heading gets no anchor; repeated heading keeps first offset.
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].1, "heading:summary");
        assert_eq!(keys[0].0, doc.headings[0].offset);
        assert_eq!(
            doc.heading_key("Summary").as_deref(),
            Some("heading:summary")
        );
        assert_eq!(doc.heading_key("!!!"), None);
    }

    #[test]
    fn paired_page_markers_become_sentinels_and_segments() {
        let md = "# Lec\n\n<!-- arbor-pages:3-5 -->\nBody text.\n<!-- /arbor-pages:3-5 -->\n";
        let doc = parse(md, Some("slides.pptx"));
        assert!(doc.marker_warning.is_none());
        assert_eq!(doc.segments.len(), 1);
        assert_eq!(doc.segments[0].range, "3-5");
        assert_eq!(doc.segments[0].label, "slides 3\u{2013}5");
        assert!(doc.source.contains("\u{27E6}cite:3-5\u{27E7}"));
        assert!(!doc.source.contains("arbor-pages"));
        assert_eq!(
            source_summary(Some("lectures/slides.pptx"), &doc.segments).as_deref(),
            Some("slides.pptx \u{00B7} cites 3 slides")
        );
    }

    #[test]
    fn chip_label_distinguishes_pages_and_slides() {
        assert_eq!(chip_label("4", Some("notes.pdf")), "page 4");
        assert_eq!(chip_label("4-4", Some("notes.pdf")), "page 4");
        assert_eq!(chip_label("4-7", Some("notes.pdf")), "pages 4\u{2013}7");
        assert_eq!(chip_label("2", Some("deck.PPTX")), "slide 2");
        assert_eq!(chip_label("2-6", Some("deck.ppt")), "slides 2\u{2013}6");
        // Wide citation ranges must not expand per-page entries in memory.
        let wide = vec![
            Segment {
                range: "1-1000000000".into(),
                label: "pages 1\u{2013}1000000000".into(),
                start_offset: 0,
                end_offset: 0,
            },
            Segment {
                range: "500-2000000000".into(),
                label: "pages 500\u{2013}2000000000".into(),
                start_offset: 0,
                end_offset: 0,
            },
        ];
        assert_eq!(
            source_summary(Some("book.pdf"), &wide).as_deref(),
            Some("book.pdf \u{00B7} cites 2000000000 pages")
        );
    }

    #[test]
    fn preexisting_sentinel_in_digest_text_is_escaped() {
        let md = "Literal \u{27E6}cite:1-2\u{27E7} in text.\n";
        let doc = parse(md, None);
        assert!(doc.source.contains(SENTINEL_ESCAPED));
        assert!(!doc.source.contains(SENTINEL_OPEN));
    }

    #[test]
    fn invalid_page_markers_render_without_chips_and_warn() {
        let cases = [
            "<!-- arbor-pages:5-2 -->\nBackwards.\n<!-- /arbor-pages:5-2 -->",
            "<!-- arbor-pages:1-2 -->\nUnclosed.",
            "Unopened.\n<!-- /arbor-pages:1-2 -->",
            "<!-- arbor-pages:1-2 -->\n<!-- arbor-pages:3-4 -->\nNested\n<!-- /arbor-pages:3-4 -->\n<!-- /arbor-pages:1-2 -->",
            "<!-- arbor-pages:1-2 -->\nMismatch\n<!-- /arbor-pages:1-3 -->",
        ];
        for md in cases {
            let doc = parse(md, None);
            assert!(doc.marker_warning.is_some(), "expected warning for: {md}");
            assert!(doc.segments.is_empty(), "expected no chips for: {md}");
            assert!(!doc.source.contains("arbor-pages"));
            assert!(!doc.source.contains(SENTINEL_OPEN));
        }
    }

    #[test]
    fn link_allow_list_blocks_unsafe_schemes_and_traversal() {
        assert_eq!(
            classify_link("digests/lec-02.md"),
            LinkTarget::Digest(PathBuf::from("digests/lec-02.md"))
        );
        assert_eq!(
            classify_link("./digests/lec-02.md#intro"),
            LinkTarget::Digest(PathBuf::from("digests/lec-02.md"))
        );
        assert_eq!(
            classify_link("https://example.com/paper"),
            LinkTarget::External("https://example.com/paper".to_string())
        );
        assert_eq!(
            classify_link("http://example.com"),
            LinkTarget::External("http://example.com".to_string())
        );
        assert_eq!(
            classify_link("#mitosis"),
            LinkTarget::Anchor("mitosis".to_string())
        );

        for bad in [
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "data:text/html,<b>hi</b>",
            "vbscript:msgbox(1)",
            "../secret.md",
            "digests/../secret.md",
            "digests/sub/a.md",
            "file:///etc/passwd",
            "",
            "#",
        ] {
            assert_eq!(
                classify_link(bad),
                LinkTarget::Blocked,
                "should block {bad}"
            );
        }
    }

    #[test]
    fn images_become_literal_bang_plus_link_and_blocked_links_become_plain_text() {
        let md = "See ![diagram](https://example.com/d.png) and [bad](javascript:alert(1)) and ![x](data:image/png;base64,abc).";
        let doc = parse(md, None);
        assert!(doc
            .source
            .contains("\\![diagram](https://example.com/d.png)"));
        assert!(!doc.source.contains("javascript:"));
        assert!(doc.source.contains("and bad and"));
        assert!(doc.source.contains("\\!x."));
    }

    #[test]
    fn block_keys_point_to_exact_heading_start_bytes_in_long_document() {
        let mut md = String::from("# Big Lecture\n\n");
        for i in 0..80 {
            md.push_str(&format!(
                "<!-- arbor-pages:{}-{} -->\n## Section {i}\n\nParagraph {i} with [link](digests/other.md) and [bad](javascript:x).\n<!-- /arbor-pages:{}-{} -->\n\n",
                i + 1,
                i + 2,
                i + 1,
                i + 2,
            ));
        }
        let doc = parse(&md, Some("lec.pdf"));
        assert_eq!(doc.headings.len(), 80);
        for h in &doc.headings {
            assert!(
                doc.source[h.offset..].starts_with("## Section "),
                "offset {} did not point at heading: {:?}",
                h.offset,
                &doc.source[h.offset..doc.source.len().min(h.offset + 20)]
            );
        }
    }

    #[test]
    fn selection_metadata_finds_heading_and_page() {
        let md = "# Lec\n\n<!-- arbor-pages:4-6 -->\n## Glycolysis\n\nPyruvate is produced here.\n<!-- /arbor-pages:4-6 -->\n";
        let doc = parse(md, Some("bio.pdf"));
        assert_eq!(
            doc.heading_for_text("Pyruvate is produced").as_deref(),
            Some("Glycolysis")
        );
        assert_eq!(
            doc.page_for_text("Pyruvate is produced").as_deref(),
            Some("4-6")
        );
    }
}
