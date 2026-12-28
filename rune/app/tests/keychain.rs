//! A test run must never reach the owner's Keychain. `app/src/keychain.rs` is the one file that
//! names the crate that does, and it opens an entry in one place: `open_entry`, which exists as
//! it is only in a normal build. In a test build the same function opens nothing and panics.
//! `arbor-rune` is a program, so its unit tests are the only tests that can link that file, and
//! they get the test build of it. These checks read the sources; they build and call nothing.
//! They look for that crate and for the system's `security` tool, by name: another way in, such as
//! a binding to the system's Security framework, would get past them.

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

const CRATE: &str = "keyring";
/// This file, which holds the samples the checks refuse and so may spell what they look for.
const GUARD: &str = "app/tests/keychain.rs";
/// The one file that may name the crate, and the one manifest that may depend on it.
const ADAPTER: &str = "app/src/keychain.rs";
const MANIFEST: &str = "app/Cargo.toml";
/// The function that opens an entry, once as a normal build has it and once as a test build has it.
const OPEN: &str = "fn open_entry(";
const NORMAL: &str = "#[cfg(not(test))]";
const TEST: &str = "#[cfg(test)]";

/// `source` without comments and without the insides of string and character literals, so that
/// what is left is code, and the insides of its string literals.
fn scan(source: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut literals = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        match chars[i] {
            '/' if next == Some('/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                let mut depth = 1;
                i += 2;
                while i < chars.len() && depth > 0 {
                    if chars[i..].starts_with(&['*', '/']) {
                        depth -= 1;
                        i += 2;
                    } else if chars[i..].starts_with(&['/', '*']) {
                        depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push(' ');
            }
            '"' => {
                let hashes = out.chars().rev().take_while(|c| *c == '#').count();
                let raw = out[..out.len() - hashes].ends_with('r');
                let mark: Vec<char> = format!("\"{}", "#".repeat(hashes)).chars().collect();
                i += 1;
                let from = i;
                while i < chars.len() {
                    if !raw && chars[i] == '\\' {
                        i += 2;
                    } else if chars[i] == '"' && (!raw || chars[i..].starts_with(&mark)) {
                        break;
                    } else {
                        i += 1;
                    }
                }
                literals.push(chars[from..i.min(chars.len())].iter().collect());
                i += 1;
                out.push_str("\"\"");
            }
            '\'' if next == Some('\\') => {
                i += 3;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
                out.push_str("''");
            }
            // 'x' is a character; 'x without the closing quote is a lifetime.
            '\'' if chars.get(i + 2) == Some(&'\'') => {
                i += 3;
                out.push_str("''");
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    (out, literals)
}

/// Where `word` stands as a whole identifier in `code`.
fn mentions(code: &str, word: &str) -> Vec<usize> {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(word)
        .filter(|(at, _)| {
            !code[..*at].chars().next_back().is_some_and(part)
                && !code[at + word.len()..].chars().next().is_some_and(part)
        })
        .map(|(at, _)| at)
        .collect()
}

/// What follows each mention of the crate in `code`: the first name of the path it starts, or
/// nothing when it starts no path.
fn paths(code: &str) -> Vec<Option<String>> {
    mentions(code, CRATE)
        .into_iter()
        .map(|at| {
            let rest = code[at + CRATE.len()..].trim_start().strip_prefix("::")?;
            let rest = rest.trim_start();
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            Some(rest[..end].to_string())
        })
        .collect()
}

/// The one item `fn open_entry` that `attr` marks, from the attribute to its closing brace; `None`
/// unless there is exactly one, and it closes.
fn twin(code: &str, attr: &str) -> Option<Range<usize>> {
    let mut marked = code
        .match_indices(attr)
        .map(|(at, _)| at)
        .filter(|at| code[at + attr.len()..].trim_start().starts_with(OPEN));
    let start = marked.next().filter(|_| marked.next().is_none())?;
    let mut depth = 0;
    for (at, c) in code[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 1 => return Some(start..start + at + 1),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Why the adapter `source` could let a test reach the Keychain: `open_entry` has to exist twice,
/// the normal one opening an entry once and the test one panicking, and nothing else may open one.
fn entry_problems(source: &str) -> Vec<String> {
    let code = scan(source).0;
    let (Some(normal), Some(test)) = (twin(&code, NORMAL), twin(&code, TEST)) else {
        return vec![format!(
            "{OPEN}..) is not there once under {NORMAL} and once under {TEST}"
        )];
    };
    if normal.start < test.end && test.start < normal.end {
        return vec![format!("one {OPEN}..) holds the other")];
    }
    let mut problems = Vec::new();
    let (normal_code, test_code) = (&code[normal.clone()], &code[test.clone()]);
    let test_body = &test_code[test_code.find('{').unwrap_or_default()..];
    if mentions(test_body, "panic").is_empty()
        || !paths(test_body).is_empty()
        || !mentions(test_body, "Entry").is_empty()
    {
        problems.push(format!("the {TEST} {OPEN}..) must panic and open nothing"));
    }
    let opened = mentions(normal_code, "Entry")
        .into_iter()
        .filter(|at| {
            normal_code[at + "Entry".len()..]
                .trim_start()
                .starts_with("::")
        })
        .count();
    if opened != 1 {
        problems.push(format!(
            "the {NORMAL} {OPEN}..) opens {opened} entries, not 1"
        ));
    }
    if paths(normal_code)
        .iter()
        .any(|p| !matches!(p.as_deref(), Some("Entry" | "Error")))
    {
        problems.push(format!(
            "the {NORMAL} {OPEN}..) takes more of {CRATE} than an entry"
        ));
    }
    // Everywhere else the crate may be named for its errors alone, and never in a `use`.
    let mut rest = code.clone();
    for span in [&normal, &test] {
        rest.replace_range(span.clone(), &" ".repeat(span.len()));
    }
    if !mentions(&rest, "Entry").is_empty() {
        problems.push("an entry is named outside open_entry".to_string());
    }
    if paths(&rest).iter().any(|p| p.as_deref() != Some("Error")) {
        problems.push(format!("{CRATE} is named for more than its errors"));
    }
    for at in mentions(&code, "use") {
        let statement = &code[at..at + code[at..].find(';').unwrap_or(code.len() - at)];
        if !mentions(statement, CRATE).is_empty() {
            problems.push(format!("a use of {CRATE}"));
        }
    }
    problems
}

/// Whether `source`, a file of the workspace at `path`, names the crate that reaches the Keychain,
/// as code or as a dependency.
fn names_crate(path: &str, source: &str) -> bool {
    if path.ends_with(".rs") {
        return !mentions(&scan(source).0, CRATE).is_empty();
    }
    source.lines().any(|l| {
        let l = l.split('#').next().unwrap_or_default();
        // Under its own name only: a renamed dependency would slip past the check on code.
        l.contains(CRATE) && !(path == MANIFEST && l.starts_with(CRATE))
    })
}

/// Whether `source` names the system's `security` tool, which a test could run to read the
/// Keychain without the crate.
fn runs_security_tool(path: &str, source: &str) -> bool {
    path != GUARD
        && scan(source)
            .1
            .iter()
            .any(|l| l == "security" || l.ends_with("/security"))
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                files(&path, out);
            }
        } else if name == "Cargo.toml" || name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// Every Rust source and manifest of the workspace, by its path inside `rune/`.
fn workspace() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    files(root, &mut found);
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

#[test]
fn only_the_adapter_names_the_keychain_crate() {
    let workspace = workspace();
    assert!(workspace.len() > 20, "found the sources");
    let named: Vec<&str> = workspace
        .iter()
        .filter(|(path, source)| names_crate(path, source))
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(named, [ADAPTER]);
}

#[test]
fn the_adapter_opens_an_entry_in_one_place_that_a_test_build_does_not_have() {
    let workspace = workspace();
    let (_, adapter) = workspace.iter().find(|(path, _)| path == ADAPTER).unwrap();
    assert_eq!(entry_problems(adapter), Vec::<String>::new());
    // The same text with its split taken apart, or with a way to open an entry added, is refused.
    let open = "keyring::Entry::new(\"com.arbor.app\", a)";
    for (from, to) in [
        ("#[cfg(not(test))]\n", ""),
        ("#[cfg(test)]\nfn open_entry", "fn open_entry"),
        ("panic!(", "drop("),
        (
            "panic!(\"a test may not reach the Keychain: no entry is opened in a test build\");",
            "keyring::Entry::new(\"com.arbor.app\", _account).map_err(|e| secret_error(\"error\", e))",
        ),
        (
            "pub struct KeychainStore;",
            &format!("pub fn saved(a: &str) -> Option<String> {{ {open}.ok()?.get_password().ok() }}"),
        ),
    ] {
        let changed = adapter.replacen(from, to, 1);
        assert_ne!(&changed, adapter, "{from}");
        assert!(!entry_problems(&changed).is_empty(), "passed: {from} -> {to}");
    }
}

/// An adapter that holds the two builds of `open_entry`, and `more` besides.
fn adapter(more: &str) -> String {
    format!(
        "#[cfg(not(test))]\n\
         fn open_entry(account: &str) -> Result<keyring::Entry, E> {{\n\
             const SERVICE: &str = \"com.arbor.app\";\n\
             keyring::Entry::new(SERVICE, account).map_err(f)\n\
         }}\n\
         #[cfg(test)]\n\
         fn open_entry(_account: &str) -> Result<keyring::Entry, E> {{\n\
             panic!(\"a test may not reach the Keychain\");\n\
         }}\n{more}"
    )
}

#[test]
fn the_entry_check_refuses_every_way_a_test_could_come_to_open_an_entry() {
    let tests = "#[cfg(test)]\nmod tests {\n use super::*;\n";
    let bad = [
        // A test names an entry itself, or takes more of the crate than its errors.
        format!("{}fn t() {{ keyring::Entry::new(a, b); }} }}", adapter(tests)),
        format!("{}use keyring::{{Entry, Error}}; }}", adapter(tests)),
        format!("{}use keyring::*; }}", adapter(tests)),
        format!("{}fn t() {{ Entry::new(a, b); }} }}", adapter(tests)),
        format!("{}fn t() {{ keyring::mock::default_credential_builder(); }} }}", adapter(tests)),
        // A helper that opens an entry outside the one function, which a test then calls: free,
        // as an associated function, or `pub` for another file's tests.
        format!(
            "{}fn entry(a: &str) -> Result<keyring::Entry, E> {{ keyring::Entry::new(S, a) }}\n{tests}fn t() {{ entry(\"x\").unwrap().get_password(); }} }}",
            adapter("")
        ),
        adapter("pub fn saved_key(a: &str) -> String { keyring::Entry::new(S, a).unwrap().get_password().unwrap() }"),
        adapter("impl KeychainStore { fn entry(a: &str) -> keyring::Entry { keyring::Entry::new(S, a).unwrap() } }"),
        // A new name for the entry, or for the crate.
        adapter("use keyring::Entry as E;"),
        adapter("use keyring as k;"),
        adapter("use keyring::Error;"),
        adapter("use ::keyring::{Error};"),
        adapter("extern crate keyring as k;"),
        adapter("type E = keyring::Entry;"),
        adapter("fn f() -> keyring::macos::MacCredential { todo!() }"),
        // The normal function opens two entries, or takes more of the crate than an entry.
        adapter("").replace(
            "keyring::Entry::new(SERVICE, account).map_err(f)",
            "keyring::Entry::new(SERVICE, account).map_err(f); keyring::Entry::new(SERVICE, account).map_err(f)",
        ),
        adapter("").replace("keyring::Entry::new(SERVICE", "keyring::mock::MockCredential::new(SERVICE"),
        // The split is gone: no attribute on either, a changed attribute, a test function that
        // opens an entry or doesn't panic, or two of the normal one.
        adapter("").replace("#[cfg(not(test))]\n", ""),
        adapter("").replace("#[cfg(test)]\n", ""),
        adapter("").replace("#[cfg(not(test))]", "#[cfg(not(all(test)))]"),
        adapter("").replace("#[cfg(not(test))]", "#[cfg(any(not(test), unix))]"),
        adapter("").replace("#[cfg(test)]\nfn", "#[cfg(all(test, unix))]\nfn"),
        adapter("").replace("panic!(\"a test may not reach the Keychain\");", "Err(E)"),
        adapter("").replace(
            "panic!(\"a test may not reach the Keychain\");",
            "panic!(\"no\"); keyring::Entry::new(S, a);",
        ),
        adapter("").replace(
            "panic!(\"a test may not reach the Keychain\");",
            "keyring::Entry::new(S, _account).map_err(f)",
        ),
        adapter("#[cfg(not(test))]\nfn open_entry(account: &str) -> R { keyring::Entry::new(S, account) }"),
        // The crate used for more than an entry, in either function.
        adapter("").replace(
            "panic!(\"a test may not reach the Keychain\");",
            "panic!(\"no\"); keyring::macos::MacCredential::new_with_target(None, S, a);",
        ),
        adapter("").replace(
            "keyring::Entry::new(SERVICE, account).map_err(f)",
            "keyring::macos::MacCredential::new_with_target(None, S, a); keyring::Entry::new(SERVICE, account).map_err(f)",
        ),
        // A second normal function with nothing in it, one nested in the other, an entry named
        // in the test function without the crate, a normal function that opens none.
        adapter("#[cfg(not(test))]\nfn open_entry(account: &str) -> R { todo!() }"),
        adapter("")
            .replace(
                "fn open_entry(_account: &str) -> Result<keyring::Entry, E> {",
                "fn open_entry(_account: &str) -> Result<keyring::Entry, E> { Entry::new(S, a);",
            ),
        adapter("").replace("keyring::Entry::new(SERVICE, account).map_err(f)", "todo!()"),
        format!(
            "#[cfg(not(test))]\nfn open_entry(a: &str) -> R {{\n{}\n keyring::Entry::new(S, a) }}",
            "#[cfg(test)]\nfn open_entry(_a: &str) -> R { panic!(\"no\") }"
        ),
        // The two builds swapped.
        adapter("")
            .replace("#[cfg(not(test))]", "#[cfg(MARK)]")
            .replace("#[cfg(test)]", "#[cfg(not(test))]")
            .replace("#[cfg(MARK)]", "#[cfg(test)]"),
    ];
    for source in bad {
        assert!(!entry_problems(&source).is_empty(), "passed: {source}");
    }
    let fine = [
        adapter(""),
        adapter(
            "pub struct KeychainStore;\n\
             impl SecretStore for KeychainStore {\n\
                 fn get(&self, a: &str) -> R { match open_entry(a)?.get_password() {\n\
                     Ok(p) => Ok(Some(p)), Err(keyring::Error::NoEntry) => Ok(None),\n\
                     Err(e) => Err(g(e)) } }\n\
             }\n\
             fn secret_error(e: keyring::Error) -> E { keyring :: Error::NoEntry; todo!() }\n\
             // keyring::Entry, use keyring::Entry;\n\
             const WORDS: &str = \"Entry keyring::Entry use keyring\";\n\
             struct MyEntry; fn my_keyring() {}\n\
             #[cfg(test)]\nmod tests { use super::*; fn t() { keyring::Error::NoEntry; } }",
        ),
    ];
    for source in fine {
        assert_eq!(entry_problems(&source), Vec::<String>::new(), "{source}");
    }
}

#[test]
fn the_crate_check_refuses_every_other_file_that_names_the_crate() {
    for (path, source) in [
        ("app/src/main.rs", "use keyring::Entry;"),
        ("app/src/main.rs", "use keyring as k;"),
        ("app/src/main.rs", "extern crate keyring as k;"),
        ("app/src/main.rs", "fn f() { keyring :: Entry::new(a, b); }"),
        (
            "app/tests/other.rs",
            "#[test]\nfn t() { keyring::Entry::new(a, b); }",
        ),
        ("core/Cargo.toml", "keyring = \"3\""),
        (
            "app/Cargo.toml",
            "kr = { package = \"keyring\", version = \"3\" }",
        ),
    ] {
        assert!(names_crate(path, source), "passed: {path}: {source}");
    }
    for (path, source) in [
        (
            "app/Cargo.toml",
            "keyring = { version = \"3\" } # the Keychain",
        ),
        ("core/Cargo.toml", "serde = \"1\" # not keyring"),
        (
            "app/src/main.rs",
            "// keyring\n/* keyring */\nlet m = \"keyring get failed\";",
        ),
        ("app/src/main.rs", "let my_keyring = 1; let keyrings = 2;"),
        ("app/src/main.rs", "let c = '\"'; let u = \"https://x\";"),
    ] {
        assert!(!names_crate(path, source), "flagged: {path}: {source}");
    }
}

/// Whether the app has a library target, which a test in `tests/` could link without the test
/// build of the adapter.
fn has_library(workspace: &[(String, String)]) -> bool {
    workspace.iter().any(|(path, source)| {
        path == "app/src/lib.rs"
            || (path == MANIFEST && source.lines().any(|l| l.trim().starts_with("[lib]")))
    })
}

#[test]
fn the_app_is_a_program_alone_so_only_its_unit_tests_link_the_adapter() {
    assert!(!has_library(&workspace()));
    let file = |path: &str, source: &str| (path.to_string(), source.to_string());
    assert!(has_library(&[file("app/src/lib.rs", "")]));
    assert!(has_library(&[file(
        MANIFEST,
        "[package]\n[lib]\npath = \"x.rs\""
    )]));
    assert!(!has_library(&[
        file(MANIFEST, "[package]\n[[bin]]\n"),
        file("core/src/lib.rs", "")
    ]));
}

#[test]
fn no_source_runs_the_system_security_tool() {
    for (path, source) in workspace() {
        if path.ends_with(".rs") {
            assert!(!runs_security_tool(&path, &source), "{path}");
        }
    }
    for source in [
        "Command::new(\"/usr/bin/security\")",
        "Command::new(\"security\").args([\"find-generic-password\"])",
        "let tool = r#\"/usr/bin/security\"#;",
        "std::process::Command::new(\"/usr/bin/security\").status();",
        "let a = r#\"\\\"#; Command::new(\"security\");",
    ] {
        assert!(
            runs_security_tool("app/tests/x.rs", source),
            "passed: {source}"
        );
        assert!(runs_security_tool(ADAPTER, source), "passed: {source}");
    }
    for source in [
        "// /usr/bin/security\nlet x = 1;",
        "let m = \"the security of keys\"; let n = \"security-framework\";",
        "let s = \"securitys\"; let t = \"/usr/bin/security.d\";",
    ] {
        assert!(
            !runs_security_tool("app/tests/x.rs", source),
            "flagged: {source}"
        );
    }
    assert!(!runs_security_tool(GUARD, "\"/usr/bin/security\""));
}

#[test]
fn the_crate_check_reads_code_only() {
    for source in [
        "use keyring::Entry;",
        "let e = keyring :: Entry::new(a, b);",
        "extern crate keyring as k;",
        "let u = \"https://x\"; keyring::Entry::new(a, b);",
        "let c = '\"'; keyring::Entry::new(a, b);",
    ] {
        assert!(
            !mentions(&scan(source).0, CRATE).is_empty(),
            "missed: {source}"
        );
    }
    for source in [
        "// keyring",
        "/* keyring */",
        "let m = \"keyring get failed\";",
        "let my_keyring = 1;",
        "let keyrings = 1;",
    ] {
        assert!(
            mentions(&scan(source).0, CRATE).is_empty(),
            "flagged: {source}"
        );
    }
}
