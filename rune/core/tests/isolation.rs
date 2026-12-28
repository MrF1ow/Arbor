//! A test must never reach the owner's real settings, Keychain or provider accounts. Most of that
//! is kept by other tests, which this file points to rather than repeats:
//!
//! * `real_home.rs` reads every source of `arbor-core` for a way to a home folder, makes every
//!   test binary start with a scratch `HOME` (and drop the variables that lead past it), and
//!   refuses doc tests and extra targets that would start without one.
//! * `app/tests/keychain.rs` reads every source and manifest of the workspace for the crate that
//!   reaches the Keychain (`arbor-core` has no such dependency) and checks that its one entry
//!   point panics in a test build.
//!
//! What this file adds beyond those: no way to the real folders in a test
//! file, the bridge built only through `PythonBridge::for_test`, a test that starts a `Core` doing
//! it on scratch folders with that bridge and the keys in memory, a test that builds the Keychain
//! store ignored, the one variable that carries the real home named only where it is read, and
//! one real `list_providers` call that is shown to reach only the stand-in CLIs.
//!
//! The scans read code only (comments and the insides of strings are blanked), so a sample of
//! a bad form in a string, as the tables below have, is not itself a finding.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::python::{Links, PythonBridge};
use arbor_core::{Level, LogWriter, MemorySecretStore, Settings};
use common::real::Home;
use common::source::{
    code_only, field_values, first_argument, identifier, names_a_core_start, names_path,
    statement_before, word_positions, workspace_sources,
};
use serde_json::Value;

// --- what a file may name -----------------------------------------------------------------------

/// Ways to a real folder that a test file or any file of `arbor-core` names: an `AppDirs` that
/// is not the one that takes a folder (`rooted`), the type under another name, or the lookups a
/// home folder is found with.
fn real_folder_problems(code: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for at in word_positions(code, "AppDirs") {
        let after = code[at + "AppDirs".len()..].trim_start();
        let before = statement_before(code, at);
        if let Some(rest) = after.strip_prefix("::") {
            let name = identifier(rest.trim_start());
            if name != "rooted" {
                problems.push(format!("AppDirs::{name}"));
            }
        } else if after.starts_with('>') {
            problems.push("AppDirs in a qualified path".to_string());
        } else if after.starts_with("as ")
            || after.starts_with("as\n")
            || (before.contains("type ") && before.trim_end().ends_with('='))
        {
            problems.push("AppDirs under another name".to_string());
        }
    }
    for lookup in ["home_dir", "downloads", "getpwuid", "NSHomeDirectory"] {
        if !word_positions(code, lookup).is_empty() {
            problems.push(lookup.to_string());
        }
    }
    problems
}

/// How the Python bridge may be named in a test: through `for_test`, or as a type.
fn bridge_problems(code: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for at in word_positions(code, "PythonBridge") {
        let before = statement_before(code, at);
        let after = code[at + "PythonBridge".len()..].trim_start();
        if before.trim_start().starts_with("use ") || before.trim_start().starts_with("pub use ") {
            // Naming the type is fine; naming it under another name hides it from this check.
            if after.starts_with("as ") {
                problems.push("PythonBridge imported under another name".to_string());
            }
            continue;
        }
        // `type Bridge = PythonBridge;`, with or without the path before the name.
        let head = before.trim_end_matches(|c: char| {
            c.is_alphanumeric() || c == '_' || c == ':' || c.is_whitespace()
        });
        if before.contains("type ") && head.ends_with('=') {
            problems.push("PythonBridge under another name by a type alias".to_string());
        }
        if let Some(rest) = after.strip_prefix("::") {
            let name = identifier(rest.trim_start());
            if name != "for_test" {
                problems.push(format!("PythonBridge::{name}"));
            }
        } else if after.starts_with('>') || after.starts_with("as ") {
            problems.push("PythonBridge in a qualified path or under another name".to_string());
        }
    }
    problems
}

/// Each `#[test]` function of `code`: its name, whether it is `#[ignore]`d, and its text from the
/// attributes to the closing brace.
fn test_functions(code: &str) -> Vec<(String, bool, std::ops::Range<usize>)> {
    let mut found = Vec::new();
    for at in code.match_indices("#[test]").map(|(at, _)| at) {
        let Some(fn_at) = code[at..].find("fn ").map(|n| at + n) else {
            continue;
        };
        let name = identifier(code[fn_at + 3..].trim_start()).to_string();
        let attributes = &code[at..fn_at];
        let Some(open) = code[fn_at..].find('{').map(|n| fn_at + n) else {
            continue;
        };
        let mut depth = 0usize;
        let mut end = code.len();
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
        found.push((name, attributes.contains("#[ignore"), at..end));
    }
    found
}

