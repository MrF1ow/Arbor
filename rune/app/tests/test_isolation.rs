//! The app's own tests must never reach the owner's settings, Keychain, provider accounts or
//! libraries. `core/tests/isolation.rs`, `library_scratch.rs` and `real_home.rs` keep that for the
//! tests of `arbor-core` by reading `core/` only; this file says the same rules for all test code
//! of the app: every file under `app/tests/` and what stands under `#[cfg(test)]` in `app/src/`.
//!
//! The rules, each a scan of code (comments and the insides of strings are blanked, as the scans
//! of core read them):
//!
//! * A test starts no `Core`, and fills no `CoreConfig`, `AppDirs` or worker bridge
//!   (`PythonBridge`) itself: the one way is `core_support::Setup`, which puts every folder in a
//!   scratch folder, the keys in memory and the worker's place taken by a stand-in.
//! * A test builds no `KeychainStore` (outside an `#[ignore]`d test and `tests/keychain.rs`) and
//!   names no way to a home folder: `home_dir`, `getpwuid`, `NSHomeDirectory`, `/Users/…`, `~/…`,
//!   the variable that carries the real home to the scratch initialiser, or the variable `HOME` (see [`MAY_NAME_HOME`]).
//! * A test makes a library only with `api_support::library` or `Setup::with_library` (which go
//!   through `library_in`), or in a `tempfile` folder, and names no library under the home or the
//!   temp folders of the system.
//! * `main.rs` includes `core/tests/common` under `cfg(test)`: that gives the test program a
//!   scratch `HOME` before any test runs.
//!
//! Each rule is shown on planted text, never on a test that breaks it.

#[path = "../../core/tests/common/source.rs"]
mod source;

use std::ops::Range;

use source::{code_only, identifier, names_a_core_start, string_literals, word_positions};

/// The test files that name the variable `HOME`, and why. Each sets it for a program it starts,
/// to a scratch folder; none uses the value of its own.
const MAY_NAME_HOME: [(&str, &str); 4] = [
    (
        "app/tests/common/mod.rs",
        "starts `arbor-rune` with a scratch `HOME` and no other variable of the test run",
    ),
    (
        "app/tests/cli.rs",
        "checks that child's `HOME` is the scratch one, and reads its own only to show it differs",
    ),
    (
        "app/tests/bundle.rs",
        "runs `bundle.sh` with `HOME` set to a folder of its scratch tree",
    ),
    (
        "app/tests/live_run_doc.rs",
        "runs the live-run steps with `HOME` set to a folder of its scratch tree",
    ),
];

/// The one file that may build `KeychainStore`: it holds samples of the forms it refuses.
const KEYCHAIN_SCAN: &str = "app/tests/keychain.rs";

/// The name of the variable that carries the real home to the scratch initialiser, written in two
/// parts so that no scan for it finds it here.
const REAL_HOME_NAME: &str = concat!("ARBOR_TEST_", "REAL_HOME");

/// This file: the texts it plants spell what the rules look for in literals, so its literals are
/// not read. Its code is.
const THIS_FILE: &str = "app/tests/test_isolation.rs";

/// One piece of test code: its code (as [`code_only`] gives it) and its text as written, which
/// have the same byte positions.
struct Chunk {
    code: String,
    text: String,
}

/// Whether `path` (under `rune/`) is a file that is test code as a whole.
fn is_test_file(path: &str) -> bool {
    path.starts_with("app/tests/")
}

