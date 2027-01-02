//! Replace, New lecture and Keep progress against the real Python worker, under a scratch `HOME`
//! with stand-ins for the provider CLIs in it, on libraries of the scratch folder: what Replace
//! removes and commits, what a split moves and flags, and that the flags Keep progress writes are
//! the ones the worker's `source_flags.py` reads. None starts a provider CLI, which the stand-ins
//! would show.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::api::digests::{
    read_reading_state, write_reading_state, ReadReadingStateArgs, WriteReadingStateArgs,
};
use arbor_core::python::PythonBridge;
use arbor_core::{Core, MemorySecretStore};
use common::real::{worker_project, Home, Library, COURSE};
use common::standin::{sh, with_sh_worker, write_exec};
use common::{assert_library_is_scratch, test_config};
use core_support::{Events, FakeWatch};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
const PROMPT: Duration = Duration::from_secs(120);
const LECTURE: &str = "digests/x.md";
const OTHER_LECTURE: &str = "digests/y.md";
const SOURCE: &str = "course/sources/notes.txt";
const OTHER_SOURCE: &str = "course/sources/other.txt";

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

fn card(id: &str, digest: &str) -> Value {
    json!({"id": id, "front": format!("Front {id}"), "back": format!("Back {id}"), "tags": [],
           "source": {"digest": digest, "heading": "Cells"}})
}

fn question(id: &str, digest: &str) -> Value {
    json!({"id": id, "type": "multiple_choice", "prompt": format!("Prompt {id}?"),
           "choices": ["a", "b", "c", "d"], "answer_index": 0, "explanation": "Because.",
           "source": {"digest": digest, "heading": "Cells"}})
}

fn put(root: &Path, relative: &str, value: &Value) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_string_pretty(value).unwrap() + "\n").unwrap();
}

/// A library whose class has two lectures, each from one source that is in the library, with
/// cards, questions and the user's progress for both, committed. The first source is flagged
/// `replace_pending`, as it is after an import that confirmed a Replace.
fn world() -> (Home, Library, Arc<Core>) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let root = library.root.clone();
    git(&root, &["config", "user.email", ME]);
    git(&root, &["config", "user.name", "T"]);
    fs::write(root.join(SOURCE), "new notes\n").unwrap();
    fs::write(root.join(OTHER_SOURCE), "other notes\n").unwrap();
    fs::write(root.join(COURSE).join(OTHER_LECTURE), "# Other\n").unwrap();
    put(
        &root,
        "course/arbor-course.json",
        &json!({"version": 1, "records": [
            {"digest_file": LECTURE, "source_path": SOURCE},
            {"digest_file": OTHER_LECTURE, "source_path": OTHER_SOURCE},
        ]}),
    );
    put(
        &root,
        "course/study/flashcards.json",
        &json!({"schema_version": 1, "course": COURSE, "cards": [
            card("c1", LECTURE), card("c2", LECTURE), card("c3", OTHER_LECTURE)]}),
    );
    put(
        &root,
        "course/study/quiz.json",
        &json!({"schema_version": 1, "course": COURSE, "questions": [
            question("q1", LECTURE), question("q2", OTHER_LECTURE)]}),
    );
    put(
        &root,
        &format!(".arbor/users/{ME}/{COURSE}/progress.json"),
        &json!({"schema_version": 1, "course": COURSE, "cards": {
            "c1": {"seen": 3, "correct": 3, "wrong": 0, "due_at": null, "interval_days": 6.0,
                   "ease": 2.5, "source": {"digest": LECTURE, "heading": null}}},
            "questions": {}}),
    );
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "library"]);
    // The flags are this machine's own and are not committed.
    put(
        &root,
        &format!(".arbor/users/{ME}/local/source-flags.json"),
        &json!({SOURCE: {"auto_name": false, "rebuild": false, "replace_pending": true}}),
    );
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home.home).without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts");
    (home, library, core)
}

/// The one call a stand-in CLI gets is the sign-in check Core makes when it starts; none of the
/// three functions starts a provider CLI.
fn only_the_sign_in_check(home: &Home) {
    let calls = home.cli_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.starts_with("codex login status |")),
        "a provider CLI was started: {calls:?}"
    );
}

