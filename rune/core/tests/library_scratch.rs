//! A test that touches library files makes its libraries in its own scratch folder. `common::library_in`
//! is the one way: it fails when the folder it made is outside the scratch folder or is the real
//! home or a folder above it. The scan reads every source of the crate that names the database
//! module (`arbor_core::db`), `with_connection`, the search, `rusqlite` or the second process that
//! writes to a library, and refuses the ways a person could write by accident a folder that is not
//! one of those: in a test, any path from the top of the disk or the home (`/…`, `~/…`); in a
//! source of the crate, one under the home or the temp folders; and in both the home, the temp
//! folder or the folder the test runs in, any use of the environment (a variable, or
//! `env!("CARGO_MANIFEST_DIR")`), `..` in a path, a path made from a literal or from nothing, and a
//! temporary folder of a test's own. A test that gives the Python worker a `--root` may name no
//! folder under the home or the temp folders either; for a stand-in worker, `/r` is only a word.
//!
//! The jobs module is read by the same scan: the job hub, the job rows and the lock files write into
//! a library's `.git` and its database, so a source that names one of them must get its libraries
//! from the helper too (`sources_that_use_the_jobs_module_make_their_libraries_with_the_helper`).
//!
//! No source outside `db.rs` names the database file: opened with `std::fs` in the app's process,
//! closing it would let go of the locks of every connection the app has open on it.
//!
//! It is a scan of text and sees no path that is put together while the test runs: one built from
//! pieces (`["/", "Users", "me"].iter().collect::<PathBuf>()`) passes it.

mod common;

use std::fs;
use std::path::Path;

use common::source::{
    code_only, names_a_core_start, names_path, rust_files_under, string_literals, word_positions,
    workspace_sources,
};
use common::{assert_library_is_scratch, library_in, Scratch};

#[test]
fn a_library_made_for_a_test_lies_inside_the_scratch_folder() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "mine");
    assert!(root.is_dir());
    assert_library_is_scratch(&scratch, &root);
}

#[test]
fn a_library_outside_the_scratch_folder_is_refused() {
    let scratch = Scratch::new();
    let other = Scratch::new();
    let elsewhere = other.dir.path();
    let refused = std::panic::catch_unwind(|| assert_library_is_scratch(&scratch, elsewhere));
    assert!(
        refused.is_err(),
        "a folder of another scratch passed as this one's library"
    );
    // A link out of the scratch folder doesn't make the target inside.
    let link = scratch.dir.path().join("link");
    std::os::unix::fs::symlink(elsewhere, &link).unwrap();
    let refused = std::panic::catch_unwind(|| assert_library_is_scratch(&scratch, &link));
    assert!(refused.is_err(), "a link out of the scratch folder passed");
    // The real home, or a folder above it, is no library either.
    if let Some(real) = std::env::var_os(common::scratch_home::REAL_HOME_VAR) {
        let real = Path::new(&real).to_path_buf();
        let refused = std::panic::catch_unwind(|| assert_library_is_scratch(&scratch, &real));
        assert!(refused.is_err(), "the real home passed as a library");
    }
}

/// Folders that no source of the crate that works on libraries may name, in any case of letters
/// (the disk of a Mac doesn't tell them apart). A test may name no path from the top of the disk at
/// all; a source has text that looks like one (`"/study/"`).
const BANNED_FOLDERS: [&str; 8] = [
    "/users", "/home", "/tmp", "/var", "/volumes", "/system", "/private", "~",
];

/// Whether the text `literal`, in the file `name`, is a path outside the scratch folder.
fn leads_outside(name: &str, literal: &str) -> bool {
    // A lone `/` is what `spelled` writes after a path.
    if name.starts_with("tests/") && literal.starts_with('/') && literal != "/" {
        return true;
    }
    in_a_banned_folder(literal)
}