/// The spans of `code` that stand under `#[cfg(test)]`: from the attribute to the end of the item
/// it marks (its braces, or its `;`).
fn cfg_test_spans(code: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(found) = code[from..].find("#[cfg(test)]") {
        let start = from + found;
        let (mut parens, mut braces, mut opened) = (0usize, 0usize, false);
        let mut end = code.len();
        for (offset, c) in code[start + 1..].char_indices() {
            let at = start + 1 + offset;
            match c {
                '(' | '[' => parens += 1,
                ')' | ']' => parens = parens.saturating_sub(1),
                ';' if parens == 0 && braces == 0 => {
                    end = at + 1;
                    break;
                }
                '{' => {
                    braces += 1;
                    opened = true;
                }
                '}' => {
                    braces = braces.saturating_sub(1);
                    if opened && braces == 0 {
                        end = at + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        spans.push(start..end);
        from = end;
    }
    spans
}

/// The test code of `source`, the file at `path`: all of it for a file of `app/tests/`, the
/// spans under `#[cfg(test)]` for a file of `app/src/`.
fn test_chunks(path: &str, source: &str) -> Vec<Chunk> {
    let code = code_only(source);
    if is_test_file(path) {
        return vec![Chunk {
            code,
            text: source.to_string(),
        }];
    }
    cfg_test_spans(&code)
        .into_iter()
        .map(|span| Chunk {
            code: code[span.clone()].to_string(),
            text: source[span].to_string(),
        })
        .collect()
}

/// Each `#[test]` function of `code`: whether it is `#[ignore]`d, and its span from the
/// attributes to the closing brace.
fn test_functions(code: &str) -> Vec<(bool, Range<usize>)> {
    let mut found = Vec::new();
    for at in code.match_indices("#[test]").map(|(at, _)| at) {
        let Some(fn_at) = code[at..].find("fn ").map(|n| at + n) else {
            continue;
        };
        let Some(open) = code[fn_at..].find('{').map(|n| fn_at + n) else {
            continue;
        };
        let (mut depth, mut end) = (0usize, code.len());
        for (offset, c) in code[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        found.push((code[at..fn_at].contains("#[ignore"), at..end));
    }
    found
}

/// What each rule finds in one piece of test code.
fn chunk_problems(path: &str, chunk: &Chunk) -> Vec<String> {
    let code = &chunk.code;
    let literals = if path == THIS_FILE {
        Vec::new()
    } else {
        string_literals(&chunk.text)
    };
    let mut found = Vec::new();

    // Core is started, and its folders and worker chosen, only by the set-up.
    if names_a_core_start(code) {
        found.push("starts a Core itself: the one way is `core_support::Setup`".to_string());
    }
    for word in ["CoreConfig", "AppDirs", "PythonBridge"] {
        if !word_positions(code, word).is_empty() {
            found.push(format!(
                "names {word}: the one way is `core_support::Setup`"
            ));
        }
    }

    // The Keychain: only an ignored test builds the store.
    if path != KEYCHAIN_SCAN {
        let tests = test_functions(code);
        for at in word_positions(code, "KeychainStore") {
            let ignored = tests
                .iter()
                .any(|(ignored, span)| *ignored && span.contains(&at));
            if !ignored {
                found.push("names KeychainStore outside an ignored test".to_string());
            }
        }
    }

    // A way to a home folder.
    for word in ["home_dir", "getpwuid", "NSHomeDirectory", "REAL_HOME_VAR"] {
        if !word_positions(code, word).is_empty() {
            found.push(format!("names {word}"));
        }
    }
    let may_name_home = MAY_NAME_HOME.iter().any(|(file, _)| *file == path);
    for literal in &literals {
        let lower = literal.to_lowercase();
        if literal == "HOME" && !may_name_home {
            found.push("reads the variable HOME".to_string());
        }
        if literal.contains(REAL_HOME_NAME) {
            found.push("names the variable of the real home".to_string());
        }
        let in_a_home = lower.starts_with("~/")
            || ["/users/", "/home/"]
                .iter()
                .any(|folder| lower.contains(folder));
        if in_a_home {
            found.push(format!("has the path \"{literal}\""));
        }
    }

    // A library: made with the helper or in a `tempfile` folder, and nowhere in a folder of the
    // system's.
    for literal in &literals {
        let lower = literal.to_lowercase();
        let in_system_folder = ["/tmp", "/var", "/private", "/volumes"]
            .iter()
            .any(|folder| {
                lower
                    .strip_prefix(folder)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            });
        if in_system_folder {
            found.push(format!("has the path \"{literal}\""));
        }
    }
    let makes_library_files = literals.iter().any(|literal| {
        literal.starts_with(".arbor")
            || literal.contains(".arbor/")
            || literal.contains("library.json")
    }) || ["make_repository", "init_knowledge_repo"]
        .iter()
        .any(|word| !word_positions(code, word).is_empty());
    let uses_the_helper = ["library", "with_library", "library_in", "tempfile"]
        .iter()
        .any(|word| !word_positions(code, word).is_empty());
    if makes_library_files && !uses_the_helper {
        found.push(
            "makes library files with no `library`, `with_library`, `library_in` or `tempfile`"
                .to_string(),
        );
    }
    found.sort();
    found.dedup();
    found
}

/// What the rules find in the test code of the file `path` with text `source`.
fn problems(path: &str, source: &str) -> Vec<String> {
    test_chunks(path, source)
        .iter()
        .flat_map(|chunk| chunk_problems(path, chunk))
        .map(|problem| format!("{path}: {problem}"))
        .collect()
}

/// Whether `main.rs` includes `core/tests/common` under `cfg(test)`: the include that gives the
/// test program a scratch `HOME` before any test runs.
fn includes_the_scratch_home_initialiser(main: &str) -> bool {
    let code = code_only(main);
    cfg_test_spans(&code).into_iter().any(|span| {
        let squeezed_code: String = code[span.clone()].split_whitespace().collect();
        let squeezed_text: String = main[span].split_whitespace().collect();
        squeezed_code.ends_with("modcommon;")
            && squeezed_text.contains("#[path=\"../../core/tests/common/mod.rs\"]")
    })
}

/// Every Rust file of the app, by its path under `rune/`.
fn app_sources() -> Vec<(String, String)> {
    source::workspace_sources()
        .into_iter()
        .filter(|(path, _)| path.starts_with("app/"))
        .collect()
}

#[test]
fn the_app_tests_start_no_core_of_their_own_and_reach_no_real_folder_key_or_library() {
    let sources = app_sources();
    assert!(
        sources.len() >= 15,
        "found the sources: {} files",
        sources.len()
    );
    let mut found = Vec::new();
    let (mut chunks, mut in_src) = (0, 0);
    for (path, text) in &sources {
        let here = test_chunks(path, text);
        chunks += here.len();
        in_src += usize::from(!is_test_file(path) && !here.is_empty());
        found.extend(problems(path, text));
    }
    assert_eq!(found, Vec::<String>::new());
    // the scan reads the unit tests of the app too: backend, cache and main are among them
    assert!(
        in_src >= 4,
        "{in_src} source files with test code, {chunks} pieces"
    );
}

#[test]
fn the_files_that_may_name_home_still_do() {
    let sources = app_sources();
    for (file, reason) in MAY_NAME_HOME {
        let text = &sources
            .iter()
            .find(|(path, _)| path == file)
            .unwrap_or_else(|| panic!("{file} is gone"))
            .1;
        assert!(
            string_literals(text)
                .iter()
                .any(|literal| literal == "HOME"),
            "{file} no longer names HOME ({reason}): drop it from the list"
        );
    }
}

#[test]
fn main_includes_the_scratch_home_initialiser_for_tests() {
    let main = &app_sources()
        .into_iter()
        .find(|(path, _)| path == "app/src/main.rs")
        .unwrap()
        .1;
    assert!(
        includes_the_scratch_home_initialiser(main),
        "main.rs must include core/tests/common/mod.rs under cfg(test)"
    );
}

#[test]
fn the_initialiser_include_is_seen_in_its_good_forms_and_missed_in_each_bad_one() {
    let good = [
        "#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "mod ui;\n#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod api_support;\n#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\nfn main() {}",
        "#[cfg(test)]\n#[path=\"../../core/tests/common/mod.rs\"]\nmod  common ;",
    ];
    for sample in good {
        assert!(includes_the_scratch_home_initialiser(sample), "{sample}");
    }
    let bad = [
        "fn main() {}",
        "#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "#[cfg(not(test))]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "// #[cfg(test)]\n// #[path = \"../../core/tests/common/mod.rs\"]\n// mod common;\n",
        "#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod common;\n",
        "#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod other;\n",
        "#[cfg(test)]\nmod common;\n",
        "#[cfg(test)]\nmod api_support;\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
    ];
    for sample in bad {
        assert!(!includes_the_scratch_home_initialiser(sample), "{sample}");
    }
}

/// Planted sources, each broken one way: the rule that must see it, and the text of a problem
/// it must give.
#[test]
fn each_rule_sees_the_source_planted_against_it() {
    let in_tests = "app/tests/planted.rs";
    let in_src = "app/src/planted.rs";
    let in_test_module =
        |body: &str| format!("fn code() {{}}\n#[cfg(test)]\nmod tests {{\n{body}\n}}\n");
    let cases: Vec<(&str, &str, String, &str)> = vec![
        // starts a Core or fills what it is built from
        (
            "starts a Core",
            in_tests,
            "#[test]\nfn t() { let core = Core::start(config); }".into(),
            "starts a Core itself",
        ),
        (
            "starts a Core by a path",
            in_tests,
            "#[test]\nfn t() { let core = arbor_core::Core::start_with_watch(config); }".into(),
            "starts a Core itself",
        ),
        (
            "gives Core another name",
            in_tests,
            "use arbor_core::Core as C;\n#[test]\nfn t() { C::start(config); }".into(),
            "starts a Core itself",
        ),
        (
            "fills a CoreConfig",
            in_tests,
            "#[test]\nfn t() { let config = CoreConfig { main, ..x }; }".into(),
            "names CoreConfig",
        ),
        (
            "makes an AppDirs",
            in_tests,
            "#[test]\nfn t() { let dirs = AppDirs::rooted(&root, id); }".into(),
            "names AppDirs",
        ),
        (
            "builds a worker bridge",
            in_tests,
            "#[test]\nfn t() { let bridge = PythonBridge::for_test(&home); }".into(),
            "names PythonBridge",
        ),
        (
            "starts a Core in a unit test",
            in_src,
            in_test_module("#[test]\nfn t() { Core::start(config); }"),
            "starts a Core itself",
        ),
        (
            "fills a CoreConfig in a unit test",
            in_src,
            in_test_module("fn config() -> CoreConfig { todo!() }"),
            "names CoreConfig",
        ),
        // the Keychain
        (
            "builds the Keychain store in a test",
            in_tests,
            "#[test]\nfn t() { let store = KeychainStore; }".into(),
            "names KeychainStore outside an ignored test",
        ),
        (
            "builds the Keychain store in a helper",
            in_src,
            in_test_module("fn store() -> KeychainStore { KeychainStore }"),
            "names KeychainStore outside an ignored test",
        ),
        (
            "builds the Keychain store in a test that is not ignored",
            in_src,
            in_test_module("#[test]\n#[ignore = \"x\"]\nfn a() { KeychainStore; }\n#[test]\nfn b() { KeychainStore; }"),
            "names KeychainStore outside an ignored test",
        ),
        // a way to a home folder
        (
            "reads HOME",
            in_tests,
            "#[test]\nfn t() { let h = std::env::var(\"HOME\"); }".into(),
            "reads the variable HOME",
        ),
        (
            "reads HOME as an OsString",
            in_src,
            in_test_module("fn h() { let h = std::env::var_os(\"HOME\"); }"),
            "reads the variable HOME",
        ),
        (
            "asks for the home folder",
            in_tests,
            "#[test]\nfn t() { let h = std::env::home_dir(); }".into(),
            "names home_dir",
        ),
        (
            "asks the password file",
            in_tests,
            "#[test]\nfn t() { let h = unsafe { libc::getpwuid(0) }; }".into(),
            "names getpwuid",
        ),
        (
            "names a folder of a user",
            in_tests,
            "#[test]\nfn t() { let p = Path::new(\"/Users/someone/Library\"); }".into(),
            "has the path \"/Users/someone/Library\"",
        ),
        (
            "names the home by its tilde",
            in_src,
            in_test_module("fn t() { let p = \"~/.claude\"; }"),
            "has the path \"~/.claude\"",
        ),
        (
            "names the variable that carries the real home",
            in_tests,
            format!("#[test]\nfn t() {{ let h = std::env::var(\"{REAL_HOME_NAME}\"); }}"),
            "names the variable of the real home",
        ),
        // a library of one's own
        (
            "makes a library in a folder of the system",
            in_tests,
            "#[test]\nfn t() { fs::create_dir_all(\"/tmp/lib/.arbor\").unwrap(); }".into(),
            "has the path \"/tmp/lib/.arbor\"",
        ),
        (
            "makes a library by a relative path",
            in_tests,
            "#[test]\nfn t() { fs::write(Path::new(\"lib\").join(\".arbor/library.json\"), x); }".into(),
            "makes library files with no",
        ),
        (
            "makes a repository of its own",
            in_src,
            in_test_module("#[test]\nfn t() { make_repository(&somewhere, None); }"),
            "makes library files with no",
        ),
    ];
    let mut wrong = Vec::new();
    for (case, path, source, wanted) in &cases {
        let got = problems(path, source);
        if !got.iter().any(|problem| problem.contains(wanted)) {
            wrong.push(format!("{case}: wanted {wanted:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The forms the app's tests use today, planted: none is a problem.
#[test]
fn the_forms_the_apps_tests_use_today_pass() {
    let in_tests = "app/tests/planted.rs";
    let in_src = "app/src/planted.rs";
    let in_test_module =
        |body: &str| format!("fn code() {{}}\n#[cfg(test)]\nmod tests {{\n{body}\n}}\n");
    let cases: Vec<(&str, &str, String)> = vec![
        (
            "a Core started by the set-up, a library by the helper",
            in_src,
            in_test_module(
                "use crate::api_support::{library, text};\nuse crate::core_support::{make_repository, Running, Setup};\n\
                 fn started() -> (Running, CoreBackend) { let run = Setup::new().start(); let backend = CoreBackend::new(run.core.clone()); (run, backend) }\n\
                 #[test]\nfn t() { let (run, backend) = started(); let root = library(&run, \"lib\"); make_repository(&root, Some(\"me@x.org\")); }",
            ),
        ),
        (
            "a library by the set-up's own way",
            in_tests,
            "#[test]\nfn t() { let run = Setup::new().with_library(\"lib\").start(); }".into(),
        ),
        (
            "a folder of tempfile with library files in it",
            in_src,
            in_test_module(
                "#[test]\nfn t() { let scratch = tempfile::tempdir().unwrap(); fs::create_dir_all(scratch.path().join(\".arbor\")).unwrap(); fs::write(root.join(\".arbor/library.json\"), x).unwrap(); }",
            ),
        ),
        (
            "a root that is only a key",
            in_src,
            in_test_module("fn courses(root: &str) -> QueryKey { QueryKey::Courses { root: root.into() } }\nfn r() { courses(\"/lib\"); }"),
        ),
        (
            "an ignored test that builds the Keychain store",
            in_src,
            in_test_module("#[test]\n#[ignore = \"touches the Keychain\"]\nfn k() { let s = KeychainStore; }"),
        ),
        (
            "the sources of the workspace read by their folder",
            in_tests,
            "#[test]\nfn t() { let root = Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"..\"); let t = Path::new(env!(\"CARGO_TARGET_TMPDIR\")).join(\"x\"); }".into(),
        ),
        (
            "a program started with a scratch HOME, in a file that may say so",
            "app/tests/cli.rs",
            "#[test]\nfn t() { command.env(\"HOME\", home); }".into(),
        ),
        (
            "what the words only say, in a comment and in text",
            in_tests,
            "// Core::start and PythonBridge::new and \"HOME\" and home_dir() are not used\n\
             #[test]\nfn t() { let s = \"Core::start(CoreConfig, AppDirs, KeychainStore, home_dir)\"; }"
                .into(),
        ),
        (
            "the real code of the app starts a Core and the tests do not",
            in_src,
            "fn start() { let core = Core::start(CoreConfig::new(AppDirs::new(id))); let s = KeychainStore; let h = std::env::var(\"HOME\"); }\n#[cfg(not(test))]\nfn more() { KeychainStore; }\n#[cfg(test)]\nmod tests { #[test] fn t() {} }\n"
                .into(),
        ),
        (
            "a mod declaration under cfg(test)",
            in_src,
            "#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod api_support;\nfn start() { Core::start(c); }".into(),
        ),
    ];
    let mut wrong = Vec::new();
    for (case, path, source) in &cases {
        let got = problems(path, source);
        if !got.is_empty() {
            wrong.push(format!("{case}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // the planted bad forms of the other file are bad here, so the good ones above are not good
    // by the scan being blind
    assert!(!problems(in_tests, "#[test]\nfn t() { Core::start(c); }").is_empty());
    assert_eq!(identifier("Core::start"), "Core");
}

#[test]
fn the_scan_finds_test_code_in_a_source_by_its_cfg_test_items_only() {
    let source = "fn a() {}\n#[cfg(test)]\nuse super::*;\nfn b() { PythonBridge; }\n\
                  #[cfg(test)]\nmod tests {\n  fn c() { x(); { y(); } }\n}\nfn d() {}\n\
                  #[cfg(test)]\n#[path = \"p.rs\"]\nmod p;\nfn e() {}\n";
    let code = code_only(source);
    let texts: Vec<&str> = cfg_test_spans(&code)
        .into_iter()
        .map(|span| &source[span])
        .collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(texts[0].starts_with("#[cfg(test)]") && texts[0].ends_with("use super::*;"));
    assert!(texts[1].contains("fn c()") && texts[1].ends_with('}'));
    assert!(texts[2].contains("mod p;") && !texts[2].contains("fn e"));
    // what is outside them is no test code: fn b names the bridge and is not read
    assert!(problems("app/src/x.rs", source).is_empty());
}
