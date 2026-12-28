//! Core's files go where `AppDirs` says, never where `HOME` points. These tests run Core pieces
//! in a child process whose `HOME` is an empty decoy folder, and read the sources for any way
//! to find a home folder.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arbor_core::events::{CoreEvent, EventSink};
use arbor_core::{EventBacklog, Level, LogWriter, SaveSettingsArgs, SettingsStore};

use common::source::{
    code_only, field_values, first_argument, names_path, string_literals, use_paths,
};
use common::{child_root, run_in_child, Scratch};

/// The scenario every parent test below runs in a child: Core's pieces on `AppDirs::rooted`,
/// with `HOME` pointing at the decoy.
#[test]
fn scenario_log_and_events() {
    let Some(root) = child_root() else { return };
    let dirs = rune_core::dirs::AppDirs::rooted(&root, common::APP_ID);
    let log = LogWriter::open(&dirs, Level::Info, common::fixed_clock());
    log.register_secret("sk-decoy-key");
    for n in 0..100 {
        log.log(Level::Info, "scenario", &format!("line {n} sk-decoy-key"));
    }
    let backlog = Arc::new(EventBacklog::new());
    backlog.send(CoreEvent::FilesChanged {
        root: "/lib".into(),
    });
    assert_eq!(backlog.drain().len(), 1);
    println!("scenario alive");
}

#[test]
fn the_log_lands_where_dirs_says_and_the_decoy_home_stays_empty() {
    let scratch = Scratch::new();
    let out = run_in_child("scenario_log_and_events", &scratch, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("scenario alive"));

    let log = common::read(&scratch.log_path());
    assert_eq!(log.lines().count(), 100);
    assert!(!log.contains("sk-decoy-key"));
    assert!(scratch.log_path().starts_with(scratch.root.join("logs")));
    scratch.assert_decoy_empty();
}

/// The scenario for the unopenable log: a file stands where the log folder must be.
#[test]
fn scenario_log_folder_blocked() {
    let Some(root) = child_root() else { return };
    let dirs = rune_core::dirs::AppDirs::rooted(&root, common::APP_ID);
    fs::write(root.join("logs"), "a file, not a folder").unwrap();
    let log = LogWriter::open(&dirs, Level::Info, common::fixed_clock());
    for n in 0..100 {
        log.log(Level::Error, "scenario", &format!("line {n}"));
    }
    let backlog = EventBacklog::new();
    backlog.send(CoreEvent::FilesChanged {
        root: "/lib".into(),
    });
    assert_eq!(backlog.drain().len(), 1);
    println!("scenario alive");
}