/// Whether `literal` is one of [`BANNED_FOLDERS`] or a path in one.
fn in_a_banned_folder(literal: &str) -> bool {
    let literal = literal.to_lowercase();
    BANNED_FOLDERS.iter().any(|folder| {
        literal
            .strip_prefix(folder)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Words of code that find a folder outside the scratch folder: the system temp folder, the home
/// folder, the folder the test runs in, the name that holds the real home, and the environment,
/// whether a variable read as a folder (`env::var_os`) or a folder of the build
/// (`env!("CARGO_MANIFEST_DIR")`, `option_env!`).
const BANNED_WORDS: [&str; 6] = [
    "temp_dir",
    "home_dir",
    "current_dir",
    "REAL_HOME_VAR",
    "env",
    "option_env",
];

/// Conversions that make a path from what they are called on: `"Arbor".as_ref()`, `.into()`,
/// `.parse()`.
const CONVERSIONS: [&str; 3] = [".as_ref(", ".into(", ".parse"];

/// What shows that a statement makes a path from a literal or hands one to a library: a type of
/// paths, or a call that takes a library's root.
const PATH_WORDS: [&str; 9] = [
    "Path",
    "PathBuf",
    "OsStr",
    "OsString",
    "with_connection",
    "search_documents",
    "db_path",
    "arbor_dir",
    "remove_stale_vector_index",
];

/// Ways to make a path from nothing, or a folder of one's own. A test that works on libraries gets
/// each path from `library_in` or from another path (`join`, `with_file_name`, `parent`), so
/// nothing it writes can name a library of its own, and none makes a temporary folder for one.
const PATH_CONSTRUCTORS: [&str; 5] = [
    "PathBuf::from",
    "PathBuf::new",
    "Path::new",
    "Path::from",
    "tempfile::",
];

/// Words that show a source works on libraries, and so is held to the rules above.
const LIBRARY_WORDS: [&str; 4] = [
    "with_connection",
    "open_connection",
    "search_documents",
    "rusqlite",
];

/// Words that show a source uses the jobs module: the hub, the rows, the runner and its line
/// writer, and the three lock files in a library's `.git` (written by the hub, read by the worker).
const JOBS_WORDS: [&str; 15] = [
    "job_hub",
    "job_rows",
    "job_runner",
    "job_lines",
    "repo_locks",
    "JobHub",
    "JobRows",
    "JobRunner",
    "RunnerConfig",
    "LineWriter",
    "acquire_repo_lock",
    "wait_for_repo_lock_unless",
    "jobs_running_marker_path",
    "sync_owed_marker_path",
    "repo_lock_path",
];

/// Whether `source` names one of `words`, other than to declare or re-export a module: `lib.rs`
/// only declares the modules (`pub mod`) and re-exports their types (`pub use`), which is no use.
fn names_any(source: &str, words: &[&str]) -> bool {
    let code = code_only(source);
    words.iter().any(|word| {
        word_positions(&code, word).into_iter().any(|at| {
            let before = &code[..at];
            let statement =
                before[before.rfind([';', '{', '}']).map_or(0, |i| i + 1)..].trim_start();
            !before.trim_end().ends_with("mod") && !statement.starts_with("pub use")
        })
    })
}

/// Whether `source` names the jobs module or one of its lock files.
fn uses_the_jobs_module(source: &str) -> bool {
    names_any(source, &JOBS_WORDS)
}

/// Words that show a source uses the files a library keeps for its members: the chat threads, the
/// reading state, the class settings, the usage log, the paths they are reached by, the atomic
/// writes under them, and the command a lecture job runs in.
const MEMBER_FILE_WORDS: [&str; 27] = [
    "chat_threads",
    "reading_state",
    "course_meta",
    "usage_log",
    "library_paths",
    "lecture_env",
    "atomic_file",
    "ChatThreads",
    "ReadingState",
    "UserArea",
    "LectureEnv",
    "LibraryCommand",
    "read_course_meta",
    "usage_summary_at",
    "resolve_in_root",
    "resolve_for_write",
    "resolve_entry",
    "source_flags",
    "SourceFlags",
    "FlagsFile",
    "LazyFlags",
    "import_sources",
    "ImportChoice",
    "git_user_dirname",
    "migrate_derived_file",
    "summarize_calls",
    "withdraw_queued_command",
];

/// Whether `source` names a module of the member files.
fn uses_the_member_files(source: &str) -> bool {
    names_any(source, &MEMBER_FILE_WORDS)
}

/// What `source`, a file of this crate called `name`, does that a source that works on libraries
/// must not. `name` is relative to the crate: `src/...` or `tests/...`.
fn problems(name: &str, source: &str) -> Vec<String> {
    path_problems(name, source, true)
}

/// [`problems`] for a source that makes no library but a file of its own (the pending-writes
/// store's): the same ways to a folder outside the scratch folder are refused, and it must name a
/// `Scratch` for the folder instead of a library helper.
fn store_problems(name: &str, source: &str) -> Vec<String> {
    let mut found = path_problems(name, source, false);
    if name.starts_with("tests/") && word_positions(&code_only(source), "Scratch").is_empty() {
        found.push(format!(
            "{name} opens the pending-writes store with no `Scratch` folder to put it in"
        ));
    }
    found
}

fn path_problems(name: &str, source: &str, makes_libraries: bool) -> Vec<String> {
    let code = code_only(source);
    let mut found = Vec::new();
    for word in BANNED_WORDS {
        if !word_positions(&code, word).is_empty() {
            found.push(format!("{name} names {word}"));
        }
    }
    for literal in string_literals(source) {
        if leads_outside(name, &literal) {
            found.push(format!("{name} has the path \"{literal}\""));
        }
        if !word_positions(&literal, "HOME").is_empty() {
            found.push(format!("{name} reads HOME (\"{literal}\")"));
        }
        if literal.contains(common::scratch_home::REAL_HOME_VAR) {
            found.push(format!("{name} reads the real home (\"{literal}\")"));
        }
        if literal.split('/').any(|part| part == "..") {
            found.push(format!(
                "{name} goes up a folder with \"..\" in \"{literal}\""
            ));
        }
    }
    if name.starts_with("tests/") {
        let squeezed: String = code.split_whitespace().collect();
        for constructor in PATH_CONSTRUCTORS {
            if squeezed.contains(constructor) {
                found.push(format!("{name} makes a path with {constructor}"));
            }
        }
        found.extend(paths_from_literals(name, &code));
        if makes_libraries
            && !["library_in", "assert_library_is_scratch"]
                .iter()
                .any(|helper| !word_positions(&code, helper).is_empty())
        {
            found.push(format!(
                "{name} never makes or checks a library with `library_in` or `assert_library_is_scratch`"
            ));
        }
    }
    found
}

/// Whether the last value of `code` is a literal (its text ends with the closing quote, and the `#`s
/// of a raw one) or a string made of one: `String::from("a")`, `format!("a{n}")`,
/// `"a".to_string()`, `"a".to_owned()`.
fn ends_with_a_literal(code: &str) -> bool {
    let mut code: String = code.split_whitespace().collect();
    while let Some(shorter) = [".to_string()", ".to_owned()"]
        .iter()
        .find_map(|made| code.strip_suffix(made))
    {
        code = shorter.to_string();
    }
    if code.trim_end_matches('#').ends_with('"') {
        return true;
    }
    // The parenthesis that the last one closes; literals have no text left in `code`.
    let mut depth = 0;
    let opening = code.char_indices().rev().find_map(|(at, c)| {
        depth += match c {
            ')' => 1,
            '(' => -1,
            _ => 0,
        };
        (depth <= 0).then_some(at)
    });
    code.ends_with(')')
        && opening.is_some_and(|at| {
            let made = &code[at..];
            (code[..at].ends_with("String::from") && made.starts_with("(\""))
                || code[..at].ends_with("format!")
        })
}

/// The statements of `code` that make a path out of a literal (`"Arbor".as_ref()`, `.into()`,
/// `.parse()`) and either name a type of paths or hand it to a library call. A literal made into a
/// string or a number is no path. A literal bound to a name first, and made into a path from the
/// name, is not seen.
fn paths_from_literals(name: &str, code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for conversion in CONVERSIONS {
        for (at, _) in code.match_indices(conversion) {
            if !ends_with_a_literal(&code[..at]) {
                continue;
            }
            let start = code[..at].rfind([';', '{', '}']).map_or(0, |i| i + 1);
            let end = code[at..]
                .find([';', '{', '}'])
                .map_or(code.len(), |i| at + i);
            let statement = &code[start..end];
            if PATH_WORDS
                .iter()
                .any(|word| !word_positions(statement, word).is_empty())
            {
                found.push(format!(
                    "{name} makes a path from a literal with {conversion}"
                ));
            }
        }
    }
    found
}

/// `code` with the white space around `::`, braces and commas taken out and any other run of
/// white space made one space, so that `db as store` stays two words and `arbor_core :: { db }`
/// is `arbor_core::{db}`.
fn tight(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for word in code.split_whitespace() {
        let punctuation = [':', '{', '}', ','];
        if !out.is_empty() && !out.ends_with(punctuation) && !word.starts_with(punctuation) {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Whether `code` names the database module of `arbor_core`: by its path, or as an item of
/// `use arbor_core::{..}`.
fn names_the_database_module(code: &str) -> bool {
    let squeezed = tight(code);
    if squeezed.contains("arbor_core::db") {
        return true;
    }
    squeezed
        .match_indices("arbor_core::{")
        .any(|(at, found)| group_names_db(&squeezed[at + found.len()..]))
}

/// Whether an item of the group, up to its closing brace, is `db` or begins `db::`.
fn group_names_db(group: &str) -> bool {
    let is_db = |item: &str| item == "db" || item.starts_with("db::") || item.starts_with("db as ");
    let (mut depth, mut item_from) = (0, 0);
    for (at, c) in group.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return is_db(&group[item_from..at]),
            '}' => depth -= 1,
            ',' if depth == 0 => {
                if is_db(&group[item_from..at]) {
                    return true;
                }
                item_from = at + 1;
            }
            _ => {}
        }
    }
    false
}

/// Whether `code` names the api of `arbor_core` (its functions take a library's root, or a path
/// below it): by its path, or as an item of a `use` in any form (see [`names_path`]).
fn names_the_api(code: &str) -> bool {
    names_path(code, "arbor_core::api")
}

/// Whether `source` starts a `Core` (see [`names_a_core_start`]), which opens every library the
/// settings list, watches the active one and runs jobs in them. A mention in a comment or a string
/// is no start.
fn starts_a_core(source: &str) -> bool {
    names_a_core_start(&code_only(source))
}

/// Whether `source` works on libraries, and so is held to the rules above.
fn works_on_libraries(source: &str) -> bool {
    let code = code_only(source);
    // The second process writes to the database file it is given; `mod second_process` only
    // declares it.
    let uses_second_process = word_positions(&code, "second_process")
        .iter()
        .any(|&at| !code[..at].trim_end().ends_with("mod"));
    names_the_database_module(&code)
        || names_the_api(&code)
        || starts_a_core(source)
        || uses_the_jobs_module(source)
        || uses_the_member_files(source)
        || uses_second_process
        || LIBRARY_WORDS
            .iter()
            .any(|word| !word_positions(&code, word).is_empty())
}

/// The folders under the home or the temp folders that `source`, a test, names although it gives the
/// Python worker a library (`--root`).
fn real_roots(name: &str, source: &str) -> Vec<String> {
    let literals = string_literals(source);
    if !literals.iter().any(|literal| literal == "--root") {
        return Vec::new();
    }
    literals
        .iter()
        // A `~` alone is no folder: only a shell makes the home of it.
        .filter(|literal| *literal != "~" && in_a_banned_folder(literal))
        .map(|literal| format!("{name} has the path \"{literal}\""))
        .collect()
}

#[test]
fn a_test_that_gives_the_worker_a_library_names_no_folder_of_the_home() {
    let mut read = 0;
    for (name, source) in workspace_sources() {
        // This file holds the samples below.
        if !name.contains("/tests/") || name.ends_with("library_scratch.rs") {
            continue;
        }
        assert_eq!(real_roots(&name, &source), Vec::<String>::new());
        read += usize::from(source.contains("\"--root\""));
    }
    assert!(read >= 3, "found the tests that give a root: {read}");

    let sample = |root: &str| {
        format!("bridge.run_json(&[\"reindex\".into(), \"--root\".into(), \"{root}\".into()], P)")
    };
    for root in ["/Users/me/Arbor", "/users/me/Arbor", "~/Arbor", "/tmp/lib"] {
        assert_eq!(real_roots("tests/a.rs", &sample(root)).len(), 1, "{root}");
    }
    assert_eq!(
        real_roots("tests/a.rs", &sample("/r")),
        Vec::<String>::new()
    );
}

/// How `source`, a file outside `db.rs`, names a library's database file.
fn names_the_database_file(source: &str) -> bool {
    !word_positions(&code_only(source), "db_path").is_empty()
        || string_literals(source)
            .iter()
            .any(|literal| literal.contains("arbor.db"))
}

#[test]
fn no_source_but_the_database_module_names_the_database_file() {
    let mut read = 0;
    for (name, source) in workspace_sources() {
        if !name.contains("/src/") || name == "core/src/db.rs" {
            continue;
        }
        read += 1;
        assert!(
            !names_the_database_file(&source),
            "{name} names arbor.db: reach it through `with_connection`"
        );
    }
    assert!(read >= 10, "found the sources: {read}");
    for refused in [
        "let f = File::open(db_path(&root));",
        "let b = fs::read(root.join(\".arbor/arbor.db\"));",
        "fs::copy(arbor_dir(&root).join(\"arbor.db\"), &to);",
    ] {
        assert!(names_the_database_file(refused), "passed: {refused}");
    }
    assert!(!names_the_database_file(
        "with_connection(&root, &log, f); // arbor.db, db_path"
    ));
}

#[test]
fn sources_that_use_the_library_database_make_their_libraries_with_the_helper() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files_under(&manifest.join("tests"), &mut files);
    rust_files_under(&manifest.join("src"), &mut files);
    let mut users = 0;
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(manifest).unwrap().display().to_string();
        let source = fs::read_to_string(&file).unwrap();
        if !works_on_libraries(&source) {
            continue;
        }
        users += 1;
        found.extend(problems(&name, &source));
    }
    assert!(found.is_empty(), "{found:#?}");
    assert!(users >= 3, "found the sources that use libraries: {users}");
}

#[test]
fn sources_that_use_the_jobs_module_make_their_libraries_with_the_helper() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files_under(&manifest.join("tests"), &mut files);
    rust_files_under(&manifest.join("src"), &mut files);
    let mut users = Vec::new();
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(manifest).unwrap().display().to_string();
        let source = fs::read_to_string(&file).unwrap();
        if !uses_the_jobs_module(&source) {
            continue;
        }
        found.extend(problems(&name, &source));
        users.push(name);
    }
    assert!(found.is_empty(), "{found:#?}");
    // The scan reads the sources that matter, so a source that stopped being read is noticed.
    for expected in [
        "src/job_hub.rs",
        "src/job_rows.rs",
        "src/job_runner.rs",
        "src/job_lines.rs",
        "src/repo_locks.rs",
        "tests/job_hub.rs",
        "tests/job_rows.rs",
        "tests/job_runner.rs",
        "tests/job_runner_real.rs",
        "tests/job_lines.rs",
        "tests/repo_locks.rs",
    ] {
        assert!(
            users.iter().any(|user| user == expected),
            "the scan does not read {expected}: {users:?}"
        );
    }
}

