//! The file name a lecture gives its source: the worker's `source_file_name` and `_digest_title`,
//! and the title cleaning (`normalize_title`) that comes before them, ported so that Core can say
//! what name the worker will give a source before it asks.
//!
//! Python reads text as Unicode, and these port its rules, not Rust's: what counts as white space
//! (Python's also holds the four separators U+001C to U+001F), what `\d` matches (the decimal
//! digits of Unicode 16.0) and how `pathlib` splits a name into stem and suffix (Python 3.14's,
//! which the worker runs on in the checks here). `tests/lecture_names.rs` compares them with the
//! worker's own for a table of titles.

/// The longest a lecture title may be, in characters, after its white space is collapsed.
pub const TITLE_MAX: usize = 120;

/// A file name is at most this many bytes on the file systems libraries live on.
const NAME_BYTES_MAX: usize = 255;
/// The bytes a name keeps free for the `-2` to `-9999` it counts up through when it is taken.
const NAME_BYTES_SPARE: usize = 8;
/// A name is cut to this many characters.
const NAME_CHARS_MAX: usize = 150;

/// The runs of Unicode decimal digits (category Nd) in Unicode 16.0, as `(first, last)`.
const DECIMAL_DIGITS: [(u32, u32); 71] = [
    (0x30, 0x39),
    (0x660, 0x669),
    (0x6f0, 0x6f9),
    (0x7c0, 0x7c9),
    (0x966, 0x96f),
    (0x9e6, 0x9ef),
    (0xa66, 0xa6f),
    (0xae6, 0xaef),
    (0xb66, 0xb6f),
    (0xbe6, 0xbef),
    (0xc66, 0xc6f),
    (0xce6, 0xcef),
    (0xd66, 0xd6f),
    (0xde6, 0xdef),
    (0xe50, 0xe59),
    (0xed0, 0xed9),
    (0xf20, 0xf29),
    (0x1040, 0x1049),
    (0x1090, 0x1099),
    (0x17e0, 0x17e9),
    (0x1810, 0x1819),
    (0x1946, 0x194f),
    (0x19d0, 0x19d9),
    (0x1a80, 0x1a89),
    (0x1a90, 0x1a99),
    (0x1b50, 0x1b59),
    (0x1bb0, 0x1bb9),
    (0x1c40, 0x1c49),
    (0x1c50, 0x1c59),
    (0xa620, 0xa629),
    (0xa8d0, 0xa8d9),
    (0xa900, 0xa909),
    (0xa9d0, 0xa9d9),
    (0xa9f0, 0xa9f9),
    (0xaa50, 0xaa59),
    (0xabf0, 0xabf9),
    (0xff10, 0xff19),
    (0x104a0, 0x104a9),
    (0x10d30, 0x10d39),
    (0x10d40, 0x10d49),
    (0x11066, 0x1106f),
    (0x110f0, 0x110f9),
    (0x11136, 0x1113f),
    (0x111d0, 0x111d9),
    (0x112f0, 0x112f9),
    (0x11450, 0x11459),
    (0x114d0, 0x114d9),
    (0x11650, 0x11659),
    (0x116c0, 0x116c9),
    (0x116d0, 0x116e3),
    (0x11730, 0x11739),
    (0x118e0, 0x118e9),
    (0x11950, 0x11959),
    (0x11bf0, 0x11bf9),
    (0x11c50, 0x11c59),
    (0x11d50, 0x11d59),
    (0x11da0, 0x11da9),
    (0x11f50, 0x11f59),
    (0x16130, 0x16139),
    (0x16a60, 0x16a69),
    (0x16ac0, 0x16ac9),
    (0x16b50, 0x16b59),
    (0x16d70, 0x16d79),
    (0x1ccf0, 0x1ccf9),
    (0x1d7ce, 0x1d7ff),
    (0x1e140, 0x1e149),
    (0x1e2f0, 0x1e2f9),
    (0x1e4f0, 0x1e4f9),
    (0x1e5f1, 0x1e5fa),
    (0x1e950, 0x1e959),
    (0x1fbf0, 0x1fbf9),
];

/// Python's `str.isdecimal()`, which is what `\d` matches in a text pattern.
pub fn is_decimal_digit(c: char) -> bool {
    let code = c as u32;
    DECIMAL_DIGITS
        .iter()
        .any(|&(first, last)| (first..=last).contains(&code))
}

