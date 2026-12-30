//! Hides what must never reach the log: API keys and the user name and password of a URL.

use std::ops::Range;

pub const MASK: &str = "***";

/// Every form of `secret` that is hidden from a text: what the log and a call to the Python worker
/// both hide, so the two never differ.
///
/// The key is trimmed first: a key saved with a line break or a space at an end is repeated
/// without it by most tools. Then, for the key and for the key with its line breaks written as
/// `\n` and `\r` (as a log line shows it, and as Python quotes a header value), these spellings:
///
/// - the text itself;
/// - the text as a JSON string holds it (`"` as `\"`, `\` as `\\`, a control character escaped);
/// - the text with only its backslashes doubled (as Python's `repr` shows a string with a `\` in
///   it);
/// - the text as Python's `json.dumps` writes it by default, which is the JSON form with every
///   character outside printable ASCII (DEL included) as a lowercase `\uXXXX`, a pair of them
///   above U+FFFF;
/// - the text as Python's `repr` shows its UTF-8 bytes (`b'...'`, as `http.client` prints a
///   header), every byte outside printable ASCII as `\xXX`;
/// - the text as Python's `ascii()` shows it: `\xXX`, `\uXXXX` or `\UXXXXXXXX` for each character
///   outside printable ASCII.
///
/// A key of printable ASCII gets the first three only, as the others spell it the same. Empty for
/// a key that is empty or only whitespace.
pub fn key_forms(secret: &str) -> Vec<String> {
    let secret = secret.trim();
    if secret.is_empty() {
        return Vec::new();
    }
    let escaped = escape_line_breaks(secret);
    let mut forms: Vec<String> = Vec::new();
    for text in [secret, escaped.as_str()] {
        for form in [
            text.to_string(),
            json_escaped(text),
            text.replace('\\', "\\\\"),
            json_ascii(text),
            utf8_bytes_repr(text),
            ascii_repr(text),
        ] {
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
    }
    forms
}

/// `text` with its line breaks written as `\n` and `\r`, as the log writes a line.
pub fn escape_line_breaks(text: &str) -> String {
    text.replace('\n', "\\n").replace('\r', "\\r")
}

/// What `text` is inside a JSON string: without the quotes around it.
fn json_escaped(text: &str) -> String {
    let quoted = serde_json::to_string(text).unwrap_or_default();
    quoted
        .strip_prefix('"')
        .and_then(|q| q.strip_suffix('"'))
        .unwrap_or_default()
        .to_string()
}

/// What Python's `json.dumps` writes for `text` with its default (`ensure_ascii=True`), without the
/// quotes around it.
fn json_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out
}

/// What Python's `repr` shows for the UTF-8 bytes of `text`, without the `b'` and `'` around it.
fn utf8_bytes_repr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b' '..=b'~' => out.push(char::from(byte)),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out
}

/// What Python's `ascii()` shows for `text`, without the quotes around it.
fn ascii_repr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' '..='~' => out.push(c),
            _ => match u32::from(c) {
                code @ 0..=0xff => out.push_str(&format!("\\x{code:02x}")),
                code @ 0x100..=0xffff => out.push_str(&format!("\\u{code:04x}")),
                code => out.push_str(&format!("\\U{code:08x}")),
            },
        }
    }
    out
}

/// `text` with every occurrence of a key, and the user information (`user:password@`) of every
/// `scheme://` URL, replaced by [`MASK`].
///
/// All matches are found first and merged where they overlap, so two keys that overlap
/// (`abcd` and `cdef` in `abcdef`) leave nothing of either behind. A key that is empty or only
/// whitespace never matches, or every gap in the text would turn into a mask.
pub fn redact(text: &str, keys: &[String]) -> String {
    mask(text, keys, true)
}

/// `text` with every occurrence of a key replaced by [`MASK`], and nothing else changed: a line a
/// worker printed keeps its URLs as they are.
pub fn redact_keys(text: &str, keys: &[String]) -> String {
    mask(text, keys, false)
}