/// A test of the job runner that names a library of its own, as someone could write it by
/// accident: the folder is not one `library_in` made.
const BYPASS_RUNNER: &str = r#"
mod common;
use arbor_core::job_runner::{JobRunner, RunnerConfig};
fn by_accident(config: RunnerConfig) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let runner = JobRunner::new(config);
    let elsewhere = std::path::PathBuf::from("/Users/someone/Documents/Arbor");
    runner.cancel("job");
    let _ = elsewhere;
}
"#;

/// A test of the lock files or the hub that names a library of its own, as someone could write
/// it by accident.
const BYPASS_JOBS: &str = r#"
mod common;
use arbor_core::job_hub::JobHub;
use arbor_core::repo_locks::acquire_repo_lock;
fn by_accident(log: &LogWriter) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let owner = std::path::Path::new("/Users/someone/Documents/Arbor");
    let _ = acquire_repo_lock(owner, log, || true);
}
"#;

#[test]
fn the_scan_reads_a_test_of_the_job_runner_and_refuses_a_library_of_its_own() {
    for word in [
        "JobRunner",
        "RunnerConfig",
        "LineWriter",
        "job_runner",
        "job_lines",
    ] {
        let source = format!("fn f() {{ let _ = {word}; }}");
        assert!(works_on_libraries(&source), "not read: {source}");
    }
    assert!(works_on_libraries(BYPASS_RUNNER));
    let found = problems("tests/bypass_runner.rs", BYPASS_RUNNER);
    assert!(
        found
            .iter()
            .any(|f| f.contains("makes a path with PathBuf::from")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("has the path \"/Users/someone")),
        "{found:?}"
    );
    // A runner test with its library from the helper passes.
    let helper = "let root = library_in(&scratch, \"a\"); let runner = JobRunner::new(config); \
                  runner.cancel(\"job\");";
    assert_eq!(problems("tests/a.rs", helper), Vec::<String>::new());
}