#[test]
fn a_log_file_that_cannot_be_opened_leaves_one_stderr_line_and_the_app_runs() {
    let scratch = Scratch::new();
    let out = run_in_child("scenario_log_folder_blocked", &scratch, &[]);
    assert!(
        out.status.success(),
        "the app ran on: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("scenario alive"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let found: Vec<&str> = stderr.lines().collect();
    assert_eq!(found.len(), 1, "exactly one line on stderr: {found:?}");
    assert!(
        found[0].starts_with("arbor: can't use the log file "),
        "{}",
        found[0]
    );
    assert!(found[0].contains("arbor-rune.log"));
    scratch.assert_decoy_empty();
}

/// Settings read and saved through every path that writes a file: the first save, the copy made
/// before it, and the setting aside of a file that can't be read.
#[test]
fn scenario_settings() {
    let Some(root) = child_root() else { return };
    let dirs = rune_core::dirs::AppDirs::rooted(&root, common::APP_ID);
    let log = LogWriter::open(&dirs, Level::Info, common::fixed_clock());
    let store = SettingsStore::new(&dirs, log);
    let save = |model: &str| {
        let loaded = store.current();
        let mut edited = loaded.clone();
        edited.model_id = Some(model.to_string());
        store
            .save(&SaveSettingsArgs { loaded, edited }, |_| {})
            .unwrap();
    };
    assert_eq!(store.get().unwrap().model_id, None);
    save("first");
    save("second");
    assert_eq!(store.get().unwrap().model_id.as_deref(), Some("second"));
    fs::write(store.path(), "{ broken").unwrap();
    assert!(store.get().is_err());
    save("third");
    println!("scenario alive");
}

#[test]
fn the_settings_and_their_copies_land_where_dirs_says_and_the_decoy_home_stays_empty() {
    let scratch = Scratch::new();
    let out = run_in_child("scenario_settings", &scratch, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("scenario alive"));
    // First, so that a file made under the decoy is what gets reported.
    scratch.assert_decoy_empty();

    let folder = scratch.root.join("config").join(common::APP_ID);
    let settings = common::read(&folder.join("settings.json"));
    assert!(settings.contains(r#""model_id": "third""#), "{settings}");
    let before = common::read(&folder.join("settings.json.before-rune"));
    assert!(before.contains(r#""model_id": "first""#), "{before}");
    assert_eq!(common::read(&folder.join("settings.json.bad")), "{ broken");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 3, "no temp file");
}

/// The part of `line` that is code: everything before a `//` that is not inside a string or a
/// character literal. Raw strings (`r"\"`, `br#"…"#`) have no escapes and end at their own mark.
fn code_of(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            in_string = c != '"';
        } else if c == '"' {
            let hashes = out.chars().rev().take_while(|c| *c == '#').count();
            let raw = out[..out.len() - hashes].ends_with('r');
            out.push(c);
            if raw {
                let mark: Vec<char> = format!("\"{}", "#".repeat(hashes)).chars().collect();
                i += 1;
                while i < chars.len() && !chars[i..].starts_with(&mark) {
                    out.push(chars[i]);
                    i += 1;
                }
                out.extend(chars.get(i));
            } else {
                in_string = true;
            }
        } else if c == '\'' && chars.get(i + 1) == Some(&'\\') && chars.get(i + 3) == Some(&'\'') {
            // An escaped character, which may be a quote: '\"'
            out.extend(&chars[i..i + 4]);
            i += 4;
            continue;
        } else if c == '\'' && chars.get(i + 2) == Some(&'\'') && chars.get(i + 1) != Some(&'\\') {
            // 'x', which may be a quote
            out.extend(&chars[i..i + 3]);
            i += 3;
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            break;
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// The one line that may mention Rune. Its folder module is not the only part that finds a home
/// folder (`rune_core::prefs::Prefs::open` does too), so no other line may name the crate:
/// `AppDirs` is then the only way in, and core may take one but never call the type itself.
const THE_IMPORT: &str = "use rune_core::dirs::AppDirs;";
/// The one line that may include a file from outside `src/`: the initialiser, for the unit tests.
const THE_TEST_INCLUDE: &str = "#[path = \"../tests/common/scratch_home.rs\"]";
/// The one line that may spell the name of the variable a home folder is found by. The bridge's
/// test constructor sets it on the worker it starts, to the scratch home; nothing reads it, and
/// the banned forms below include a read of that constant.
const THE_CHILD_HOME: &str = "const CHILD_HOME_VAR: &str = \"HOME\";";

/// What in `source` asks for a home folder, by line, and what reaches Rune by any way but
/// [`THE_IMPORT`]. Comments are skipped. Only single lines are read: a line that
/// continues a string from the line before it isn't handled.
fn home_lookups(source: &str) -> Vec<(usize, String)> {
    // What asks for a home folder without naming Rune.
    const BANNED: [&str; 19] = [
        // Even `rooted` looks up the home folder, and `AppDirs::home` can be passed as a value.
        "AppDirs::",
        "AppDirs>::",
        "AppDirs as",
        // Code from a file this check doesn't read.
        "#[path",
        "include!",
        ".home()",
        ".downloads()",
        "home_dir",
        "getpw",
        "NSHomeDirectory",
        "NSSearchPath",
        "\"HOME\"",
        // The name of the variable that line holds, read instead of set.
        "var(CHILD_HOME_VAR",
        "var_os(CHILD_HOME_VAR",
        "env::vars",
        "$HOME",
        "\"~",
        "/Users/",
        "/home/",
    ];
    source
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let code = code_of(line);
            if code.trim().is_empty() {
                return None;
            }
            if line == THE_TEST_INCLUDE || line == THE_CHILD_HOME {
                return None;
            }
            if line != THE_IMPORT && code.contains("rune_core") {
                return Some((
                    i + 1,
                    format!("rune_core, but the only way in is `{THE_IMPORT}`"),
                ));
            }
            // A new name for the type hides it from the patterns below.
            let renamed = code.contains("AppDirs")
                && ((code.contains("use ") && code.contains(" as ")) || code.contains("type "));
            if renamed {
                return Some((i + 1, "AppDirs under another name".to_string()));
            }
            BANNED
                .iter()
                .find(|b| code.contains(**b))
                .map(|b| (i + 1, b.to_string()))
        })
        .collect()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn core_sources_reach_rune_only_by_the_one_import_and_name_no_way_to_a_home_folder() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() >= 8, "found the sources: {files:?}");
    for file in files {
        let found = home_lookups(&fs::read_to_string(&file).unwrap());
        assert!(
            found.is_empty(),
            "{} asks for a home folder: {found:?}",
            file.display()
        );
    }
}

#[test]
fn the_source_check_flags_each_listed_form_and_passes_ordinary_lines() {
    let bad = [
        "let d = AppDirs::new(\"com.arbor.app\");",
        "let d = AppDirs::from_env(id, |k| std::env::var_os(k));",
        "let h = dirs.home().unwrap();",
        "let h = std::env::home_dir();",
        "let h = std::env::var(\"HOME\");",
        "const OTHER_VAR: &str = \"HOME\";",
        "    const CHILD_HOME_VAR: &str = \"HOME\";",
        "const CHILD_HOME_VAR: &str = \"HOME\"; // set",
        "let h = std::env::var_os(CHILD_HOME_VAR);",
        "let h = std::env::var(CHILD_HOME_VAR);",
        "for (k, v) in std::env::vars() {}",
        "Command::new(\"ls\").arg(\"$HOME\");",
        "    foo();\n    let h = x.home();",
        "let remote = \"https://example.com\"; let d = AppDirs::new(\"com.arbor.app\");",
        "use rune_core::dirs::AppDirs as Dirs;",
        "use rune_core::dirs::{AppDirs as Dirs, other};",
        "let d = dirs.downloads();",
        "Command::new(\"ls\").arg(\"~/Library\");",
        "let p = \"/Users/someone/Library/Logs\";",
        "let p = \"/home/someone/.config\";",
        "let c = '\"'; let d = AppDirs::new(id);",
        "let pw = unsafe { libc::getpwuid(libc::getuid()) };",
        "let h = unsafe { NSHomeDirectory() };",
        "let l = NSSearchPathForDirectoriesInDomains(a, b, c);",
        // Rune, by any way but the one import line.
        "use rune_core::prefs::Prefs;",
        "let p = rune_core::prefs::Prefs::open(APP_ID);",
        "use rune_core::notify::Thing;",
        "use rune_core;",
        "use rune_core::dirs::{home, AppDirs};",
        "use rune_core::dirs as d;",
        "use rune_core::dirs::*;",
        "use rune_core::dirs::home;",
        "use rune_core::dirs::{self, AppDirs};",
        "use rune_core::{dirs, other};",
        "use rune_core::*;",
        "extern crate rune_core as rc;",
        "let d = rune_core::dirs::AppDirs::rooted(&root, id);",
        "    use rune_core::dirs::AppDirs;",
        "use rune_core::dirs::AppDirs; // the one import",
        "use rune_core::dirs::AppDirs;\nuse rune_core::dirs::home;",
        "type Dirs = AppDirs;",
        "let d = <AppDirs>::new(id);",
        "dirs.and_then(AppDirs::home)",
        "dirs.map(AppDirs::downloads)",
        "let d = AppDirs::rooted(&root, id);",
        "#[path = \"../extra.rs\"]",
        "include!(\"../extra.rs\");",
        "let d = <AppDirs as Make>::new(id);",
        // A quote or a backslash that must not hide the rest of the line.
        r#"let c = '\"'; let u = "https://x"; let d = AppDirs::new(id);"#,
        r##"let u = br"\"; let v = "https://x"; let d = AppDirs::new(id);"##,
        r##"let u = r#"a " b"#; let v = "https://x"; let d = AppDirs::new(id);"##,
    ];
    for sample in bad {
        assert!(!home_lookups(sample).is_empty(), "missed: {sample}");
    }
    let fine = [
        "// never call .home() or AppDirs::new here",
        "let logs = dirs.logs().join(\"arbor-rune.log\");",
        "let data = config.dirs.data();",
        "/// The user's home folder is not used.",
        "let hometown = 1;",
        "let url = \"https://example.com\"; // AppDirs::new is banned here",
        "let ok = \"a // b\"; let x = '\"'; // .home()",
        "use rune_core::dirs::AppDirs;",
        "const CHILD_HOME_VAR: &str = \"HOME\";",
        "let env = vec![(OsString::from(CHILD_HOME_VAR), home.into_os_string())];",
        "use rune_core::dirs::AppDirs;\nuse crate::clock::Clock;",
        "let as_text = \"has as in it\";",
        r##"let u = r#"a " b"#; // AppDirs::new"##,
        r#"let c = '\"'; // AppDirs::new"#,
        "// use rune_core::dirs::{home, AppDirs};",
    ];
    for sample in fine {
        assert!(home_lookups(sample).is_empty(), "flagged: {sample}");
    }
    assert_eq!(
        home_lookups("a\nb\nlet h = x.home();").first().map(|f| f.0),
        Some(3)
    );
}

/// Why a `Cargo.toml` would let a test target start without the scratch home. The doc tests run
/// by `cargo test` are built from the library, and they would start with the real `HOME`, so the
/// library says it has none; and a `[[test]]`, `[[bench]]`, `[[example]]` or `[[bin]]` target is
/// a way to run code that can sit outside the files this module checks, so none may be named.
fn manifest_problems(manifest: &str) -> Vec<String> {
    let mut section = String::new();
    let mut doctest_off = false;
    let mut problems = Vec::new();
    for line in manifest.lines() {
        let line: String = line
            .split('#')
            .next()
            .unwrap_or("")
            .chars()
            // A key may be quoted: `[["test"]]` is `[[test]]`.
            .filter(|c| !c.is_whitespace() && !['"', '\''].contains(c))
            .collect();
        if line.starts_with('[') {
            section = line.clone();
            if ["[[test]]", "[[bench]]", "[[example]]", "[[bin]]"].contains(&line.as_str()) {
                problems.push(format!("Cargo.toml names a {line} target"));
            }
        } else if section == "[lib]" && line == "doctest=false" {
            doctest_off = true;
        } else if let Some(key) = ["bin", "test", "bench", "example"]
            .iter()
            .find(|key| section.is_empty() && line.starts_with(&format!("{key}=")))
        {
            problems.push(format!("Cargo.toml names {key} targets"));
        } else if section == "[package]" && line.starts_with("build=") && line != "build=false" {
            problems.push("Cargo.toml names a build script".to_string());
        }
    }
    if !doctest_off {
        problems.push("[lib] doesn't say `doctest = false`".to_string());
    }
    problems
}

/// Folders under `tests/` that cargo would build as a test target of their own (`main.rs` in
/// them) and that this module would not read.
fn test_dir_problems(tests: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in fs::read_dir(tests).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && path.join("main.rs").exists() {
            problems.push(format!(
                "{} is a test target",
                path.join("main.rs").display()
            ));
        }
    }
    problems
}

/// Places in a crate that cargo builds as a program without being told: a build, a test or
/// `cargo bench` could run it, and it would have the real `HOME`.
fn program_problems(krate: &Path) -> Vec<String> {
    ["src/main.rs", "src/bin", "benches", "examples", "build.rs"]
        .into_iter()
        .filter(|place| krate.join(place).exists())
        .map(|place| format!("{place} is built as a program of its own"))
        .collect()
}

#[test]
fn doc_tests_and_other_targets_that_could_start_with_the_real_home_are_refused() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert_eq!(manifest_problems(&manifest), Vec::<String>::new());
    assert_eq!(test_dir_problems(&root.join("tests")), Vec::<String>::new());
    assert_eq!(program_problems(root), Vec::<String>::new());
}

