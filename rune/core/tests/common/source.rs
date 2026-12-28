//! Reading Rust sources as text, for the tests that scan them.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `source` with comments, and the insides of string and character literals, turned into spaces
/// (line breaks stay), so what is left is code and its byte positions and line numbers are the
/// ones of the original. Handles nested block comments, raw strings (`r#"…"#`, `br"…"`), escapes
/// and lifetimes (`'a` is not a literal).
/// What takes the place of `c`: a line break stays, anything else becomes as many spaces as it
/// has bytes, so every byte position is still the one of the original.
fn blank(c: char) -> String {
    if c == '\n' {
        "\n".to_string()
    } else {
        " ".repeat(c.len_utf8())
    }
}

pub fn code_only(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let before = if i == 0 { None } else { Some(chars[i - 1]) };
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push_str(&blank(chars[i]));
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push_str(&blank(chars[i]));
                    i += 1;
                }
            }
        } else if (c == 'r' || (c == 'b' && next == Some('r')))
            && !before.is_some_and(is_ident)
            && raw_string_opening(&chars, i).is_some()
        {
            let (opening, hashes) = raw_string_opening(&chars, i).unwrap();
            for ch in &chars[i..i + opening] {
                out.push(*ch);
            }
            i += opening;
            let closing: Vec<char> = std::iter::once('"')
                .chain(std::iter::repeat_n('#', hashes))
                .collect();
            while i < chars.len() && !chars[i..].starts_with(&closing) {
                out.push_str(&blank(chars[i]));
                i += 1;
            }
            for ch in chars.iter().skip(i).take(closing.len()) {
                out.push(*ch);
            }
            i += closing.len();
        } else if c == '"' {
            out.push('"');
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(' ');
                    out.push_str(&blank(chars[i + 1]));
                    i += 2;
                } else {
                    out.push_str(&blank(chars[i]));
                    i += 1;
                }
            }
            out.push('"');
            i += 1;
        } else if c == '\'' {
            // A character literal is `'x'` or `'\…'`; anything else is a lifetime or a label.
            let escaped = next == Some('\\');
            let end = if escaped {
                (i + 2..chars.len().min(i + 12)).find(|&j| {
                    chars[j] == '\'' && chars[j - 1] != '\\' || (j == i + 3 && chars[j] == '\'')
                })
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            match end {
                Some(end) => {
                    out.push('\'');
                    for ch in &chars[i + 1..end] {
                        out.push_str(&blank(*ch));
                    }
                    out.push('\'');
                    i = end + 1;
                }
                None => {
                    out.push('\'');
                    i += 1;
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// For `r"`, `r#"`, `br"` at `at`: how many characters the opening takes and how many `#`.
fn raw_string_opening(chars: &[char], at: usize) -> Option<(usize, usize)> {
    let mut j = at;
    if chars.get(j) == Some(&'b') {
        j += 1;
    }
    if chars.get(j) != Some(&'r') {
        return None;
    }
    j += 1;
    let mut hashes = 0;
    while chars.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    (chars.get(j) == Some(&'"')).then_some((j + 1 - at, hashes))
}

/// The text of each string literal of `source`, in order, as it stands in the source (escapes
/// are not resolved). Literals inside comments are not included.
pub fn string_literals(source: &str) -> Vec<String> {
    let masked = code_only(source);
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(open) = masked[at..].find('"').map(|n| n + at) {
        let Some(close) = masked[open + 1..].find('"').map(|n| n + open + 1) else {
            break;
        };
        found.push(source[open + 1..close].to_string());
        at = close + 1;
    }
    found
}

/// Where `word` stands in `code` as a whole word.
pub fn word_positions(code: &str, word: &str) -> Vec<usize> {
    code.match_indices(word)
        .map(|(at, _)| at)
        .filter(|&at| {
            let before = code[..at].chars().next_back();
            let after = code[at + word.len()..].chars().next();
            !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
        })
        .collect()
}

/// Whether `code` (as [`code_only`] gives it) starts a `Core`, or has the means to: it names the
/// function `Core::start` or `Core::start_with_watch` (called or not: `.map(Core::start)`,
/// `let make = Core::start;`, `<Core>::start`), or it gives `Core` another name (`use … Core as C`,
/// `type C = Core;`), after which `C::start(…)` no longer says what it starts. Where `Core` is
/// named as a type only, or `shutdown` is called, nothing is started.
pub fn names_a_core_start(code: &str) -> bool {
    let compact: String = code.split_whitespace().collect();
    let by_path = ["Core::start", "Core>::start"].iter().any(|form| {
        compact
            .match_indices(form)
            .any(|(at, _)| !compact[..at].chars().next_back().is_some_and(is_ident))
    });
    by_path
        || word_positions(code, "Core").into_iter().any(|at| {
            let after = code[at + "Core".len()..].trim_start();
            let renamed = after
                .strip_prefix("as")
                .is_some_and(|rest| !rest.starts_with(is_ident));
            let aliased = after.starts_with(';')
                && identifier(statement_before(code, at).trim_start()) == "type";
            renamed || aliased
        })
}

/// `code` with the white space around `::`, braces, commas and `*` taken out and any other run of
/// white space made one space, so that `db as store` stays three words and `a :: { b }` is `a::{b}`.
fn tight(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let punctuation = [':', '{', '}', ',', '*'];
    for word in code.split_whitespace() {
        if !out.is_empty() && !out.ends_with(punctuation) && !word.starts_with(punctuation) {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// The paths a `use` tree brings in, written out in full: `a::{b, c::{self, d as e}}` is `a::b`,
/// `a::c`, `a::c::d`; a glob is `a::*`. `prefix` is what stands before the tree.
fn expand_use(prefix: &str, tree: &str, out: &mut Vec<String>) {
    let (mut depth, mut start) = (0_usize, 0);
    let mut items = Vec::new();
    for (at, c) in tree.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(&tree[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    items.push(&tree[start..]);
    for item in items {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some(open) = item.find('{') {
            let head = item[..open].trim_end_matches(':');
            let close = item.rfind('}').unwrap_or(item.len());
            let inner = &item[open + 1..close];
            expand_use(&join_path(prefix, head), inner, out);
            continue;
        }
        let name = item.split(" as ").next().unwrap_or(item).trim();
        out.push(if name == "self" {
            prefix.to_string()
        } else {
            join_path(prefix, name)
        });
    }
}

fn join_path(prefix: &str, name: &str) -> String {
    let name = name.trim_start_matches(':');
    match (prefix.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (_, true) => prefix.to_string(),
        _ => format!("{prefix}::{name}"),
    }
}

/// Every path the `use` declarations of `code` (as [`code_only`] gives it) bring in, written out in
/// full whatever the nesting, the line breaks, a leading `::`, `pub`, `self`, `as` or a glob:
/// `use std::{fs, process::Command};` gives `std::fs` and `std::process::Command`.
pub fn use_paths(code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for at in word_positions(code, "use") {
        // A `use` that starts an item: after `;`, `{`, `}`, `]` (an attribute), or the start, with
        // an optional visibility before it.
        let before = code[..at].trim_end();
        let before = match before.strip_suffix(')') {
            Some(inner) => inner.rfind("pub").map_or(before, |p| inner[..p].trim_end()),
            None => before.strip_suffix("pub").unwrap_or(before).trim_end(),
        };
        if !(before.is_empty() || before.ends_with([';', '{', '}', ']'])) {
            continue;
        }
        let (mut depth, mut end) = (0_usize, code.len());
        for (offset, c) in code[at..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                ';' if depth == 0 => {
                    end = at + offset;
                    break;
                }
                _ => {}
            }
        }
        let tree = tight(&code[at + "use".len()..end]);
        expand_use("", &tree, &mut found);
    }
    found
}

/// Whether `code` (as [`code_only`] gives it) names `path` (`arbor_core::api`, `std::process`): as
/// a path written out where it is used, or as an item of a `use`, in any form of `use`
/// (`use arbor_core::{Core, api::settings::get_settings};`). A longer name that only starts the same
/// is not the path.
pub fn names_path(code: &str, path: &str) -> bool {
    let named = |found: &str| {
        found
            .strip_prefix(path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    };
    let tight_code = tight(code);
    let written = tight_code.match_indices(path).any(|(at, _)| {
        !tight_code[..at].chars().next_back().is_some_and(is_ident) && named(&tight_code[at..])
    });
    written || use_paths(code).iter().any(|found| named(found))
}

/// The identifier that starts `text`, if one does.
pub fn identifier(text: &str) -> &str {
    let end = text.find(|c: char| !is_ident(c)).unwrap_or(text.len());
    &text[..end]
}

/// The statement or item `at` is in, up to `at`: from just after the `;`, `{` or `}` before it.
pub fn statement_before(code: &str, at: usize) -> &str {
    let start = code[..at]
        .rfind([';', '{', '}'])
        .map_or(0, |found| found + 1);
    &code[start..at]
}

pub fn rust_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rust_files_under(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// Every Rust file of the workspace (the folder above this crate) with its path under `rune/`
/// and its text.
pub fn workspace_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    rust_files_under(root, &mut found);
    found.sort();
    found
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (name, fs::read_to_string(&path).unwrap())
        })
        .collect()
}

/// The text of the argument that starts at `from` in `code` (the byte just after a call's `(`):
/// up to the `,` or the closing `)` that ends it, with nested brackets kept whole.
pub fn first_argument(code: &str, from: usize) -> &str {
    let mut depth = 0_usize;
    for (offset, c) in code[from..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => return &code[from..from + offset],
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => return &code[from..from + offset],
            _ => {}
        }
    }
    &code[from..]
}

/// What each struct literal `owner { … }` in `code` gives its field `field`: the text of the value
/// after `field:`, or the field's own name for a field given by a variable of that name (`files,`).
/// Whitespace is taken out first, so the literal is found however the source is laid out.
pub fn field_values(code: &str, owner: &str, field: &str) -> Vec<String> {
    let squeezed: String = code.split_whitespace().collect();
    let mut found = Vec::new();
    for (at, _) in squeezed.match_indices(&format!("{owner}{{")) {
        if squeezed[..at].chars().next_back().is_some_and(is_ident) {
            continue;
        }
        let mut rest = &squeezed[at + owner.len() + 1..];
        // The literal's items, each up to its own top-level comma, until the brace that closes it.
        loop {
            let item = first_argument(&squeezed, squeezed.len() - rest.len());
            if item == field {
                found.push(field.to_string());
            } else if let Some(value) = item.strip_prefix(&format!("{field}:")) {
                found.push(value.to_string());
            }
            let after = &rest[item.len()..];
            match after.chars().next() {
                Some(',') => rest = &after[1..],
                _ => break,
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` blanks, which is what `code_only` leaves where `n` characters of comment or literal were.
    fn gap(n: usize) -> String {
        " ".repeat(n)
    }

    #[test]
    fn code_only_keeps_code_and_blanks_comments_and_literals() {
        let cases = [
            (
                "let a = 1; // AppDirs::new",
                format!("let a = 1; {}", gap(15)),
            ),
            ("a /* b */ c", format!("a {} c", gap(7))),
            ("a /* b /* c */ d */ e", format!("a {} e", gap(17))),
            (
                "let s = \"AppDirs::new\";",
                format!("let s = \"{}\";", gap(12)),
            ),
            ("let s = \"a \\\" b\";", format!("let s = \"{}\";", gap(6))),
            (
                "let s = r#\"a \" b\"#;",
                format!("let s = r#\"{}\"#;", gap(5)),
            ),
            ("let s = br\"x\";", format!("let s = br\"{}\";", gap(1))),
            ("let c = 'x'; f()", format!("let c = '{}'; f()", gap(1))),
            ("let c = '\\''; f()", format!("let c = '{}'; f()", gap(2))),
            (
                "let c = '\"'; f(\"y\")",
                format!("let c = '{}'; f(\"{}\")", gap(1), gap(1)),
            ),
            (
                "fn f<'a>(x: &'a str) {}",
                "fn f<'a>(x: &'a str) {}".to_string(),
            ),
            ("for_x(\"y\")", format!("for_x(\"{}\")", gap(1))),
            (
                "let s = \"é…\"; // ü",
                format!("let s = \"{}\"; {}", gap(5), gap(5)),
            ),
        ];
        for (source, expected) in cases {
            assert_eq!(code_only(source), expected, "{source}");
            assert_eq!(code_only(source).len(), source.len());
        }
        assert_eq!(code_only("a\n// b\nc").lines().count(), 3);
    }

    #[test]
    fn string_literals_gives_the_texts_of_literals_and_not_of_comments() {
        let source = "let a = \"x/y\"; // \"no\"\nlet b = r#\"p \"q\" r\"#; let c = '\"'; f(\"z\")";
        assert_eq!(string_literals(source), ["x/y", "p \"q\" r", "z"]);
    }

    #[test]
    fn use_paths_writes_out_every_form_of_use_in_full() {
        let paths = |source: &str| use_paths(&code_only(source));
        assert_eq!(paths("use std::fs;"), ["std::fs"]);
        assert_eq!(
            paths("use std::{fs, process::Command};"),
            ["std::fs", "std::process::Command"]
        );
        assert_eq!(
            paths("use std::{\n    io::{self, Read},\n    process::{Command as C, Stdio},\n};"),
            [
                "std::io",
                "std::io::Read",
                "std::process::Command",
                "std::process::Stdio"
            ]
        );
        assert_eq!(
            paths("pub(crate) use ::std::process as p;"),
            ["std::process"]
        );
        assert_eq!(paths("pub use std::*;"), ["std::*"]);
        assert_eq!(paths("use std as s;"), ["std"]);
        assert_eq!(
            paths("fn f() { use libc::kill; }\n#[allow(x)] use a::b;"),
            ["libc::kill", "a::b"]
        );
        // A word that only ends in `use`, or a `use` in a comment, is none.
        assert_eq!(
            paths("let reuse = 1; // use std::process;\nlet o = Use::x;"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn names_path_sees_a_path_written_out_and_one_of_a_use_in_any_form() {
        let yes = [
            (
                "arbor_core::api",
                "use arbor_core::api::settings::get_settings;",
            ),
            (
                "arbor_core::api",
                "use arbor_core::{Core, api::settings::get_settings};",
            ),
            (
                "arbor_core::api",
                "use arbor_core::{\n    Core,\n    api::{self, library::*},\n};",
            ),
            ("arbor_core::api", "use arbor_core::{self, api};"),
            (
                "arbor_core::api",
                "arbor_core :: api :: settings :: get_settings(&c)",
            ),
            ("std::process", "use std::{fs, process::Command};"),
            ("std::process", "use std::{fs, process};"),
            ("std::process", "std::process::exit(1)"),
        ];
        for (path, source) in yes {
            assert!(names_path(&code_only(source), path), "{path} in {source}");
        }
        let no = [
            ("arbor_core::api", "use arbor_core::{Core, CoreConfig};"),
            ("arbor_core::api", "use arbor_core::apis::x;"),
            ("arbor_core::api", "// use arbor_core::api::x;"),
            ("std::process", "use crate::process::{self, Fleet};"),
            ("std::process", "use std::{fs, processes::Command};"),
        ];
        for (path, source) in no {
            assert!(!names_path(&code_only(source), path), "{path} in {source}");
        }
    }

    #[test]
    fn first_argument_and_field_values_read_one_argument_and_one_field_whole() {
        let code = "f(a.join(b, c), d)";
        assert_eq!(first_argument(code, 2), "a.join(b, c)");
        assert_eq!(first_argument("g(x)", 2), "x");
        let literal = "let c = Config { hub, files: s.dir.path().join(\"a\"), lines };";
        let literal = code_only(literal);
        assert_eq!(
            field_values(&literal, "Config", "files"),
            ["s.dir.path().join(\"\")"]
        );
        // Another struct's field of the same name, and a longer name that ends in it, are not it.
        let other = code_only("Other { files: x }; Config { profiles: y }");
        assert_eq!(
            field_values(&other, "Config", "files"),
            Vec::<String>::new()
        );
    }
}