#[test]
fn the_scan_reads_a_source_that_names_the_jobs_module_and_refuses_a_library_of_its_own() {
    for word in JOBS_WORDS {
        let source = format!("fn f() {{ let _ = {word}; }}");
        assert!(works_on_libraries(&source), "not read: {source}");
    }
    for not_read in [
        "// JobHub and acquire_repo_lock\nlet s = \"job_hub repo_locks\";",
        "let job_hubs = 1; let my_repo_lock_path = 2;",
        "pub mod job_hub; pub mod repo_locks;",
        "pub use job_hub::JobHub; pub use job_rows::JobRows;",
    ] {
        assert!(!works_on_libraries(not_read), "read: {not_read}");
    }
    assert!(works_on_libraries(BYPASS_JOBS));
    let found = problems("tests/bypass.rs", BYPASS_JOBS);
    assert!(
        found
            .iter()
            .any(|f| f.contains("makes a path with Path::new")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("has the path \"/Users/someone")),
        "{found:?}"
    );
    // The helper alone passes.
    let helper = "let log = capture_log().0; let root = library_in(&scratch, \"a\"); \
                  let _ = acquire_repo_lock(&root, &log, || true); let _ = JobHub::new;";
    assert_eq!(problems("tests/a.rs", helper), Vec::<String>::new());
}

/// A test that starts a Core and names a library of its own, as someone could write it by accident.
const BYPASS_CORE: &str = r#"
mod common;
fn by_accident(config: CoreConfig) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let core = Core::start(config).unwrap();
    let elsewhere = std::path::PathBuf::from("/Users/someone/Documents/Arbor");
    let _ = (core, elsewhere);
}
"#;

#[test]
fn the_scan_reads_a_test_that_starts_a_core_and_refuses_a_library_of_its_own() {
    assert!(starts_a_core("let core = Core::start(config)?;"));
    assert!(starts_a_core(
        "let core = arbor_core :: Core :: start (config)?;"
    ));
    assert!(starts_a_core(
        "let core = Core::start_with_watch(config, setup, limit)?;"
    ));
    // The function used as a value, and Core under another name, are starts as well.
    for form in [
        "let core = Some(config).map(Core::start);",
        "let make = Core::start;",
        "let make = <Core>::start;",
        "use arbor_core::Core as C;\nlet core = C::start(config);",
        "type C = Core;",
    ] {
        assert!(starts_a_core(form), "not seen as a start: {form}");
        assert!(works_on_libraries(form), "not held to the rules: {form}");
    }
    for not_a_start in [
        "// Core::start(config) is the app's",
        "let s = \"Core::start(c)\";",
        "pub fn start(config: CoreConfig) -> Result<Arc<Core>, ApiError> { todo!() }",
        "let core = Core::shutdown(&c);",
    ] {
        assert!(!starts_a_core(not_a_start), "read: {not_a_start}");
        assert!(!works_on_libraries(not_a_start), "read: {not_a_start}");
    }
    assert!(works_on_libraries(BYPASS_CORE));
    let found = problems("tests/bypass_core.rs", BYPASS_CORE);
    assert!(
        found
            .iter()
            .any(|f| f.contains("makes a path with PathBuf::from")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("has the path \"/Users/someone")),
        "{found:?}"
    );
    // A Core started on a library from the helper passes.
    let helper = "let root = library_in(&scratch, \"a\"); let core = Core::start(config);";
    assert_eq!(problems("tests/a.rs", helper), Vec::<String>::new());
    // The start that takes a watcher of its own is held to the same rule.
    let found = problems(
        "tests/bypass_core.rs",
        &BYPASS_CORE.replace(
            "Core::start(config)",
            "Core::start_with_watch(config, s, l)",
        ),
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("makes a path with PathBuf::from")),
        "{found:?}"
    );
}

/// A test that never ran and only named a library of its own, as someone could write it by
/// accident.
const BYPASS: &str = r#"
mod common;
use arbor_core::db::with_connection;
fn by_accident(log: &LogWriter) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    let _ = with_connection(&home.join("Arbor"), log, |_| Ok(()));
    let _ = with_connection(std::path::Path::new("/Users/someone/Documents/Arbor"), log, |_| Ok(()));
}
"#;