#[test]
fn the_target_check_refuses_every_form_that_would_run_with_the_real_home() {
    let good = "[package]\nname = \"x\"\n\n[lib]\ndoctest = false\n\n[dependencies]\n";
    assert!(manifest_problems(good).is_empty());
    assert!(manifest_problems("[lib]\ndoctest=false # none\n").is_empty());
    assert!(manifest_problems("[lib]\n  doctest  =  false\n").is_empty());
    let bad = [
        "[package]\nname = \"x\"\n",
        "[lib]\n",
        "[lib]\ndoctest = true\n",
        "[lib]\n# doctest = false\n",
        "[package]\ndoctest = false\n",
        "[lib]\ndoctest = false\n[[test]]\nname = \"t\"\npath = \"x.rs\"\n",
        "[lib]\ndoctest = false\n[[bench]]\nname = \"b\"\n",
        "[lib]\ndoctest = false\n[[example]]\nname = \"e\"\n",
        "[lib]\ndoctest = false\n[[bin]]\nname = \"b\"\npath = \"b.rs\"\n",
        "[lib]\ndoctest = false\n[[ test ]]\n",
        "bin = [{ name = \"x\", path = \"tools/x.rs\" }]\n[lib]\ndoctest = false\n",
        "[lib]\ndoctest = false\n[[\"test\"]]\nname = \"x\"\n",
        "[package]\n\"build\" = \"tools/b.rs\"\n[lib]\ndoctest = false\n",
        "[package]\nbuild = \"tools/build.rs\"\n[lib]\ndoctest = false\n",
        "[lib]\ndoctest = false\n[dependencies]\n[lib2]\n[[test]]\n",
        "[package]\n[lib2]\ndoctest = false\n",
    ];
    for manifest in bad {
        assert!(
            !manifest_problems(manifest).is_empty(),
            "passed: {manifest}"
        );
    }
    let scratch = Scratch::new();
    let tests = scratch.root.join("tests");
    fs::create_dir_all(tests.join("common")).unwrap();
    fs::write(tests.join("common/mod.rs"), "").unwrap();
    fs::create_dir_all(tests.join("data")).unwrap();
    assert!(test_dir_problems(&tests).is_empty());
    fs::create_dir_all(tests.join("suite")).unwrap();
    fs::write(tests.join("suite/main.rs"), "").unwrap();
    assert_eq!(test_dir_problems(&tests).len(), 1);

    assert!(program_problems(&scratch.root).is_empty());
    for (n, place) in ["src/bin", "benches", "examples"].iter().enumerate() {
        fs::create_dir_all(scratch.root.join(place)).unwrap();
        assert_eq!(program_problems(&scratch.root).len(), n + 1, "{place}");
    }
    fs::write(scratch.root.join("src/main.rs"), "").unwrap();
    fs::write(scratch.root.join("build.rs"), "").unwrap();
    assert_eq!(program_problems(&scratch.root).len(), 5);
}