fn mask(text: &str, keys: &[String], urls: bool) -> String {
    let mut spans: Vec<Range<usize>> = Vec::new();
    for key in keys.iter().filter(|k| !k.trim().is_empty()) {
        key_spans(text, key, &mut spans);
    }
    if urls {
        url_user_info_spans(text, &mut spans);
    }
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort_by_key(|s| (s.start, s.end));
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < spans.len() {
        let start = spans[i].start;
        let mut end = spans[i].end;
        i += 1;
        while i < spans.len() && spans[i].start <= end {
            end = end.max(spans[i].end);
            i += 1;
        }
        out.push_str(&text[copied..start]);
        out.push_str(MASK);
        copied = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Every place `key` occurs, overlapping ones included.
fn key_spans(text: &str, key: &str, spans: &mut Vec<Range<usize>>) {
    let mut from = 0;
    while let Some(found) = text[from..].find(key) {
        let start = from + found;
        spans.push(start..start + key.len());
        let first = text[start..].chars().next().map_or(1, char::len_utf8);
        from = start + first;
    }
}

/// The user information of each URL. The authority is what follows `://` up to whitespace, a
/// control character, `"`, `<`, `>`, a backtick, `/`, `?` or `#`; quotes and brackets of other
/// kinds don't end it.
///
/// 1. If a `:` in it could start a password, everything up to the last `@` before the end of the
///    line is hidden, whatever is in between, because a password can hold any of the characters
///    above (`https://bob:p/w@host`, `https://me@school.edu:p@s/w@host`). Only a `:` between the
///    host and a port (digits and nothing else) can't start one.
/// 2. The same if a `:` after the authority has an `@` after it with no whitespace in between:
///    the user name can hold those characters too (`https://team/bob:pw@host`).
/// 3. Otherwise, if the authority holds an `@`, everything before the last one is hidden.
/// 4. Otherwise nothing is: `http://localhost:8080/a@b` has its `@` in the path.
///
/// Hiding too much is accepted, leaking isn't. These can't be told from plain text or an address
/// and are left as they are:
///
/// - a password with only digits before the first character that ends the authority
///   (`https://bob:12/3@host`), and a user name and password that read as an IPv6 address;
/// - a user name with a space in it (`https://my name:pw@host`);
/// - a user name with a character that ends the authority, when the password has a space before
///   any `@` (`https://team/bob:p w@host`).
///
/// `user@host:path` has no `://`, so it is left alone.
fn url_user_info_spans(text: &str, spans: &mut Vec<Range<usize>>) {
    let mut line = LastAt::default();
    let mut word = LastAt::default();
    for (found, _) in text.match_indices("://") {
        let start = found + 3;
        let rest = &text[start..];
        let end = start + rest.find(ends_authority).unwrap_or(rest.len());
        let authority = &text[start..end];
        let own_at = authority.rfind('@');
        let password = match own_at {
            Some(at) => authority[..at].contains(':') || has_password_colon(&authority[at + 1..]),
            None => has_password_colon(authority),
        } || word
            .before(text, end, char::is_whitespace)
            .is_some_and(|at| text[end..at].contains(':'));
        let last_at = if password {
            line.before(text, start, |c| c == '\n' || c == '\r')
        } else {
            own_at.map(|at| start + at)
        };
        if let Some(last_at) = last_at.filter(|at| *at > start) {
            spans.push(start..last_at);
        }
    }
}

/// The last `@` of a stretch of text. The stretch last searched is kept, so a long one with many
/// URLs in it is searched once, not once for each of them.
#[derive(Default)]
struct LastAt {
    searched: Option<(usize, Option<usize>)>,
}

impl LastAt {
    /// Where the last `@` from `start` up to the first character that `ends` the stretch is.
    /// `start` never goes back between calls.
    fn before(&mut self, text: &str, start: usize, ends: fn(char) -> bool) -> Option<usize> {
        let (_, at) = match self.searched {
            Some(known) if start <= known.0 => known,
            _ => {
                let end = text[start..].find(ends).map_or(text.len(), |n| start + n);
                let at = text[start..end].rfind('@').map(|n| start + n);
                *self.searched.insert((end, at))
            }
        };
        at.filter(|at| *at >= start)
    }
}

/// Whether `host` holds a `:` that starts a password: any but the one before a port and those
/// of an IPv6 address in brackets.
fn has_password_colon(host: &str) -> bool {
    let after_address = host
        .strip_prefix('[')
        .and_then(|h| h.split_once(']'))
        .filter(|(address, _)| address.contains(':') && address.chars().all(is_of_ipv6))
        .map_or(host, |(_, after)| after);
    after_address
        .split_once(':')
        .is_some_and(|(_, after)| !is_port(after))
}

fn is_of_ipv6(c: char) -> bool {
    c.is_ascii_hexdigit() || c == ':' || c == '.'
}

/// The characters that end a URL's authority.
fn ends_authority(c: char) -> bool {
    c.is_whitespace() || c.is_control() || "\"<>`/?#".contains(c)
}

/// At least one digit and nothing else. No digit is no port (`https://bob:/secret@host`), nor
/// are digits with the closing mark of the text around the URL (`https://bob:12)/secret@host`).
fn is_port(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}