#[test]
fn the_scan_refuses_each_way_to_name_a_library_of_ones_own_and_passes_the_helper() {
    let helper = "let log = capture_log().0; let root = library_in(&scratch, \"a\"); \
                  with_connection(&root, &log, f);";
    let refused: [(&str, String); 16] = [
        ("tests/bypass.rs", BYPASS.to_string()),
        (
            "tests/a.rs",
            format!("{helper} let h = std::env::var_os(\"HOME\");"),
        ),
        ("tests/a.rs", format!("{helper} let h = \"$HOME/Arbor\";")),
        ("tests/a.rs", format!("{helper} let h = dirs::home_dir();")),
        (
            "tests/a.rs",
            format!("{helper} let t = std::env::temp_dir().join(\"lib\");"),
        ),
        ("tests/a.rs", format!("{helper} use std::env::temp_dir;")),
        (
            "tests/a.rs",
            format!("{helper} let c = std::env::current_dir();"),
        ),
        (
            "tests/a.rs",
            format!("{helper} let p = \"/Users/me/Arbor\";"),
        ),
        (
            "tests/a.rs",
            format!("{helper} let p = \"/home/me/Arbor\";"),
        ),
        ("tests/a.rs", format!("{helper} let p = \"/tmp/lib\";")),
        ("tests/a.rs", format!("{helper} let p = \"/var/tmp/lib\";")),
        (
            "tests/a.rs",
            format!("{helper} let p = \"/Volumes/Disk/lib\";"),
        ),
        ("tests/a.rs", format!("{helper} let p = \"~/Arbor\";")),
        (
            "tests/a.rs",
            format!("{helper} let p = Path::new(\"lib\");"),
        ),
        (
            "tests/a.rs",
            format!("{helper} let p = PathBuf::from(name);"),
        ),
        // A source of the crate with a temp folder of its own.
        (
            "src/db.rs",
            "fn temp_dir() -> PathBuf { std::env::temp_dir() } fn with_connection() {}".to_string(),
        ),
    ];
    for (name, source) in &refused {
        assert!(works_on_libraries(source), "{name}: {source}");
        assert!(!problems(name, source).is_empty(), "passed: {source}");
    }
    // A test with no helper at all.
    assert!(!problems(
        "tests/a.rs",
        "with_connection(&root, &log, f); // arbor_core::db"
    )
    .is_empty());

    let passed = [
        (
            "tests/a.rs",
            "let root = library_in(&scratch, \"a\"); let d = root.join(\".arbor\"); \
             let b = scratch.dir.path().join(\"bin\"); \
             let s = root.with_file_name(\"b\"); let q = \"SELECT 1 FROM jobs\"; \
             let n = \"a..b\"; let m = \"...\"; let e = environment_free(&root); \
             // HOME, \"/tmp/x\", env!(\"X\") and temp_dir in a comment\n \
             with_connection(&root, &log, f);",
        ),
        // A unit test of the module itself may make a temporary folder to make a library in.
        (
            "src/db.rs",
            "fn with_connection() {} fn f(p: &Path) { let s = \"/study/\"; let t = tempdir_free(p); \
             let d = tempfile::tempdir().unwrap(); }",
        ),
    ];
    for (name, source) in passed {
        assert!(works_on_libraries(source), "{name}: {source}");
        assert_eq!(problems(name, source), Vec::<String>::new(), "{source}");
    }
}

/// A test that reaches a library by the real home, through the module that opens and makes the
/// files under it, and never through `library_in`.
const BYPASS_REAL_HOME: &str = r#"
#![allow(dead_code)]
mod common;
fn by_accident() {
    let (log, _) = common::capture_log();
    let home = std::env::var_os(common::scratch_home::REAL_HOME_VAR).unwrap();
    let root: std::path::PathBuf = home.into();
    arbor_core::db::remove_stale_vector_index(&root.join("Arbor"), &log);
    let _ = rusqlite::Connection::open(arbor_core::db::db_path(&root.join("Arbor")));
}
"#;

/// A test that makes a library helper-fashion, and also gives the connection function the real
/// home and a root that is relative to wherever the test runs.
const BYPASS_RELATIVE: &str = r#"
#![allow(dead_code)]
mod common;
use arbor_core::db::with_connection;
use std::path::PathBuf;
fn by_accident(log: &LogWriter) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let real: PathBuf = std::env::var_os(common::scratch_home::REAL_HOME_VAR).unwrap().into();
    let _ = with_connection(&real.join("Documents/Arbor"), log, |_| Ok(()));
    let rel: &std::path::Path = "Arbor".as_ref();
    let _ = with_connection(rel, log, |_| Ok(()));
}
"#;

#[test]
fn the_scan_reads_every_source_that_names_the_database_module_or_sqlite() {
    let read = [
        "use arbor_core::db::db_path;",
        "let p = arbor_core::db::arbor_dir(&root);",
        "use arbor_core::{ApiError, db};",
        "use arbor_core::{ApiError, db::{arbor_dir, BUSY_TIMEOUT}};",
        "use arbor_core::{ApiError, other::{a, b}, db};",
        "use arbor_core::{\n    ApiError,\n    db,\n};",
        "use rusqlite::Connection;",
        "let c = rusqlite::Connection::open_in_memory();",
        "use arbor_core::db::with_connection as run_call;",
        "use arbor_core::{ApiError, db as store};",
        "use arbor_core::{ApiError, other::{a, b}, db as store, c};",
        "use arbor_core::db::*;",
        "use arbor_core::db; fn f() { db::with_connection(r, l, g) }",
        "fn f() { with_connection(r, l, g) }",
        "use common::second_process::Other;",
        "use common::{second_process, Scratch};",
        BYPASS_REAL_HOME,
        BYPASS_RELATIVE,
    ];
    for source in read {
        assert!(works_on_libraries(source), "not read: {source}");
    }
    let not_read = [
        "use arbor_core::{ApiError, Level};",
        "// arbor_core::db and rusqlite\nlet s = \"rusqlite arbor_core::db\";",
        "pub mod second_process;",
        "let db = 1; let rusqlite_like = 2; use arbor_core::{ApiError, database};",
    ];
    for source in not_read {
        assert!(!works_on_libraries(source), "read: {source}");
    }
}