/// `HOME` is not the only way to the owner's files: `XDG_CONFIG_HOME` moves git's and a CLI's
/// settings, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` their own, and `SSH_AUTH_SOCK` leads to the
/// owner's keys. A test binary drops everything but a short list before a test runs, so nothing
/// it starts inherits them.
#[test]
fn variables_that_lead_past_the_scratch_home_are_gone_before_any_test_runs() {
    let scratch = Scratch::new();
    let check = "common::scratch_home::only_harmless_variables_are_left";
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("the test binary"));
    cmd.args([check, "--exact", "--nocapture"])
        .env_remove(common::CHILD_ROOT_ENV);
    let names = [
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_DIR",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GROK_HOME",
        "XAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "RUNE_DIRS_ROOT",
        "ARBOR_ANYTHING",
        "SSH_AUTH_SOCK",
        "GITHUB_TOKEN",
        "GEMINI_API_KEY",
        "CARGO_REGISTRY_TOKEN",
        "ZDOTDIR",
        "GNUPGHOME",
        "CFFIXED_USER_HOME",
        "AI_AGENT",
        "A_NAME_NOBODY_THOUGHT_OF",
    ];
    for name in names {
        cmd.env(name, scratch.decoy_home.join(name));
    }
    let out = cmd.output().expect("the child process starts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    // Read from what the child has, not from the list it checks itself against.
    let kept: Vec<_> = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("kept: "))
        .collect();
    assert!(kept.contains(&"HOME"), "the check ran: {stdout}");
    for name in names {
        assert!(!kept.contains(&name), "{name} is still set");
    }
}