/// Where the store that reaches the Keychain is named outside an `#[ignore]`d test. In a file of
/// `tests/` any mention counts; elsewhere only a mention inside a test function does.
fn keychain_store_problems(path: &str, code: &str) -> Vec<String> {
    let tests = test_functions(code);
    let in_tests_folder = path.contains("/tests/");
    word_positions(code, "KeychainStore")
        .into_iter()
        .filter_map(|at| {
            let inside = tests.iter().find(|(_, _, span)| span.contains(&at));
            match inside {
                Some((_, true, _)) => None,
                Some((name, false, _)) => Some(format!("{name} builds KeychainStore, not ignored")),
                None if in_tests_folder => {
                    Some("KeychainStore named outside an ignored test".into())
                }
                None => None,
            }
        })
        .collect()
}

/// A manifest that names the crate that reaches the Keychain, however it is spelled.
fn keychain_dependency_problems(manifest: &str) -> Vec<String> {
    manifest
        .lines()
        .map(|line| line.split('#').next().unwrap_or(""))
        .filter(|line| {
            ["keyring", "security-framework"]
                .iter()
                .any(|name| line.contains(name))
        })
        .map(|line| line.trim().to_string())
        .collect()
}

/// The variable that carries the real home to the one place that needs it.
const REAL_HOME_VAR: &str = "ARBOR_TEST_REAL_HOME";
/// Files that may name it: the initialiser that sets it, the bridge's test constructor that
/// reads it, and this file, whose samples spell it.
const MAY_NAME_THE_REAL_HOME: [&str; 3] = [
    "core/tests/common/scratch_home.rs",
    "core/src/python/mod.rs",
    "core/tests/isolation.rs",
];

fn names_the_real_home(path: &str, source: &str) -> bool {
    source.contains(REAL_HOME_VAR) && !MAY_NAME_THE_REAL_HOME.contains(&path)
}

/// The files each rule reads. `core` is read whole; the app and the tools only in their tests,
/// since their programs use the real folders on purpose.
fn is_test_code(path: &str) -> bool {
    path.starts_with("core/") || path.contains("/tests/")
}