/// Python's `str.isspace()`: Rust's white space and the separators U+001C to U+001F.
pub fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `" ".join(text.split())`: the words of `text` apart by one space each.
fn collapse_spaces(text: &str) -> String {
    text.split(is_python_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the worker says of a title it keeps no part of.
pub const TITLE_EMPTY: &str = "The title can't be empty.";
pub const TITLE_TOO_LONG: &str = "Keep the title under 120 characters.";
pub const TITLE_INVALID: &str = "Invalid title";

/// The title the worker keeps for a typed one (`normalize_title`): white space collapsed to single
/// spaces and the ends trimmed.
///
/// Errors: what the worker refuses with: [`TITLE_EMPTY`] when nothing is left, [`TITLE_TOO_LONG`]
/// for more than [`TITLE_MAX`] characters, and [`TITLE_INVALID`] for a control character that is
/// not white space.
pub fn normalize_title(title: &str) -> Result<String, &'static str> {
    let cleaned = collapse_spaces(title);
    if cleaned.is_empty() {
        return Err(TITLE_EMPTY);
    }
    if cleaned.chars().count() > TITLE_MAX {
        return Err(TITLE_TOO_LONG);
    }
    if cleaned.chars().any(char::is_control) {
        return Err(TITLE_INVALID);
    }
    Ok(cleaned)
}

/// The characters macOS, Windows or git choke on in a file name, and every control character:
/// `[<>:"/\\|?*\x00-\x1f\x7f]`.
fn is_bad_in_a_file_name(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        || c <= '\u{1f}'
        || c == '\u{7f}'
}

/// A name split as `pathlib` of Python 3.14 splits it, by `os.path.splitext`: the suffix is from
/// the last dot on, unless only dots come before that dot. A name that ends in a dot has `.` for
/// its suffix (Python 3.13 and before gave it none).
fn stem_and_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if name[..dot].chars().any(|c| c != '.') => name.split_at(dot),
        _ => (name, ""),
    }
}

/// The leading number of a stem and what separates it from the rest (`03 `, `03-`, `3_`), by
/// `^(\d+)([\s._-]*)`.
fn leading_number(stem: &str) -> Option<(&str, &str)> {
    let digits = stem.find(|c| !is_decimal_digit(c)).unwrap_or(stem.len());
    if digits == 0 {
        return None;
    }
    let (number, rest) = stem.split_at(digits);
    let separator = rest
        .find(|c: char| !(is_python_space(c) || matches!(c, '.' | '_' | '-')))
        .unwrap_or(rest.len());
    Some((number, &rest[..separator]))
}

/// The longest start of `text` that is at most `bytes` bytes and ends between two characters.
fn cut_to_bytes(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The new file name for a source called `old_name` whose lecture has the title `title`, or `None`
/// when the title makes no usable name.
///
/// It keeps the old extension and a leading number, so lectures stay in the order their files
/// sort in. The name is cut to 150 characters and to what a file system holds in bytes, between
/// two characters; an extension that leaves no room for a name gives none.
pub fn source_file_name(title: &str, old_name: &str) -> Option<String> {
    let (old_stem, suffix) = stem_and_suffix(old_name);
    let replaced: String = title
        .chars()
        .map(|c| if is_bad_in_a_file_name(c) { ' ' } else { c })
        .collect();
    let spaced = collapse_spaces(&replaced);
    let mut stem = spaced.trim_matches([' ', '.']).to_string();
    if stem.is_empty() {
        return None;
    }
    if let Some((number, separator)) = leading_number(old_stem) {
        if !stem.starts_with(is_decimal_digit) {
            let separator = if separator.is_empty() { " " } else { separator };
            stem = format!("{number}{separator}{stem}");
        }
    }
    let room = (NAME_BYTES_MAX - NAME_BYTES_SPARE).saturating_sub(suffix.len());
    let by_characters: String = stem.chars().take(NAME_CHARS_MAX).collect();
    let stem = cut_to_bytes(&by_characters, room).trim_end_matches([' ', '.']);
    (!stem.is_empty()).then(|| format!("{stem}{suffix}"))
}

/// The `# title` of a digest: its first heading, after leading page-marker comments (`_digest_title`).
/// Python reads the file with universal newlines, so a lone `\r` ends a line too: the caller passes
/// the text as it was read.
pub fn digest_title(markdown: &str) -> Option<String> {
    let text = markdown.replace("\r\n", "\n").replace('\r', "\n");
    for line in text.split('\n') {
        let stripped = line.trim_matches(is_python_space);
        if stripped.is_empty() || stripped.starts_with("<!--") {
            continue;
        }
        let rest = stripped.strip_prefix("# ")?;
        let title = rest.trim_matches(is_python_space);
        return (!title.is_empty()).then(|| title.to_string());
    }
    None
}