/// A test file that doesn't include `common` would run with the owner's real `HOME`: the
/// initialiser that swaps it lives in `common`, and in `src/lib.rs` for the unit tests.
#[test]
fn every_test_binary_includes_the_scratch_home_initialiser() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seen = 0;
    for entry in fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            seen += 1;
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                source.lines().any(|l| l.trim() == "mod common;"),
                "{} has no `mod common;`, so it would run with the real HOME",
                path.display()
            );
        }
    }
    assert!(seen >= 5, "found the test files");
    let common = fs::read_to_string(root.join("tests/common/mod.rs")).unwrap();
    assert!(
        common.lines().any(|l| l.trim() == "pub mod scratch_home;"),
        "common doesn't include the initialiser"
    );
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(
        lib.contains(&format!(
            "\n#[cfg(test)]\n{THE_TEST_INCLUDE}\nmod scratch_home;\n"
        )),
        "the unit tests don't include the initialiser"
    );
}

/// A test binary that can't make its scratch home stops at once, before any test runs; it never
/// goes on with the real one.
#[test]
fn a_test_binary_that_cannot_make_its_scratch_home_stops_instead_of_using_the_real_one() {
    let scratch = Scratch::new();
    let out = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .arg("--list")
        .env("TMPDIR", scratch.root.join("no-such-folder"))
        .env_remove(common::CHILD_ROOT_ENV)
        .output()
        .expect("the child process starts");
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refusing to run with the real home"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "no test was listed or run: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A relative `TMPDIR` would make a relative scratch `HOME`, which means a different folder
/// after any `cd`; the binary stops at once, as it does when the folder can't be made.
#[test]
fn a_relative_temp_folder_stops_the_test_binary_instead_of_giving_a_relative_home() {
    let scratch = Scratch::new();
    fs::create_dir_all(scratch.root.join("tmp")).unwrap();
    let out = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .arg("--list")
        .current_dir(&scratch.root)
        .env("TMPDIR", "tmp")
        .env_remove(common::CHILD_ROOT_ENV)
        .output()
        .expect("the child process starts");
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refusing to run with the real home"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "no test was listed or run: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        fs::read_dir(scratch.root.join("tmp"))
            .unwrap()
            .next()
            .is_none(),
        "nothing was made in the relative folder"
    );
}

