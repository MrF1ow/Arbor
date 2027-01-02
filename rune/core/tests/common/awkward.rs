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

/// Class names a lecture command refuses: empty, a folder up or here, a path, a reserved or
/// internal name, a hidden one, a NUL.
pub const LECTURE_CLASSES: [&str; 13] = [
    "", "..", ".", "a/b", "/Bio", "Bio/", "..\\Bio", "digests", "study", "Local", "Chat", ".hid",
    "Bio\0",
];

/// Digest names `Bio` refuses for a Replace, the last of them a folder `outside` the library.
pub fn lecture_digests(outside: &str) -> Vec<String> {
    let mut all: Vec<String> = [
        "",
        "digests",
        "digests/",
        "digests/a.txt",
        "digests/a/b.md",
        "digests/../a.md",
        "../digests/a.md",
        "Bio/../digests/a.md",
        "/digests/a.md",
        "Chem/digests/a.md",
        "Bio/Bio/digests/a.md",
        "digests\\a.md",
        "digests/a.md\0",
        "Bio/digests/..md",
        "Bio/digests/",
    ]
    .iter()
    .map(|digest| digest.to_string())
    .collect();
    all.push(outside.to_string());
    all
}

/// Source paths `Bio` refuses for a split or Keep progress, the last of them a folder `outside`
/// the library.
pub fn lecture_sources(outside: &str) -> Vec<String> {
    let mut all: Vec<String> = [
        "",
        "Bio",
        "Bio/",
        "/Bio/a.pdf",
        "Bio/../a.pdf",
        "Bio/../../a.pdf",
        "../Bio/a.pdf",
        "Chem/a.pdf",
        "./Bio/a.pdf",
        "Bio/\0",
        "Bio\\a.pdf",
    ]
    .iter()
    .map(|path| path.to_string())
    .collect();
    all.push(outside.to_string());
    all
}
