//! Naming sources after their lectures and renaming a lecture against the real Python worker,
//! under a scratch `HOME` with stand-ins for the provider CLIs in it, on libraries of the scratch
//! folder: what is moved, flagged, committed and told, what a name that fails the path check
//! leaves, and a source that fails next to one that is named. None starts a provider CLI, which
//! the stand-ins would show.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::python::PythonBridge;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{Core, ErrorKind, MemorySecretStore};
use common::real::{Home, Library, COURSE};
use common::{assert_library_is_scratch, test_config};
use core_support::{Events, FakeWatch};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
const LECTURE: &str = "digests/x.md";
const OTHER_LECTURE: &str = "digests/y.md";
const GONE_LECTURE: &str = "digests/z.md";
const SOURCE: &str = "course/sources/s.txt";
const OTHER_SOURCE: &str = "course/sources/other.txt";
const GONE_SOURCE: &str = "course/sources/gone.txt";

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn put(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn flagged() -> Value {
    json!({"auto_name": true, "rebuild": false, "replace_pending": false})
}

/// A library whose class has three lectures, each from a source of its own: "Cells" (`s.txt`),
/// "Intro... part 2" (`other.txt`), whose title makes a name that fails the path check, and
/// "Gone" (`gone.txt`), whose file is not there. A second class has a manifest nobody can read, with
/// a source in it. Committed; the flags are this machine's own and are not.
fn world(title_of_second: &str, flags: Value) -> (Home, Library, Arc<Core>) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let root = library.root.clone();
    git(&root, &["config", "user.email", ME]);
    git(&root, &["config", "user.name", "T"]);
    put(&root, "course/digests/x.md", "# Cells\n\nBody.\n");
    put(
        &root,
        "course/digests/y.md",
        &format!("# {title_of_second}\n\nBody.\n"),
    );
    put(&root, "course/digests/z.md", "# Gone\n\nBody.\n");
    put(&root, SOURCE, "cells notes\n");
    put(&root, OTHER_SOURCE, "other notes\n");
    put(
        &root,
        "course/arbor-course.json",
        &json!({"version": 1, "records": [
            {"digest_file": LECTURE, "source_path": SOURCE},
            {"digest_file": OTHER_LECTURE, "source_path": OTHER_SOURCE},
            {"digest_file": GONE_LECTURE, "source_path": GONE_SOURCE},
        ]})
        .to_string(),
    );
    put(&root, "Broken/a.pdf", "pdf");
    put(&root, "Broken/arbor-course.json", "{not json");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "library"]);
    put(
        &root,
        &format!(".arbor/users/{ME}/local/source-flags.json"),
        &flags.to_string(),
    );
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home.home).without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts");
    (home, library, core)
}

fn only_the_sign_in_check(home: &Home) {
    let calls = home.cli_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.starts_with("codex login status |")),
        "a provider CLI was started: {calls:?}"
    );
}

/// What git says is changed or new outside this machine's own folder and the search index.
fn dirty(root: &Path) -> Vec<String> {
    git(root, &["status", "--porcelain", "--untracked-files=all"])
        .lines()
        .filter(|line| {
            !line.split('/').any(|part| part == "local") && !line.ends_with(".arbor/arbor.db")
        })
        .map(|line| line.trim().to_string())
        .collect()
}

fn flags(root: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(root.join(format!(".arbor/users/{ME}/local/source-flags.json"))).unwrap(),
    )
    .unwrap()
}

fn names(root: &str) -> ApplyAutoNamesArgs {
    ApplyAutoNamesArgs { root: root.into() }
}

fn rename(root: &str, title: &str) -> RenameLectureArgs {
    RenameLectureArgs {
        root: root.into(),
        course: COURSE.into(),
        digest: LECTURE.into(),
        title: title.into(),
    }
}

fn log_lines(home: &Home, needle: &str) -> Vec<String> {
    fs::read_to_string(home.scratch.log_path())
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_string)
        .collect()
}