/// What git says is changed or new outside this machine's own folder and the search index, which
/// is a cache the worker keeps up and never commits.
fn dirty(root: &Path) -> Vec<String> {
    git(root, &["status", "--porcelain"])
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

#[test]
fn replace_removes_a_lectures_cards_questions_progress_and_reading_state_and_commits_it() {
    let (home, library, core) = world();
    for digest in [
        format!("{COURSE}/{LECTURE}"),
        format!("{COURSE}/{OTHER_LECTURE}"),
    ] {
        write_reading_state(
            &core,
            WriteReadingStateArgs {
                root: library.root(),
                digest,
                fraction: 0.5,
            },
        )
        .unwrap();
    }

    let done = replace_lecture(
        &core,
        ReplaceLectureArgs {
            root: library.root(),
            course: COURSE.into(),
            digest: LECTURE.into(),
        },
    )
    .unwrap();

    assert_eq!(
        done,
        ReplaceLectureResult {
            digest_file: LECTURE.into(),
            removed: ReplaceRemoved {
                cards: 2,
                questions: 1,
                nodes: 0,
                progress: 1
            },
        }
    );
    let root = &library.root;
    let deck: Value =
        serde_json::from_slice(&fs::read(root.join("course/study/flashcards.json")).unwrap())
            .unwrap();
    let ids: Vec<&str> = deck["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["c3"], "only the other lecture's card is left");
    let quiz: Value =
        serde_json::from_slice(&fs::read(root.join("course/study/quiz.json")).unwrap()).unwrap();
    assert_eq!(quiz["questions"].as_array().unwrap().len(), 1);
    // The source goes back to a rebuild, and the work is one commit.
    assert_eq!(
        flags(root),
        json!({SOURCE: {"auto_name": false, "rebuild": true, "replace_pending": false}})
    );
    assert_eq!(
        git(root, &["log", "-1", "--format=%s"]),
        format!("lecture: replace {COURSE}/{LECTURE}")
    );
    assert_eq!(dirty(root), Vec::<String>::new());
    assert!(library
        .history()
        .iter()
        .any(|row| row["kind"] == "lecture_reset"));
    // Only the replaced lecture is unread.
    let read = read_reading_state(
        &core,
        ReadReadingStateArgs {
            root: library.root(),
        },
    )
    .unwrap();
    assert_eq!(
        read.into_keys().collect::<Vec<_>>(),
        [format!("{COURSE}/{OTHER_LECTURE}")]
    );
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn a_replace_the_worker_refuses_changes_no_study_file_flag_or_commit_and_says_the_workers_line() {
    let (home, library, core) = world();
    write_reading_state(
        &core,
        WriteReadingStateArgs {
            root: library.root(),
            digest: format!("{COURSE}/{LECTURE}"),
            fraction: 0.5,
        },
    )
    .unwrap();
    fs::remove_file(library.root.join(SOURCE)).unwrap();

    let error = replace_lecture(
        &core,
        ReplaceLectureArgs {
            root: library.root(),
            course: COURSE.into(),
            digest: LECTURE.into(),
        },
    )
    .unwrap_err();

    assert_eq!(
        error.message,
        "The lecture's source file isn't in the library. Import the new file before replacing the lecture."
    );
    assert_eq!(git(&library.root, &["log", "-1", "--format=%s"]), "library");
    // The reading entry goes once the repo lock is won and before the worker looks at the
    // lecture, so a Replace that is run again finds nothing to clear; the flag, the cards and the
    // history are as they were.
    let read = read_reading_state(
        &core,
        ReadReadingStateArgs {
            root: library.root(),
        },
    )
    .unwrap();
    assert!(!read.contains_key(&format!("{COURSE}/{LECTURE}")));
    assert_eq!(
        flags(&library.root),
        json!({SOURCE: {"auto_name": false, "rebuild": false, "replace_pending": true}})
    );
    let deck: Value = serde_json::from_slice(
        &fs::read(library.root.join("course/study/flashcards.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(deck["cards"].as_array().unwrap().len(), 3);
    assert!(library.history().is_empty());
    // Only the file the test removed differs from the commit.
    assert_eq!(dirty(&library.root), ["D course/sources/notes.txt"]);
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn split_moves_a_source_to_the_next_name_flags_it_and_commits_the_move() {
    let (home, library, core) = world();

    let moved = split_source(
        &core,
        SplitSourceArgs {
            root: library.root(),
            course: COURSE.into(),
            path: OTHER_SOURCE.into(),
        },
    )
    .unwrap();

    assert_eq!(
        moved,
        SourceMove {
            from: OTHER_SOURCE.into(),
            to: "course/sources/other-2.txt".into()
        }
    );
    let root = &library.root;
    assert!(!root.join(OTHER_SOURCE).exists());
    assert_eq!(
        fs::read(root.join("course/sources/other-2.txt")).unwrap(),
        b"other notes\n"
    );
    assert_eq!(
        flags(root)["course/sources/other-2.txt"],
        json!({"auto_name": true, "rebuild": false, "replace_pending": false})
    );
    assert_eq!(
        git(root, &["log", "-1", "--format=%s"]),
        "lecture: keep course/sources/other-2.txt as a new file"
    );
    assert_eq!(dirty(root), Vec::<String>::new());
    // A path that is no source of the class is the worker's own refusal.
    let error = split_source(
        &core,
        SplitSourceArgs {
            root: library.root(),
            course: COURSE.into(),
            path: "course/sources/nothing.txt".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.message, "Invalid path");
    only_the_sign_in_check(&home);
    core.shutdown();
}

/// A Python script that imports the worker's own `source_flags` module and runs one action.
const FLAGS_HELPER: &str = r#"
import json
import sys
from pathlib import Path

from arbor_worker import source_flags as sf

action, root = sys.argv[1], Path(sys.argv[2])
if action == "read":
    print(json.dumps({key: {"auto_name": v.auto_name, "rebuild": v.rebuild,
                            "replace_pending": v.replace_pending}
                      for key, v in sf.read_all(root).items()}))
elif action == "set":
    sf.update_flags(root, sys.argv[3], set=[sys.argv[4]])
    print("{}")
elif action == "canonical":
    text = sf.flags_path(root).read_text(encoding="utf-8")
    again = json.dumps(json.loads(text), indent=2, sort_keys=True) + "\n"
    print(json.dumps({"canonical": text == again, "moves": sf.moves_path(root).exists()}))
else:
    raise SystemExit("unknown action " + action)
"#;

fn flags_worker(home: &Home) -> PythonBridge {
    let dir = home.scratch.dir.path().join("flags-helper");
    let helper = write_exec(&dir, "flags.py", FLAGS_HELPER);
    let worker = sh(
        &dir,
        "flags-worker",
        &format!(
            "exec uv run --project '{}' python -I '{}' \"$@\"",
            worker_project().display(),
            helper.display()
        ),
    );
    with_sh_worker(PythonBridge::for_test(&home.scratch.root), &worker).without_serve()
}

fn ask(worker: &PythonBridge, args: &[&str]) -> Value {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    worker
        .run_json(&args, PROMPT)
        .unwrap_or_else(|error| panic!("the worker failed on {args:?}: {error:?}"))
}

#[test]
fn keep_progress_writes_the_flags_the_worker_reads_and_leaves_the_others_and_the_journal_alone() {
    let (home, library, core) = world();
    let worker = flags_worker(&home);
    let root = library.root();
    // The worker flags a second source and Arbor keeps the first one's progress: neither loses
    // what the other wrote.
    ask(&worker, &["set", &root, OTHER_SOURCE, "auto_name"]);

    keep_progress(
        &core,
        KeepProgressArgs {
            root: library.root(),
            course: COURSE.into(),
            path: SOURCE.into(),
        },
    )
    .unwrap();

    assert_eq!(
        ask(&worker, &["read", &root]),
        json!({
            SOURCE: {"auto_name": false, "rebuild": true, "replace_pending": false},
            OTHER_SOURCE: {"auto_name": true, "rebuild": false, "replace_pending": false},
        })
    );
    assert_eq!(
        ask(&worker, &["canonical", &root]),
        json!({"canonical": true, "moves": false})
    );
    only_the_sign_in_check(&home);
    core.shutdown();
}