#[test]
fn the_scan_refuses_the_real_home_and_a_relative_root_with_its_own_reason() {
    let helper = "let log = capture_log().0; let root = library_in(&scratch, \"a\"); \
                  with_connection(&root, &log, f);";
    let refused: [(&str, String, &str); 20] = [
        (
            "tests/a.rs",
            format!("{helper} let h = common::scratch_home::REAL_HOME_VAR;"),
            "names REAL_HOME_VAR",
        ),
        (
            "tests/a.rs",
            format!(
                "{helper} let h = std::env::var_os(\"{}\");",
                common::scratch_home::REAL_HOME_VAR
            ),
            "reads the real home",
        ),
        (
            "src/search.rs",
            "fn f() { let h = REAL_HOME_VAR; } use rusqlite::Connection;".to_string(),
            "names REAL_HOME_VAR",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: &Path = \"Arbor\".as_ref();"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf = \"Arbor\".into();"),
            "makes a path from a literal with .into(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p = \"Arbor\".parse::<PathBuf>().unwrap();"),
            "makes a path from a literal with .parse",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf = r#\"Arbor\"#.into();"),
            "makes a path from a literal with .into(",
        ),
        (
            "tests/a.rs",
            format!("{helper} with_connection(\"Arbor\".as_ref(), &log, f);"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf =\n    \"Arbor\"\n        .into();"),
            "makes a path from a literal with .into(",
        ),
        // A string made of a literal first.
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf = String::from(\"tests\").into();"),
            "makes a path from a literal with .into(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf = \"tests\".to_string().into();"),
            "makes a path from a literal with .into(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: &Path = \"tests\".to_owned().as_ref();"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: PathBuf = format!(\"lib-{{}}\", name(n)).into();"),
            "makes a path from a literal with .into(",
        ),
        // Each call that takes a library's root, and each type of paths.
        (
            "tests/a.rs",
            format!("{helper} let p: &OsStr = \"Arbor\".as_ref();"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let p: OsString = \"Arbor\".into();"),
            "makes a path from a literal with .into(",
        ),
        (
            "tests/a.rs",
            format!("{helper} search_documents(\"Arbor\".as_ref(), &log, \"q\", 10);"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let d = db_path(\"Arbor\".as_ref());"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} let d = arbor_dir(\"Arbor\".as_ref());"),
            "makes a path from a literal with .as_ref(",
        ),
        (
            "tests/a.rs",
            format!("{helper} remove_stale_vector_index(\"Arbor\".as_ref(), &log);"),
            "makes a path from a literal with .as_ref(",
        ),
        // The two samples that began as probes: refused for the home and for the relative root.
        (
            "tests/bypass_a.rs",
            BYPASS_REAL_HOME.to_string(),
            "names REAL_HOME_VAR",
        ),
    ];
    for (name, source, reason) in &refused {
        assert!(works_on_libraries(source), "{name}: {source}");
        let found = problems(name, source);
        assert!(
            found.iter().any(|f| f.contains(reason)),
            "{source}\nwas not refused for `{reason}`: {found:?}"
        );
    }
    let found = problems("tests/bypass_b.rs", BYPASS_RELATIVE);
    for reason in [
        "names REAL_HOME_VAR",
        "makes a path from a literal with .as_ref(",
    ] {
        assert!(
            found.iter().any(|f| f.contains(reason)),
            "the relative-root sample was not refused for `{reason}`: {found:?}"
        );
    }

    // A literal made into a string or a number is no path.
    let passed = format!(
        "{helper} let q: String = \"mitosis\".into(); let n = \"5\".parse::<u64>().unwrap(); \
         let cases = [(\"AND\".into(), 2)]; let m = \"a\".as_ref(); let s: PathBuf = other.into(); \
         let o: PathBuf = other_name(\"a\").into(); \
         search_documents(&root, &log, &q, 10);"
    );
    assert_eq!(problems("tests/a.rs", &passed), Vec::<String>::new());
}

/// A test that reads a variable of the environment as a folder, as someone could write it by
/// accident.
const BYPASS_ENVIRONMENT: &str = r#"
#![allow(dead_code)]
mod common;
use arbor_core::search::search_documents;
fn by_accident() {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let log = common::capture_log().0;
    let root: std::path::PathBuf = std::env::var_os("ARBOR_LIBRARY").unwrap().into();
    let _ = search_documents(&root, &log, "q", 20);
}
"#;

#[test]
fn the_scan_refuses_a_path_from_the_top_of_the_disk_however_it_is_spelled() {
    let helper = "let root = library_in(&scratch, \"a\"); with_connection(&root, &log, f);";
    for path in [
        "/Users/me/Arbor",
        "/users/me/Arbor",
        "/Users",
        "/System/Volumes/Data/Users/me/Arbor",
        "/private/tmp/lib",
        "/opt/lib",
        "~/Arbor",
        "~",
    ] {
        let test = format!("{helper} let p = root.join(\"{path}\");");
        assert_eq!(
            problems("tests/a.rs", &test),
            [format!("tests/a.rs has the path \"{path}\"")]
        );
        if path != "/opt/lib" {
            let source = format!("fn with_connection() {{}} fn f() {{ g(\"{path}\"); }}");
            assert_eq!(
                problems("src/a.rs", &source),
                [format!("src/a.rs has the path \"{path}\"")]
            );
        }
    }
    // The second process on a database file of one's own.
    let other = "use common::second_process::Other; fn t() { \
                 let root = library_in(&scratch, \"a\"); \
                 Other::new(&scratch).insert(&root.join(\"/Users/me/arbor.db\"), \"x\"); }";
    assert!(works_on_libraries(other));
    assert!(!problems("tests/a.rs", other).is_empty());
    // A trailing slash is no path, and a source has text with slashes that is none.
    let slash = format!("{helper} let p = spelled(&root, \"/\");");
    assert_eq!(problems("tests/a.rs", &slash), Vec::<String>::new());
    let source = "fn with_connection() {} fn f() { g(\"/study/\"); g(\"/variable\"); }";
    assert_eq!(problems("src/a.rs", source), Vec::<String>::new());
}