#[test]
fn no_file_of_core_or_a_test_names_a_way_to_a_real_folder() {
    let sources = workspace_sources();
    assert!(sources.len() > 30, "found the sources");
    let mut found = Vec::new();
    for (path, source) in sources.iter().filter(|(p, _)| is_test_code(p)) {
        for problem in real_folder_problems(&code_only(source)) {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn the_real_folder_check_flags_each_listed_form_and_passes_ordinary_lines() {
    let bad = [
        "let d = AppDirs::new(\"x\");",
        "let d = AppDirs::from_env(id, f);",
        "let d = AppDirs :: new(id);",
        "let d = AppDirs::\n    new(id);",
        "let d = rune_core::dirs::AppDirs::new(id);",
        "let d = <AppDirs>::new(id);",
        "let d = <AppDirs as Make>::new(id);",
        "use rune_core::dirs::AppDirs as Dirs;",
        "type Dirs = AppDirs;",
        "xs.map(AppDirs::from_env)",
        "let h = std::env::home_dir();",
        "let d = dirs.downloads();",
        "let pw = unsafe { libc::getpwuid(0) };",
        "let h = NSHomeDirectory();",
    ];
    for sample in bad {
        assert!(
            !real_folder_problems(&code_only(sample)).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        "let d = AppDirs::rooted(&root, id);",
        "let d = rune_core::dirs::AppDirs::rooted(&root, id);",
        "use rune_core::dirs::AppDirs;",
        "fn dirs(&self) -> AppDirs { AppDirs::rooted(&self.root, APP_ID) }",
        "// AppDirs::new is not used here",
        "let s = \"AppDirs::new\";",
        "let downloads_total = 3;",
        "let dirs: AppDirs = x;",
    ];
    for sample in fine {
        assert_eq!(
            real_folder_problems(&code_only(sample)),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

#[test]
fn no_test_builds_the_python_bridge_except_through_for_test() {
    let sources = workspace_sources();
    let mut found = Vec::new();
    // Core's own sources outside the bridge's module are read too: a unit test there is a test.
    for (path, source) in sources.iter().filter(|(p, _)| {
        p.contains("/tests/") || (p.starts_with("core/src/") && !p.starts_with("core/src/python/"))
    }) {
        for problem in bridge_problems(&code_only(source)) {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn the_bridge_check_flags_each_other_way_to_build_one_and_passes_for_test_and_the_type() {
    let bad = [
        "let b = PythonBridge::new();",
        "let b = PythonBridge::default();",
        "let b = PythonBridge :: new();",
        "let b = <PythonBridge as Default>::default();",
        "let b = <PythonBridge>::new();",
        "use arbor_core::PythonBridge as Bridge;\nlet b = Bridge::new();\nlet c = PythonBridge::new();",
        "let b = arbor_core::PythonBridge::new();",
        "let b = arbor_core::python::PythonBridge::default();",
        "let b = PythonBridge::build(c);",
        "use arbor_core::PythonBridge as Bridge;",
        "use arbor_core::python::{Links, PythonBridge as Bridge};",
        "pub use arbor_core::PythonBridge as Bridge;",
        "type Bridge = PythonBridge;",
        "type Bridge = arbor_core::PythonBridge;",
    ];
    for sample in bad {
        assert!(
            !bridge_problems(&code_only(sample)).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        "let b = PythonBridge::for_test(&home);",
        "let b = arbor_core::PythonBridge::for_test(&home).without_serve();",
        "use arbor_core::{ApiError, PythonBridge};",
        "use arbor_core::python::{Links, PythonBridge};",
        "fn world(home: &Path) -> PythonBridge { todo!() }",
        "fn use_it(bridge: &PythonBridge) {}",
        "// PythonBridge::new() is for the app",
        "let s = \"PythonBridge::new()\";",
        "type Made = Result<PythonBridge, ApiError>;",
    ];
    for sample in fine {
        assert_eq!(
            bridge_problems(&code_only(sample)),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

/// Whether `source` runs the job runner without a bridge from `for_test`: it names `JobRunner`
/// and does not name `PythonBridge::for_test` (a runner is given its bridge, and a bridge made
/// any other way would start the real worker with the owner's tools).
fn runner_without_a_test_bridge(source: &str) -> bool {
    let code = code_only(source);
    let squeezed: String = code.split_whitespace().collect();
    !word_positions(&code, "JobRunner").is_empty() && !squeezed.contains("PythonBridge::for_test")
}

#[test]
fn every_test_that_runs_the_job_runner_makes_its_bridge_with_for_test() {
    let mut runs_it = Vec::new();
    let mut found = Vec::new();
    for (path, source) in workspace_sources() {
        if !path.contains("/tests/") || path.contains("/tests/common/") {
            continue;
        }
        if word_positions(&code_only(&source), "JobRunner").is_empty() {
            continue;
        }
        runs_it.push(path.clone());
        if runner_without_a_test_bridge(&source) {
            found.push(path);
        }
    }
    assert_eq!(found, Vec::<String>::new());
    // The scan reads the tests of the runner, so one that stopped being read is noticed.
    for expected in ["core/tests/job_runner.rs", "core/tests/job_runner_real.rs"] {
        assert!(
            runs_it.iter().any(|path| path == expected),
            "the scan does not read {expected}: {runs_it:?}"
        );
    }
}

#[test]
fn the_runner_check_flags_a_test_that_runs_it_with_a_bridge_made_any_other_way() {
    let bypass = [
        "let bridge = PythonBridge::new();\nlet runner = JobRunner::new(RunnerConfig { bridge, ..c });",
        "let runner = JobRunner::new(RunnerConfig { bridge: PythonBridge::default(), ..c });",
        "fn make(bridge: PythonBridge) -> JobRunner { JobRunner::new(config(bridge)) }",
    ];
    for sample in bypass {
        assert!(runner_without_a_test_bridge(sample), "missed: {sample}");
    }
    assert!(!runner_without_a_test_bridge(
        "let bridge = PythonBridge::for_test(&home).without_serve();\nlet runner = JobRunner::new(config(bridge));"
    ));
    assert!(!runner_without_a_test_bridge(
        "let x = 1; // JobRunner is not used"
    ));
}

/// Whether the type of a value can be made with `Default::default()`: the inherent method of
/// `Probe` is the one that is called when `T: Default`, the trait's when it is not.
struct Probe<T>(std::marker::PhantomData<T>);

fn probe<T>(_value: &T) -> Probe<T> {
    Probe(std::marker::PhantomData)
}

trait WithoutDefault {
    fn has_default(&self) -> bool {
        false
    }
}

impl<T> WithoutDefault for Probe<T> {}

impl<T: Default> Probe<T> {
    fn has_default(&self) -> bool {
        true
    }
}

/// A test could otherwise make a bridge that asks the login shell, and so finds the owner's own
/// tools, with `Default::default()`, in a place no scan of the name `PythonBridge` would see.
#[test]
fn the_python_bridge_cannot_be_made_with_default() {
    assert!(probe(&String::new()).has_default());
    // No process starts: a bridge only holds its settings until it is used.
    let bridge = PythonBridge::for_test("/nonexistent-folder-of-a-test");
    assert!(!probe(&bridge).has_default());
}

#[test]
fn a_test_that_builds_the_keychain_store_is_ignored() {
    let sources = workspace_sources();
    let mut found = Vec::new();
    for (path, source) in &sources {
        for problem in keychain_store_problems(path, &code_only(source)) {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn the_keychain_store_check_flags_a_test_that_is_not_ignored_and_passes_the_rest() {
    let bad = [
        ("app/tests/x.rs", "#[test]\nfn t() { let s = KeychainStore; }"),
        ("app/tests/x.rs", "#[test]\n#[should_panic]\nfn t() { KeychainStore.get(a); }"),
        ("app/tests/x.rs", "fn helper() -> KeychainStore { KeychainStore }"),
        ("app/tests/x.rs", "use crate::KeychainStore;\n#[test]\n#[ignore]\nfn a() {}\n#[test]\nfn b() { KeychainStore; }"),
        ("app/src/x.rs", "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { let s = KeychainStore; }\n}"),
        ("app/tests/x.rs", "#[test]\n#[ignore = \"reads the Keychain\"]\nfn a() { KeychainStore; }\nfn b() { KeychainStore; }"),
    ];
    for (path, sample) in bad {
        assert!(
            !keychain_store_problems(path, &code_only(sample)).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        (
            "app/tests/x.rs",
            "#[test]\n#[ignore]\nfn t() { let s = KeychainStore; }",
        ),
        (
            "app/tests/x.rs",
            "#[test]\n#[ignore = \"asks the Keychain\"]\nfn t() { KeychainStore.get(a); }",
        ),
        ("app/src/main.rs", "fn main() { let s = KeychainStore; }"),
        (
            "app/src/keychain.rs",
            "pub struct KeychainStore;\nimpl SecretStore for KeychainStore {}",
        ),
        (
            "app/tests/x.rs",
            "// KeychainStore\n#[test]\nfn t() { let s = \"KeychainStore\"; }",
        ),
        (
            "app/tests/x.rs",
            "#[test]\nfn t() { let s = MemorySecretStore::new(); }",
        ),
    ];
    for (path, sample) in fine {
        assert_eq!(
            keychain_store_problems(path, &code_only(sample)),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

#[test]
fn core_has_no_dependency_that_reaches_the_keychain() {
    let manifest = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    assert_eq!(
        keychain_dependency_problems(&manifest),
        Vec::<String>::new()
    );
    // Equivalent spellings, which `app/tests/keychain.rs` also refuses everywhere but the app.
    let bad = [
        "keyring = \"3\"",
        "keyring.workspace = true",
        "[dependencies.keyring]",
        "kr = { package = \"keyring\", version = \"3\" }",
        "[target.'cfg(target_os = \"macos\")'.dependencies]\nkeyring = { version = \"3\" }",
        "security-framework = \"3\"",
        "[dev-dependencies]\nkeyring = \"3\"",
    ];
    for sample in bad {
        assert!(
            !keychain_dependency_problems(sample).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        "[dependencies]\nlibc = \"0.2\"\nserde = \"1\"",
        "# keyring is not used here\nserde = \"1\"",
        "name = \"arbor-core\"",
    ];
    for sample in fine {
        assert_eq!(
            keychain_dependency_problems(sample),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

#[test]
fn only_the_scratch_initialiser_and_the_bridges_test_constructor_name_the_real_home_variable() {
    let sources = workspace_sources();
    let found: Vec<_> = sources
        .iter()
        .filter(|(path, source)| names_the_real_home(path, source))
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(found, Vec::<&str>::new());
    // The two that may are really there, so a rename of the variable can't make this pass empty.
    for allowed in &MAY_NAME_THE_REAL_HOME[..2] {
        let source = &sources.iter().find(|(p, _)| p == allowed).unwrap().1;
        assert!(source.contains(REAL_HOME_VAR), "{allowed}");
    }
    assert!(names_the_real_home(
        "core/tests/other.rs",
        "let h = env::var_os(\"ARBOR_TEST_REAL_HOME\");"
    ));
    assert!(names_the_real_home(
        "app/tests/other.rs",
        "const V: &str = \"ARBOR_TEST_REAL_HOME\";"
    ));
    assert!(!names_the_real_home(
        "core/tests/other.rs",
        "let h = scratch.home();"
    ));
}

// --- the one real call --------------------------------------------------------------------------

/// A server on a port of this machine that answers every request with "not found", and the first
/// line of each request it got.
struct LocalServer {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl LocalServer {
    fn start() -> LocalServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    let mut head = [0u8; 2048];
                    let n = stream.read(&mut head).unwrap_or(0);
                    let text = String::from_utf8_lossy(&head[..n]).into_owned();
                    let line = text.lines().next().unwrap_or("").to_string();
                    seen.lock().unwrap().push(line);
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
            }
        });
        LocalServer { port, requests }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// Every file under `dir`, relative to it, sorted.
fn files_under(dir: &std::path::Path) -> Vec<String> {
    fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                out.push(path.strip_prefix(base).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The checkout's files that git sees as changed or new (`rune/core` is inside it).
fn checkout_changes() -> String {
    let out = std::process::Command::new("git")
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_real_list_providers_call_reaches_only_the_stand_in_clis_and_the_servers_of_the_test() {
    let world = Home::new();
    let server = LocalServer::start();
    let settings = Settings {
        ollama_base_url: Some(server.url()),
        lmstudio_base_url: Some(format!("{}/v1", server.url())),
        ..Settings::default()
    };
    let bridge = PythonBridge::for_test(&world.home);
    let log = LogWriter::open(&world.scratch.dirs(), Level::Info, common::fixed_clock());
    bridge.connect(Links {
        secrets: Arc::new(MemorySecretStore::new()),
        log,
        settings: Arc::new(move || settings.clone()),
        clock: common::fixed_clock(),
        // No key is read or passed, so the two providers that talk to a company's servers have
        // none to talk with.
        block_remote_api: true,
    });
    let before = checkout_changes();

    let call = bridge.call_json(&["list-providers".to_string()], Duration::from_secs(120));
    let providers = call.result.expect("the worker answered");
    assert!(call.denied.is_empty());

    // The real worker answered for every provider.
    let summary: Vec<(String, bool, String)> = providers
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["id"].as_str().unwrap().to_string(),
                p["available"].as_bool().unwrap(),
                p["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let ids: Vec<&str> = summary.iter().map(|(id, _, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "codex",
            "claude",
            "grok",
            "ollama",
            "lmstudio",
            "openai_api",
            "anthropic_api",
            "fake"
        ]
    );
    for (id, available, reason) in &summary {
        match id.as_str() {
            "fake" => assert!(available),
            "openai_api" | "anthropic_api" => assert_eq!(reason, "key missing", "{id}"),
            "ollama" | "lmstudio" => assert!(reason.contains(&server.url()) || !available, "{id}"),
            _ => assert!(!available, "{id}: a stand-in that fails is not signed in"),
        }
    }

    // Every CLI the worker ran was a stand-in, from the scratch home, and these are all of them.
    let calls = world.cli_calls();
    let home = world.home.display().to_string();
    let commands: Vec<&str> = calls
        .iter()
        .map(|c| c.split(" | ").next().unwrap())
        .collect();
    assert_eq!(
        commands,
        ["codex login status", "claude auth status", "grok models"],
        "{calls:?}"
    );
    for call in &calls {
        assert!(call.contains(&format!("HOME={home} ")), "{call}");
    }

    // The two providers that talk over HTTP reached the server of this test and nobody else:
    // each was asked what it has, and nothing else was.
    let requests = server.requests();
    assert!(!requests.is_empty(), "the providers were asked");
    for request in &requests {
        assert!(request.starts_with("GET "), "{request}");
        assert!(!request.contains("api.openai.com") && !request.contains("api.anthropic.com"));
    }

    // Nothing was written but the stand-ins' notes: not in the scratch home, and not in the
    // checkout. (The environment `uv` keeps in the checkout is ignored by git.)
    assert_eq!(
        files_under(&world.home),
        [
            ".local/bin/claude",
            ".local/bin/codex",
            ".local/bin/grok",
            "cli-calls"
        ]
    );
    assert_eq!(checkout_changes(), before);
    let value: &Value = &providers;
    assert!(
        !value.to_string().contains("sk-"),
        "no key anywhere in the answer"
    );
    bridge.shutdown();
}

// --- a Core is started only on scratch folders, with a test bridge and keys in memory ----------------

/// Why a source that starts a `Core` (see [`names_a_core_start`]) could reach the owner's files,
/// programs or Keychain: its bridge is not one from `PythonBridge::for_test`, its folders are not
/// the scratch folder's (it names `AppDirs`, or neither takes `scratch.dirs()` nor `test_config`),
/// or its keys are not in memory (no `MemorySecretStore`, or the Keychain store or a store of its
/// own).
fn core_start_problems(source: &str) -> Vec<String> {
    let code = code_only(source);
    let squeezed: String = code.split_whitespace().collect();
    if !names_a_core_start(&code) {
        return Vec::new();
    }
    let mut problems = Vec::new();
    if !squeezed.contains("PythonBridge::for_test") {
        problems.push("its bridge is not made with PythonBridge::for_test".to_string());
    }
    if !word_positions(&code, "AppDirs").is_empty() {
        problems.push("it names AppDirs: the folders come from the scratch folder".to_string());
    }
    if !squeezed.contains("scratch.dirs()") && !squeezed.contains("test_config(") {
        problems.push("its folders are not the scratch folder's".to_string());
    }
    if word_positions(&code, "MemorySecretStore").is_empty() {
        problems.push("its keys are not in a MemorySecretStore".to_string());
    }
    if !word_positions(&code, "KeychainStore").is_empty() {
        problems.push("it names KeychainStore".to_string());
    }
    if squeezed.contains("SecretStorefor") {
        problems.push("it makes a secret store of its own".to_string());
    }
    problems
}

#[test]
fn every_test_that_starts_a_core_uses_scratch_folders_a_test_bridge_and_memory_keys() {
    let mut starts = Vec::new();
    let mut found = Vec::new();
    for (path, source) in workspace_sources() {
        if !path.contains("/tests/") {
            continue;
        }
        let problems = core_start_problems(&source);
        if names_a_core_start(&code_only(&source)) {
            starts.push(path.clone());
        }
        for problem in problems {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
    // The scan reads the file that starts the Cores of the tests, so one that stopped being read is
    // noticed.
    assert!(
        starts
            .iter()
            .any(|path| path == "core/tests/core_support/mod.rs"),
        "the scan does not read the file that starts Core: {starts:?}"
    );
}

#[test]
fn the_core_start_check_flags_each_part_left_to_the_real_thing_and_passes_the_right_way() {
    let right = "let mut config = test_config(&scratch, sink);\n\
                 config.python = PythonBridge::for_test(&scratch.decoy_home);\n\
                 config.secrets = Arc::new(MemorySecretStore::new());\n\
                 let core = Core::start(config);";
    assert_eq!(core_start_problems(right), Vec::<String>::new());
    // The start that takes a watcher of its own is held to the same rules.
    let right_with_a_watch = right.replace(
        "Core::start(config)",
        "Core::start_with_watch(config, setup, limit)",
    );
    assert_eq!(
        core_start_problems(&right_with_a_watch),
        Vec::<String>::new()
    );
    assert!(
        !core_start_problems(
            "let c = test_config(&s, k);\nlet m = MemorySecretStore::new();\nlet core = Core::start_with_watch(c, setup, limit);"
        )
        .is_empty(),
        "a start with a watcher and no test bridge passed"
    );
    // A source that starts no Core has nothing to be refused.
    assert_eq!(
        core_start_problems("let b = PythonBridge::new();"),
        Vec::<String>::new()
    );

    let wrong: [(&str, &str); 6] = [
        (
            "its bridge is not made with PythonBridge::for_test",
            "let c = test_config(&s, k);\nlet m = MemorySecretStore::new();\nlet core = Core::start(c);",
        ),
        (
            "it names AppDirs",
            "let d = AppDirs::rooted(&root, ID);\nlet c = CoreConfig { dirs: d, python: PythonBridge::for_test(&h), secrets: Arc::new(MemorySecretStore::new()), scratch.dirs() };\nCore::start(c);",
        ),
        (
            "its folders are not the scratch folder's",
            "let c = CoreConfig { dirs: dirs_of_mine(), python: PythonBridge::for_test(&h), secrets: Arc::new(MemorySecretStore::new()) };\nCore::start(c);",
        ),
        (
            "its keys are not in a MemorySecretStore",
            "let c = test_config(&s, k);\nlet b = PythonBridge::for_test(&h);\nCore::start(c);",
        ),
        (
            "it names KeychainStore",
            "let c = test_config(&s, k);\nlet b = PythonBridge::for_test(&h);\nlet m = MemorySecretStore::new();\nlet k = KeychainStore;\nCore::start(c);",
        ),
        (
            "it makes a secret store of its own",
            "impl SecretStore for Mine {}\nlet c = test_config(&s, k);\nlet b = PythonBridge::for_test(&h);\nlet m = MemorySecretStore::new();\nCore::start(c);",
        ),
    ];
    for (reason, sample) in wrong {
        let problems = core_start_problems(sample);
        assert!(
            problems.iter().any(|p| p.contains(reason)),
            "missed {reason:?}: {problems:?}"
        );
    }
    // A mention in a comment or a string is no start, and no fault.
    assert_eq!(
        core_start_problems("// Core::start(config)\nlet s = \"Core::start(c) KeychainStore\";"),
        Vec::<String>::new()
    );
}

#[test]
fn the_core_start_check_sees_the_function_named_without_being_called_and_core_under_another_name() {
    // Each of these starts a Core, or can: the function used as a value, or reached through a name
    // of the type that the check does not know. Each is held to the rules, and so is refused here
    // for want of a test bridge and keys in memory.
    let starts = [
        "let core = Some(config).map(Core::start);",
        "let make = Core::start;",
        "let make = Core::start_with_watch;",
        "let make = <Core>::start;",
        "let core = <arbor_core::Core>::start(config);",
        "let core = arbor_core :: Core :: start (config);",
        "let core = arbor_core::Core\n    ::start(config);",
        "use arbor_core::Core as C;\nlet core = C::start(config);",
        "use arbor_core::{Core as C, Settings};\nlet core = C::start(config);",
        "use arbor_core::Core as _;\nlet core = other(config);",
        "type C = Core;\nlet core = C::start(config);",
        "type C = arbor_core::Core;",
    ];
    for sample in starts {
        assert!(
            names_a_core_start(&code_only(sample)),
            "not seen as a start: {sample}"
        );
        assert!(
            !core_start_problems(sample).is_empty(),
            "a start of Core on the real things passed: {sample}"
        );
    }
    // What is no start: other types, other functions, and mentions in comments and strings.
    for not_a_start in [
        "// let make = Core::start;",
        "let s = \"use arbor_core::Core as C;\";",
        "let c = MyCore::start(x);",
        "let c = Core::shutdown(&core);",
        "let c = core.start();",
        "fn start(config: CoreConfig) -> Result<Arc<Core>, ApiError> { todo!() }",
        "use arbor_core::{Core, Settings};",
        "let n = Core::new();",
    ] {
        assert!(
            !names_a_core_start(&code_only(not_a_start)),
            "seen as a start: {not_a_start}"
        );
    }
}

// --- the files a test makes land in its scratch folder -------------------------------------------------

/// Why a source could make the pending-writes file, the settings or the runner's job files
/// anywhere but the scratch folder of its test: the folder each is given (the path of the store,
/// the `AppDirs` of the settings, the `files` of the runner's config) does not come from a
/// `scratch`. A scenario that a test runs in a child process is given its folder by the parent
/// through `child_root()`, which is a scratch folder too.
fn scratch_file_problems(source: &str) -> Vec<String> {
    let code = code_only(source);
    let child = code
        .split_whitespace()
        .collect::<String>()
        .contains("child_root()");
    let from_scratch = |text: &str| text.contains("scratch") || child;
    let mut problems = Vec::new();
    for (what, opener) in [
        ("the pending-writes file", "PendingWrites::open("),
        ("the settings", "SettingsStore::new("),
    ] {
        for (at, _) in code.match_indices(opener) {
            if !from_scratch(first_argument(&code, at + opener.len())) {
                problems.push(format!("{what} is not placed in a scratch folder"));
            }
        }
    }
    for value in field_values(&code, "RunnerConfig", "files") {
        if !from_scratch(&value) {
            problems.push("the runner's job files are not placed in a scratch folder".to_string());
        }
    }
    problems
}

#[test]
fn every_test_puts_its_pending_writes_settings_and_job_files_in_its_scratch_folder() {
    let (mut stores, mut settings, mut runners) = (0, 0, 0);
    let mut found = Vec::new();
    for (path, source) in workspace_sources() {
        if !path.contains("/tests/") {
            continue;
        }
        let code = code_only(&source);
        stores += code.matches("PendingWrites::open(").count();
        settings += code.matches("SettingsStore::new(").count();
        runners += field_values(&code, "RunnerConfig", "files").len();
        for problem in scratch_file_problems(&source) {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
    // The scan reads the tests that make each of the three, so one that stopped being read is
    // noticed.
    assert!(
        stores >= 1 && settings >= 3 && runners >= 2,
        "{stores} {settings} {runners}"
    );
}

#[test]
fn the_scratch_file_check_refuses_a_folder_of_ones_own_and_passes_the_scratch_folder() {
    let wrong = [
        (
            "the pending-writes file",
            "let s = PendingWrites::open(PathBuf::from(\"/Users/owner/rune-pending-writes.json\"), log);",
        ),
        (
            "the pending-writes file",
            "let s = PendingWrites::open(owner_dirs.config().join(FILE), log);",
        ),
        (
            "the pending-writes file",
            "let s = PendingWrites::open(\n    std::env::temp_dir().join(FILE),\n    log,\n);",
        ),
        (
            "the settings",
            "let store = SettingsStore::new(&AppDirs::rooted(&elsewhere, ID), log);",
        ),
        (
            "the runner's job files",
            "let runner = JobRunner::new(RunnerConfig { hub, files: owner.cache().join(\"job-files\"), lines });",
        ),
        (
            "the runner's job files",
            "let c = RunnerConfig {\n    hub,\n    files,\n    lines,\n};",
        ),
    ];
    for (what, sample) in wrong {
        let problems = scratch_file_problems(sample);
        assert!(
            problems.iter().any(|p| p.contains(what)),
            "missed {what:?} in {sample}: {problems:?}"
        );
    }
    let right = "let a = PendingWrites::open(scratch.dir.path().join(FILE), log);\n\
                 let b = SettingsStore::new(&scratch.dirs(), log);\n\
                 let c = RunnerConfig { hub, files: home.scratch.dir.path().join(\"job-files\"), lines };";
    assert_eq!(scratch_file_problems(right), Vec::<String>::new());
    // A scenario run in a child process is given its folder by the parent.
    assert_eq!(
        scratch_file_problems(
            "let root = child_root().unwrap();\nlet s = SettingsStore::new(&dirs, log);"
        ),
        Vec::<String>::new()
    );
    // A mention in a comment or a string opens nothing.
    assert_eq!(
        scratch_file_problems(
            "// PendingWrites::open(x, log)\nlet t = \"SettingsStore::new(&d, l)\";"
        ),
        Vec::<String>::new()
    );
}

// --- an api function is given only the scratch Core's settings and keys ------------------------------

/// Why a source that calls the api (`arbor_core::api`) could hand a function the owner's settings or
/// keys: it names `AppDirs`, builds a settings store of its own, or names the Keychain store or the
/// crate that reaches it. The api reads its settings and keys from the `Core` it is given, so a test
/// that gets its Core from `core_support` has the scratch folder's and the keys in memory.
fn api_call_problems(source: &str) -> Vec<String> {
    let code = code_only(source);
    let squeezed: String = code.split_whitespace().collect();
    // The api is named by a path or as an item of a `use` of any shape, as the scan of
    // `library_scratch` reads it.
    if !names_path(&code, "arbor_core::api") {
        return Vec::new();
    }
    let mut problems = Vec::new();
    for word in ["AppDirs", "keyring", "KeychainStore"] {
        if !word_positions(&code, word).is_empty() {
            problems.push(format!(
                "it names {word}: the settings and keys are the Core's"
            ));
        }
    }
    if squeezed.contains("SettingsStore::new(") {
        problems.push("it builds a settings store of its own".to_string());
    }
    if squeezed.contains("SecretStorefor") {
        problems.push("it makes a secret store of its own".to_string());
    }
    problems
}

#[test]
fn every_test_that_calls_the_api_gets_the_settings_and_keys_of_its_scratch_core() {
    let mut users = Vec::new();
    let mut found = Vec::new();
    for (path, source) in workspace_sources() {
        if !path.contains("/tests/") {
            continue;
        }
        if !api_call_problems(&source).is_empty()
            || names_path(&code_only(&source), "arbor_core::api")
        {
            users.push(path.clone());
        }
        for problem in api_call_problems(&source) {
            found.push(format!("{path}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
    // The scan reads the tests of each group, so one that stopped being read is noticed.
    for group in [
        "library",
        "digests",
        "settings",
        "search",
        "providers",
        "tables",
    ] {
        let wanted = format!("core/tests/api_{group}.rs");
        assert!(
            users.contains(&wanted),
            "the scan does not read {wanted}: {users:?}"
        );
    }
}

#[test]
fn the_api_check_flags_an_api_function_given_the_owners_settings_or_keys_and_passes_a_scratch_core()
{
    let wrong = [
        (
            "AppDirs",
            "use arbor_core::api::settings::get_settings;\nlet dirs = AppDirs::rooted(&owner, ID);\nlet core = Core::start(config_in(&dirs));\nget_settings(&core);",
        ),
        (
            "KeychainStore",
            "use arbor_core::api::settings::set_provider_secret;\nlet store = KeychainStore::new();\nset_provider_secret(&core, args);",
        ),
        (
            "keyring",
            "use arbor_core::api::settings::provider_secret_status;\nlet e = keyring::Entry::new(a, b);",
        ),
        (
            "settings store of its own",
            "use arbor_core::api::settings::save_settings;\nlet store = SettingsStore::new(&owner_dirs, log);",
        ),
        (
            "secret store of its own",
            "use arbor_core::{api, SecretStore};\nimpl SecretStore for Mine { }\napi::settings::clear_provider_secret(&core, a);",
        ),
        // The api is named as an item of a group, with other items before it.
        (
            "AppDirs",
            "use arbor_core::{Core, api::settings::get_settings};\nlet dirs = AppDirs::rooted(&owner, ID);\nget_settings(&core);",
        ),
        (
            "KeychainStore",
            "use arbor_core::{\n    Core,\n    events::{CoreEvent, EventSink},\n    api::settings::{set_provider_secret, SetProviderSecretArgs},\n};\nlet store = KeychainStore::new();",
        ),
        (
            "keyring",
            "use arbor_core::{Core, api::{self, settings::provider_secret_status}};\nlet e = keyring::Entry::new(a, b);",
        ),
        (
            "AppDirs",
            "use arbor_core::{a::{b::{c, d}}, api::settings::get_settings};\nlet dirs = AppDirs::rooted(&owner, ID);",
        ),
        (
            "settings store of its own",
            "pub use ::arbor_core::{Core, api::settings::save_settings};\nlet store = SettingsStore::new(&owner_dirs, log);",
        ),
    ];
    for (what, sample) in wrong {
        let problems = api_call_problems(sample);
        assert!(
            problems.iter().any(|p| p.contains(what)),
            "missed {what:?} in {sample}: {problems:?}"
        );
    }
    let right = "use arbor_core::api::settings::get_settings;\nlet run = Setup::new().start();\nlet shown = get_settings(&run.core);";
    assert_eq!(api_call_problems(right), Vec::<String>::new());
    // A mention in a comment or a string opens nothing, and a source that calls no api is not read.
    assert_eq!(
        api_call_problems(
            "use arbor_core::api::settings::get_settings;\n// AppDirs\nlet t = \"KeychainStore\";"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        api_call_problems("let d = AppDirs::new(id);"),
        Vec::<String>::new()
    );
}