// --- the owner's grades and the job files have one place each --------------------------------------------

/// The file the pending grades are kept in is named only by the module that keeps them.
const PENDING_FILE_NAME: &str = "rune-pending-writes.json";

/// The one way the store is opened: in the settings folder `AppDirs` gives (`folder`), under the
/// module's own file name.
const THE_STORE_PATH: &str = "folder.join(pending_writes::FILE)";

/// Why `source`, the source of the crate called `name` (relative to `src/`), could put the pending
/// grades or the runner's job files anywhere but where `AppDirs` says: it names the file's name
/// outside the module that owns it, opens the store at any path but [`THE_STORE_PATH`], or gives
/// the runner a `files` folder that is not under the cache folder `AppDirs` gives (`dirs.cache()`).
fn grade_and_job_file_problems(name: &str, source: &str) -> Vec<String> {
    let code = code_only(source);
    let squeezed: String = code.split_whitespace().collect();
    let mut problems = Vec::new();
    if name != "pending_writes.rs"
        && string_literals(source)
            .iter()
            .any(|literal| literal.contains(PENDING_FILE_NAME))
    {
        problems.push(format!(
            "{PENDING_FILE_NAME} is named outside pending_writes.rs"
        ));
    }
    for (at, _) in squeezed.match_indices("PendingWrites::open(") {
        let path = first_argument(&squeezed, at + "PendingWrites::open(".len());
        if path != THE_STORE_PATH {
            problems.push(format!(
                "the store is opened at `{path}`, not at `{THE_STORE_PATH}`"
            ));
        }
    }
    for files in field_values(&code, "RunnerConfig", "files") {
        if !files.starts_with("dirs.cache()") {
            problems.push(format!(
                "the job files are put at `{files}`, not under `dirs.cache()`"
            ));
        }
    }
    problems
}