#[test]
fn the_scan_refuses_the_environment_a_way_up_and_a_temporary_folder_with_its_own_reason() {
    let helper = "mod common; use arbor_core::search::search_documents; \
                  fn t() { let s = common::Scratch::new(); let _ok = common::library_in(&s, \"fine\"); \
                  let log = common::capture_log().0; ";
    let refused: [(&str, String, &str); 9] = [
        // A folder of the build, as a library of the checkout.
        (
            "tests/c1.rs",
            format!(
                "{helper} let fixture: &std::path::Path = env!(\"CARGO_MANIFEST_DIR\").as_ref(); \
                 let _ = search_documents(&fixture.join(\"tests/fixtures/library\"), &log, \"q\", 20); }}"
            ),
            "names env",
        ),
        (
            "tests/c1.rs",
            format!(
                "{helper} let fixture = option_env!(\"CARGO_MANIFEST_DIR\").unwrap(); \
                 let _ = search_documents(fixture.as_ref(), &log, \"q\", 20); }}"
            ),
            "names option_env",
        ),
        // The same in a unit test of a source of the crate.
        (
            "src/search.rs",
            "fn search_documents() {} #[cfg(test)] mod t { use std::path::Path; fn f() { \
             let _ = crate::db::with_connection(Path::new(env!(\"CARGO_MANIFEST_DIR\")), &log, |_| Ok(())); } }"
                .to_string(),
            "names env",
        ),
        // A variable read as a folder.
        (
            "tests/c5.rs",
            BYPASS_ENVIRONMENT.to_string(),
            "names env",
        ),
        (
            "tests/c5.rs",
            format!("{helper} use std::env; let _ = env::vars(); let _ = search_documents(&_ok, &log, \"q\", 20); }}"),
            "names env",
        ),
        // A way up out of the scratch folder.
        (
            "tests/c6.rs",
            format!(
                "{helper} let up = _ok.join(\"../../../../../..\"); \
                 let _ = search_documents(&up, &log, \"q\", 20); }}"
            ),
            "goes up a folder with \"..\"",
        ),
        (
            "tests/c6.rs",
            format!("{helper} let up = _ok.join(\"..\"); let _ = search_documents(&up, &log, \"q\", 20); }}"),
            "goes up a folder with \"..\"",
        ),
        (
            "src/search.rs",
            "fn search_documents() {} fn f(root: &Path) { let p = root.join(\"a/../b\"); }".to_string(),
            "goes up a folder with \"..\"",
        ),
        // A temporary folder of the test's own, in place of `library_in`.
        (
            "tests/c2.rs",
            format!(
                "{helper} let dir = tempfile::tempdir().unwrap(); \
                 let _ = arbor_core::db::with_connection(dir.path(), &log, |_| Ok(())); }}"
            ),
            "makes a path with tempfile::",
        ),
    ];
    for (name, source, reason) in &refused {
        assert!(works_on_libraries(source), "{name}: {source}");
        let found = problems(name, source);
        assert!(
            found.iter().any(|f| f.contains(reason)),
            "{source}\nwas not refused for `{reason}`: {found:?}"
        );
    }
    // A path with dots in a name, or a name that only holds the letters, is no way up or out.
    let passed = format!(
        "{helper} let a = _ok.join(\"archive..zip\"); let b = _ok.join(\"...\"); \
         let environment = 1; let _ = search_documents(&a, &log, \"q\", 20); }}"
    );
    assert_eq!(problems("tests/a.rs", &passed), Vec::<String>::new());
}

#[test]
fn sources_that_use_the_member_files_make_their_libraries_with_the_helper() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files_under(&manifest.join("tests"), &mut files);
    rust_files_under(&manifest.join("src"), &mut files);
    let mut users = Vec::new();
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(manifest).unwrap().display().to_string();
        let source = fs::read_to_string(&file).unwrap();
        if !uses_the_member_files(&source) {
            continue;
        }
        found.extend(problems(&name, &source));
        users.push(name);
    }
    assert!(found.is_empty(), "{found:#?}");
    // The scan reads the sources that matter, so a source that stopped being read is noticed.
    for expected in [
        "src/chat_threads.rs",
        "src/reading_state.rs",
        "src/course_meta.rs",
        "src/usage_log.rs",
        "src/library_paths.rs",
        "src/lecture_env.rs",
        "src/source_flags.rs",
        "src/import/mod.rs",
        "tests/chat_threads.rs",
        "tests/reading_state.rs",
        "tests/course_meta.rs",
        "tests/usage_log.rs",
        "tests/library_paths.rs",
        "tests/lecture_env.rs",
        "tests/library_write_failures.rs",
        "tests/tauri_files.rs",
        "tests/source_flags.rs",
        "tests/import_sources.rs",
        "tests/import_failures.rs",
        "tests/import_picked.rs",
        "tests/import_write_fails.rs",
        "tests/api_import_real.rs",
    ] {
        assert!(
            users.iter().any(|user| user == expected),
            "the scan does not read {expected}: {users:?}"
        );
    }
}

/// A test of the chat threads that names a library of its own, as someone could write it by
/// accident: the folder is not one `library_in` made.
const BYPASS_MEMBER_FILES: &str = r#"
mod common;
use arbor_core::chat_threads::ChatThreads;
fn by_accident(threads: &ChatThreads) {
    let s = common::Scratch::new();
    let _ok = common::library_in(&s, "fine");
    let mine = std::env::temp_dir().join("my-library");
    let _ = threads.list(&mine, "Biology");
    let elsewhere = std::path::PathBuf::from("/Users/someone/Documents/Arbor");
    let _ = threads.create(&elsewhere, "Biology", "ask");
}
"#;

#[test]
fn the_scan_reads_a_test_of_the_member_files_and_refuses_a_library_of_its_own() {
    for word in MEMBER_FILE_WORDS {
        let source = format!("fn f() {{ let _ = {word}; }}");
        assert!(works_on_libraries(&source), "not read: {source}");
    }
    // The modules and what they are reached by, named here on their own, so that a word dropped
    // from the list above is noticed.
    for word in [
        "chat_threads",
        "reading_state",
        "course_meta",
        "usage_log",
        "library_paths",
        "lecture_env",
        "atomic_file",
        "ChatThreads",
        "ReadingState",
        "LectureEnv",
        "LibraryCommand",
        "UserArea",
        "source_flags",
        "SourceFlags",
        "FlagsFile",
        "LazyFlags",
        "import_sources",
        "ImportChoice",
    ] {
        let source = format!("fn f() {{ let _ = {word}; }}");
        assert!(works_on_libraries(&source), "not read: {source}");
    }
    for not_read in [
        "// ChatThreads and read_course_meta\nlet s = \"chat_threads reading_state\";",
        "let my_chat_threads = 1; let usage_logs = 2;",
        "pub mod chat_threads; pub mod reading_state; pub mod atomic_file;",
        "pub use chat_threads::ChatThreads; pub use reading_state::ReadingState;",
    ] {
        assert!(!works_on_libraries(not_read), "read: {not_read}");
    }
    assert!(works_on_libraries(BYPASS_MEMBER_FILES));
    let found = problems("tests/bypass_member_files.rs", BYPASS_MEMBER_FILES);
    for expected in [
        "names temp_dir",
        "names env",
        "makes a path with PathBuf::from",
        "has the path \"/Users/someone",
    ] {
        assert!(
            found.iter().any(|f| f.contains(expected)),
            "{expected}: {found:?}"
        );
    }
    // A test of the member files with its library from the helper passes.
    let helper =
        "let root = library_in(&scratch, \"a\"); let threads = ChatThreads { names, clock }; \
                  let _ = threads.list(&root, \"Biology\");";
    assert_eq!(problems("tests/a.rs", helper), Vec::<String>::new());
}

/// Words that show a source uses the pending-writes store, whose file is the owner's grades: a test
/// that opens it puts it in a folder of its `Scratch`, by the same rules as a library.
const STORE_WORDS: [&str; 2] = ["PendingWrites", "pending_writes"];

