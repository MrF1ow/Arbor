//! The awkward values a test feeds to what takes text, paths or numbers.
#![allow(dead_code)]

pub const PATHS: [&str; 12] = [
    "",
    " ",
    "a b/c d.txt",
    "./../x",
    "/abs/path",
    "~",
    "x/",
    ".hidden",
    "-rf",
    "a'b\"c",
    "a\nb",
    "名前.txt",
];

/// The 12 above and a very long one.
pub fn paths() -> Vec<String> {
    let mut all: Vec<String> = PATHS.iter().map(|p| p.to_string()).collect();
    all.push("a".repeat(256));
    all
}

pub const NUMBERS: [&str; 13] = [
    "",
    "0",
    "-0",
    "-1",
    "007",
    " 7 ",
    "0.1",
    "1,5",
    "1e9",
    "9007199254740993",
    "NaN",
    "Infinity",
    "٣",
];

pub const TEXTS: [&str; 9] = [
    "",
    " ",
    "a\nb",
    "tab\there",
    "a\u{0}b",
    "👩‍👩‍👧",
    "אבג",
    "<script>",
    "'; --",
];

/// The 9 above and a very long one.
pub fn texts() -> Vec<String> {
    let mut all: Vec<String> = TEXTS.iter().map(|t| t.to_string()).collect();
    all.push("x".repeat(10_000));
    all
}

/// Every awkward value of the three kinds.
pub fn all() -> Vec<String> {
    let mut all = paths();
    all.extend(NUMBERS.iter().map(|n| n.to_string()));
    all.extend(texts());
    all
}

/// Whether no process can be given `value` (it has a NUL byte).
pub fn has_nul(value: &str) -> bool {
    value.contains('\u{0}')
}