#[test]
fn the_pending_grades_and_the_job_files_are_put_only_where_dirs_says() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let (mut opened, mut configured) = (0, 0);
    for file in files {
        let name = file.strip_prefix(&src).unwrap().display().to_string();
        let source = fs::read_to_string(&file).unwrap();
        let code = code_only(&source);
        opened += code.matches("PendingWrites::open(").count();
        configured += field_values(&code, "RunnerConfig", "files").len();
        assert_eq!(
            grade_and_job_file_problems(&name, &source),
            Vec::<String>::new(),
            "{name}"
        );
    }
    // The scan reads the code that opens each, so one that stopped being read is noticed.
    assert_eq!((opened, configured), (1, 1));
}

#[test]
fn the_grade_and_job_file_check_refuses_every_other_place_and_passes_the_one_dirs_gives() {
    let wrong = [
        (
            "is opened at",
            "let s = PendingWrites::open(PathBuf::from(\"/tmp/p.json\"), log);",
        ),
        (
            "is opened at",
            "let s = PendingWrites::open(dirs.home().join(pending_writes::FILE), log);",
        ),
        (
            "is opened at",
            "let s = PendingWrites::open(folder.join(\"other.json\"), log.clone());",
        ),
        (
            "job files are put at",
            "let c = RunnerConfig { hub, files: std::env::temp_dir().join(\"jobs\"), lines };",
        ),
        (
            "job files are put at",
            "let c = RunnerConfig { hub, files: dirs.data().join(\"jobs\"), lines };",
        ),
        (
            "is named outside pending_writes.rs",
            "let path = folder.join(\"rune-pending-writes.json\");",
        ),
    ];
    for (reason, sample) in wrong {
        let problems = grade_and_job_file_problems("backend/mod.rs", sample);
        assert!(
            problems.iter().any(|p| p.contains(reason)),
            "missed {reason:?} in {sample}: {problems:?}"
        );
    }
    let right =
        "let pending = PendingWrites::open(folder.join(pending_writes::FILE), log.clone());\n\
                 let c = RunnerConfig { hub, files: dirs.cache().join(\"job-files\"), lines };";
    assert_eq!(
        grade_and_job_file_problems("backend/mod.rs", right),
        Vec::<String>::new()
    );
    // The module that owns the name may write it, and a comment or a doc may mention it.
    assert_eq!(
        grade_and_job_file_problems(
            "pending_writes.rs",
            "pub const FILE: &str = \"rune-pending-writes.json\";"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        grade_and_job_file_problems(
            "log.rs",
            "// PendingWrites::open(x, log) and rune-pending-writes.json"
        ),
        Vec::<String>::new()
    );
}

// --- the api reaches the owner's files, keys and programs only through Core --------------------------

/// What a source of the api names that would reach the owner's settings, keys or programs by a way
/// other than the `Core` it is given: a folder of the app (`AppDirs`), the Keychain, or a program
/// started with the standard library instead of the fleet (where a stop and a quit reach it).
fn api_source_problems(source: &str) -> Vec<String> {
    let code = code_only(source);
    let squeezed: String = code.split_whitespace().collect();
    let mut problems = Vec::new();
    for word in ["AppDirs", "KeychainStore", "keyring"] {
        if code
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| w == word)
        {
            problems.push(format!("names {word}"));
        }
    }
    // A way to a program or to the system's calls, written out or as an item of any `use`: whole
    // (`use std::process::Command;`), in a group (`use std::{fs, process::Command};`), nested,
    // renamed (`use std::process as p;`) or reached through `std` itself (`use std as s;`,
    // `use std::*;`, `extern crate std as s;`).
    for path in ["std::process", "tokio::process", "libc"] {
        if names_path(&code, path) {
            problems.push(format!("names {path}"));
        }
    }
    for form in ["SettingsStore::new(", "externcrate"] {
        if squeezed.contains(form) {
            problems.push(format!("names {form}"));
        }
    }
    for path in use_paths(&code) {
        if matches!(path.as_str(), "std" | "std::*" | "tokio" | "tokio::*") {
            problems.push(format!("names {path}, which reaches std::process"));
        }
    }
    problems
}