#[test]
fn tests_that_use_the_pending_writes_store_open_it_in_a_folder_of_their_scratch() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files_under(&manifest.join("tests"), &mut files);
    let mut users = Vec::new();
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(manifest).unwrap().display().to_string();
        let source = fs::read_to_string(&file).unwrap();
        // The scan's own planted texts and tables name the words in strings, which are blanked.
        if !names_any(&source, &STORE_WORDS) {
            continue;
        }
        found.extend(store_problems(&name, &source));
        users.push(name);
    }
    assert!(found.is_empty(), "{found:#?}");
    assert!(
        users.iter().any(|user| user == "tests/pending_writes.rs"),
        "the scan does not read the tests of the store: {users:?}"
    );
}

/// A test that opens the store in the owner's own settings folder, as someone could write it by
/// accident.
const BYPASS_STORE: &str = r#"
mod common;
use arbor_core::PendingWrites;

fn by_accident(log: Arc<LogWriter>) {
    let theirs = PathBuf::from("/Users/someone/Library/Application Support/arbor/rune-pending-writes.json");
    let store = PendingWrites::open(theirs, log);
}
"#;

#[test]
fn the_scan_refuses_a_pending_writes_file_of_ones_own_and_passes_one_in_the_scratch_folder() {
    assert!(names_any(BYPASS_STORE, &STORE_WORDS));
    let found = store_problems("tests/bypass.rs", BYPASS_STORE);
    for reason in [
        "makes a path with PathBuf::from",
        "has the path \"/Users/someone",
        "no `Scratch` folder",
    ] {
        assert!(
            found.iter().any(|f| f.contains(reason)),
            "{reason}: {found:?}"
        );
    }
    // The environment's folders are no better.
    let temp = "mod common;\nfn f(log: Arc<LogWriter>) { let s = Scratch::new(); \
                let _ = PendingWrites::open(std::env::temp_dir().join(\"p.json\"), log); }";
    let found = store_problems("tests/bypass.rs", temp);
    assert!(
        found.iter().any(|f| f.contains("names temp_dir")),
        "{found:?}"
    );
    assert!(found.iter().any(|f| f.contains("names env")), "{found:?}");
    // A folder of the scratch alone passes.
    let right = "let scratch = Scratch::new();\n\
                 let store = PendingWrites::open(scratch.dir.path().join(\"p.json\"), log);";
    assert_eq!(store_problems("tests/a.rs", right), Vec::<String>::new());
    // Mentions in comments, strings and a module declaration are no use of it.
    for not_read in [
        "// PendingWrites::open(path)\nlet s = \"pending_writes\";",
        "pub mod pending_writes;",
        "pub use pending_writes::PendingWrites;",
    ] {
        assert!(!names_any(not_read, &STORE_WORDS), "read: {not_read}");
    }
}

// --- the tests of the api ---------------------------------------------------------------------

#[test]
fn the_scan_reads_every_source_that_names_the_api() {
    let mut named = Vec::new();
    for (name, source) in workspace_sources() {
        if names_the_api(&code_only(&source)) {
            assert!(works_on_libraries(&source), "{name}");
            named.push(name);
        }
    }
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
            named.contains(&wanted),
            "the scan does not read {wanted}: {named:?}"
        );
    }
    for form in [
        "use arbor_core::api::library::open_folder;",
        "use arbor_core::{api, Core};",
        "use arbor_core::{Core, api::digests::list_digests};",
        "use arbor_core::{\n    Core,\n    api as functions,\n};",
        "use arbor_core::{events::{CoreEvent, EventSink}, api::{self, library::*}};",
        "use arbor_core::{\n    Core,\n    events::{CoreEvent, EventSink},\n    api::settings::{get_settings, save_settings},\n};",
        "pub use arbor_core::api::providers::check_auth;",
        "use ::arbor_core::{Core, api::search::search_knowledge};",
        // Nested groups that close together before the api item.
        "use arbor_core::{a::{b::{c, d}}, api::settings::get_settings};",
    ] {
        assert!(names_the_api(&code_only(form)), "passed: {form}");
    }
    assert!(!names_the_api(&code_only(
        "use arbor_core::{Core, apiary};"
    )));
    assert!(!names_the_api(&code_only(
        "// arbor_core::api::open_folder"
    )));
}

#[test]
fn an_api_function_given_a_library_outside_the_scratch_folder_is_refused_and_one_given_the_helpers_passes(
) {
    let head = "use arbor_core::api::library::{list_courses, ListCoursesArgs};\n\
                use common::{assert_library_is_scratch, library_in};\n";
    let wrong = [
        (
            "has the path",
            "list_courses(&run.core, ListCoursesArgs { root: \"/Users/me/Arbor\".into() });",
        ),
        (
            "has the path",
            "list_courses(&run.core, ListCoursesArgs { root: \"~/Arbor\".to_string() });",
        ),
        (
            "makes a path with PathBuf::from",
            "let root = PathBuf::from(spelled_root); list_courses(&run.core, ListCoursesArgs { root: text(&root) });",
        ),
        (
            "makes a path with Path::new",
            "let root = Path::new(here); list_courses(&run.core, ListCoursesArgs { root: text(root) });",
        ),
        (
            "goes up a folder",
            "list_courses(&run.core, ListCoursesArgs { root: \"lib/../../other\".into() });",
        ),
        (
            "names temp_dir",
            "let root = std::env::temp_dir().join(\"lib\"); list_courses(&run.core, ListCoursesArgs { root: text(&root) });",
        ),
    ];
    for (what, sample) in wrong {
        let source = format!("{head}{sample}");
        assert!(works_on_libraries(&source), "{sample}");
        let found = problems("tests/an_api_test.rs", &source);
        assert!(
            found.iter().any(|p| p.contains(what)),
            "missed {what:?} in {sample}: {found:?}"
        );
    }
    // A source that calls the api and never makes its library with the helper is refused too.
    let found = problems(
        "tests/an_api_test.rs",
        "use arbor_core::api::library::list_courses;\nlist_courses(&run.core, args);",
    );
    assert!(
        found.iter().any(|p| p.contains("never makes or checks")),
        "{found:?}"
    );
    let right = format!(
        "{head}let root = library_in(&run.scratch, \"lib\");\n\
         list_courses(&run.core, ListCoursesArgs {{ root: text(&root) }});"
    );
    assert!(works_on_libraries(&right));
    assert_eq!(
        problems("tests/an_api_test.rs", &right),
        Vec::<String>::new()
    );
}