#[test]
fn a_flagged_source_gets_the_name_of_its_lectures_title_and_the_move_is_one_commit() {
    let (home, library, core) = world("Other", json!({SOURCE: flagged()}));

    let done = apply_auto_names(&core, names(&library.root())).unwrap();

    assert_eq!(
        done,
        AutoNamesResult {
            moves: vec![SourceMove {
                from: SOURCE.into(),
                to: "course/sources/Cells.txt".into()
            }],
            failures: Vec::new(),
        }
    );
    let root = &library.root;
    assert!(!root.join(SOURCE).exists());
    assert_eq!(
        fs::read(root.join("course/sources/Cells.txt")).unwrap(),
        b"cells notes\n"
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(root.join("course/arbor-course.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["records"][0]["source_path"],
        "course/sources/Cells.txt"
    );
    assert_eq!(flags(root), json!({}));
    assert_eq!(
        git(root, &["log", "-1", "--format=%s"]),
        "lecture: name course/sources/Cells.txt after its title"
    );
    assert_eq!(dirty(root), Vec::<String>::new());
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_name_the_path_check_refuses_is_skipped_with_a_log_line_and_the_others_are_named() {
    let (home, library, core) = world(
        "Intro... part 2",
        json!({SOURCE: flagged(), OTHER_SOURCE: flagged()}),
    );
    let before = git(&library.root, &["rev-list", "--count", "HEAD"]);

    let done = apply_auto_names(&core, names(&library.root())).unwrap();

    assert_eq!(
        done.moves,
        [SourceMove {
            from: SOURCE.into(),
            to: "course/sources/Cells.txt".into()
        }]
    );
    assert!(done.failures.is_empty(), "{:?}", done.failures);
    let root = &library.root;
    // The refused source keeps its file, its place in the manifest and nothing is committed for it.
    assert_eq!(fs::read(root.join(OTHER_SOURCE)).unwrap(), b"other notes\n");
    let manifest: Value =
        serde_json::from_slice(&fs::read(root.join("course/arbor-course.json")).unwrap()).unwrap();
    assert_eq!(manifest["records"][1]["source_path"], OTHER_SOURCE);
    assert_eq!(flags(root), json!({}), "its flag is cleared");
    assert_eq!(
        git(root, &["rev-list", "--count", "HEAD"])
            .parse::<u32>()
            .unwrap(),
        before.parse::<u32>().unwrap() + 1,
        "one commit, for the source that was named"
    );
    let lines = log_lines(&home, "path check");
    assert_eq!(lines.len(), 1, "{lines:?}");
    for secret in ["Intro", "part 2", "other.txt", "Cells"] {
        assert!(!lines[0].contains(secret), "{secret}: {}", lines[0]);
    }
    assert_eq!(dirty(root), Vec::<String>::new());
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_source_that_fails_is_told_next_to_the_one_that_is_named_and_a_file_that_is_gone_is_cleared() {
    let (home, library, core) = world(
        "Other",
        json!({SOURCE: flagged(), GONE_SOURCE: flagged(), "Broken/a.pdf": flagged()}),
    );

    let done = apply_auto_names(&core, names(&library.root())).unwrap();

    assert_eq!(
        done.moves,
        [SourceMove {
            from: SOURCE.into(),
            to: "course/sources/Cells.txt".into()
        }]
    );
    assert_eq!(done.failures.len(), 1, "{:?}", done.failures);
    assert!(
        done.failures[0].starts_with("Couldn't name Broken/a.pdf after its title: "),
        "{:?}",
        done.failures
    );
    // The failed source keeps its flag so the next run tries it again; the one whose file is gone
    // has it cleared; the named one has it cleared too.
    assert_eq!(flags(&library.root), json!({"Broken/a.pdf": flagged()}));
    assert_eq!(dirty(&library.root), Vec::<String>::new());

    // Nothing left to name but the failure: an error that carries its line.
    let error = apply_auto_names(&core, names(&library.root())).unwrap_err();
    assert!(
        error
            .message
            .starts_with("Couldn't name Broken/a.pdf after its title: "),
        "{error:?}"
    );
    assert_eq!(flags(&library.root), json!({"Broken/a.pdf": flagged()}));
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_lecture_is_renamed_with_its_source_and_the_title_is_cleaned_as_the_worker_cleans_it() {
    let (home, library, core) = world("Other", json!({}));

    let done = rename_lecture(&core, rename(&library.root(), "  Fresh   Title ")).unwrap();

    assert_eq!(done.title, "Fresh Title");
    assert!(done.source_renamed);
    assert_eq!(
        done.source_path.as_deref(),
        Some("course/sources/Fresh Title.txt")
    );
    assert!(done.commit.is_some());
    let root = &library.root;
    assert_eq!(
        fs::read(root.join("course/sources/Fresh Title.txt")).unwrap(),
        b"cells notes\n"
    );
    assert!(fs::read_to_string(root.join("course/digests/x.md"))
        .unwrap()
        .starts_with("# Fresh Title\n"));
    assert_eq!(dirty(root), Vec::<String>::new());
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_title_whose_file_name_the_path_check_refuses_renames_the_lecture_and_keeps_the_source_name() {
    let (home, library, core) = world("Other", json!({}));

    let done = rename_lecture(&core, rename(&library.root(), "Intro... part 2")).unwrap();

    assert_eq!(done.title, "Intro... part 2");
    assert!(!done.source_renamed);
    let root = &library.root;
    assert_eq!(fs::read(root.join(SOURCE)).unwrap(), b"cells notes\n");
    assert!(fs::read_to_string(root.join("course/digests/x.md"))
        .unwrap()
        .starts_with("# Intro... part 2\n"));
    let lines = log_lines(&home, "path check");
    assert_eq!(lines.len(), 1, "{lines:?}");
    for secret in ["Intro", "part 2", "s.txt", "Cells"] {
        assert!(!lines[0].contains(secret), "{secret}: {}", lines[0]);
    }
    assert_eq!(dirty(root), Vec::<String>::new());
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_title_that_starts_with_a_dash_is_the_lectures_title_and_no_option_of_the_worker() {
    let (home, library, core) = world("Other", json!({}));

    let done = rename_lecture(&core, rename(&library.root(), "-v Dash")).unwrap();

    assert_eq!(done.title, "-v Dash");
    assert!(fs::read_to_string(library.root.join("course/digests/x.md"))
        .unwrap()
        .starts_with("# -v Dash\n"));
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_viewer_of_a_shared_library_is_refused_both_and_nothing_changes() {
    let (home, library, core) = world("Other", json!({SOURCE: flagged()}));
    put(
        &library.root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": [
            {"email": "o@x.org", "role": "owner"},
            {"email": ME, "role": "viewer"},
        ]})
        .to_string(),
    );
    let before = common::tree_of(&library.root);

    let error = apply_auto_names(&core, names(&library.root())).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, VIEWER_WRITE_DENIED)
    );
    let error = rename_lecture(&core, rename(&library.root(), "Fresh")).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, VIEWER_WRITE_DENIED)
    );

    assert_eq!(common::tree_of(&library.root), before);
    only_the_sign_in_check(&home);
    core.shutdown();
}