#[test]
fn the_api_sources_name_no_way_to_the_owners_settings_keys_or_programs_but_core() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("api");
    let mut files = Vec::new();
    rust_files(&folder, &mut files);
    assert!(files.len() >= 7, "found the sources of the api: {files:?}");
    for file in files {
        let found = api_source_problems(&fs::read_to_string(&file).unwrap());
        assert!(found.is_empty(), "{}: {found:?}", file.display());
    }
}

#[test]
fn the_api_source_check_flags_the_owners_settings_keys_and_programs_and_passes_core() {
    for (what, sample) in [
        (
            "AppDirs",
            "let dirs = AppDirs::new(ID); let s = fs::read(dirs.config().join(\"settings.json\"));",
        ),
        ("KeychainStore", "let store = KeychainStore::new();"),
        (
            "keyring",
            "let entry = keyring::Entry::new(service, account);",
        ),
        (
            "std::process",
            "std::process::Command::new(program).spawn()",
        ),
        // Every way to write the import.
        ("std::process", "use std::process::Command;"),
        ("std::process", "use std::{fs, process::Command};"),
        ("std::process", "use std::{process::Command, fs};"),
        ("std::process", "use std::{fs, process};"),
        (
            "std::process",
            "use std::{\n    fs,\n    process::Command,\n};",
        ),
        (
            "std::process",
            "use std::{io::{self, Read}, process::{Command, Stdio}};",
        ),
        (
            "std::process",
            "use std::{fs::{self, File}, {process::Command}};",
        ),
        ("std::process", "use std::process as p;"),
        ("std::process", "pub use std::process::Child;"),
        ("std::process", "pub(crate) use ::std::process::Command;"),
        ("std::process", "fn f() { use std::process::exit; exit(1) }"),
        ("std::process", "let c = ::std::process::Command::new(p);"),
        ("tokio::process", "use tokio::{fs, process::Command};"),
        ("tokio::process", "use tokio::process::Command;"),
        ("libc", "use libc::{kill, SIGKILL};"),
        ("libc", "use libc as c;"),
        ("libc", "let r = libc::kill(pid, 9);"),
        (
            "std, which reaches",
            "use std as s;\nlet c = s::process::Command::new(p);",
        ),
        ("std, which reaches", "use std::{self as s, fs};"),
        (
            "std::*, which reaches",
            "use std::*;\nlet c = process::Command::new(p);",
        ),
        ("externcrate", "extern crate std as s;"),
        (
            "SettingsStore::new(",
            "let store = SettingsStore::new(&dirs, log);",
        ),
    ] {
        let found = api_source_problems(sample);
        assert!(
            found.iter().any(|p| p.contains(what)),
            "missed {what:?}: {found:?}"
        );
    }
    assert_eq!(
        api_source_problems(
            "let settings = core.settings()?;\nsecrets::set_provider_secret(core.secrets().as_ref(), core.log(), id, key)?;\nCommand::new(program).run(fleet)"
        ),
        Vec::<String>::new()
    );
    // A word in a comment or a string opens nothing, and a longer name is not the word.
    assert_eq!(
        api_source_problems("// AppDirs\nlet t = \"keyring\"; let a = AppDirsList::new();"),
        Vec::<String>::new()
    );
    // Core's own process module, and the parts of std that start nothing, are fine in any shape.
    for fine in [
        "use crate::process::{self, End, Fleet, RunOptions};",
        "use std::{fs, path::{Path, PathBuf}, time::Duration};",
        "use std::ffi::OsString;\nlet c = process::Command::new(p);",
        "// use std::process::Command;\nlet t = \"std::process\";",
        "use std::{fs, processes::Command};",
    ] {
        assert_eq!(api_source_problems(fine), Vec::<String>::new(), "{fine}");
    }
}
