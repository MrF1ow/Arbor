//! A link that leaves the library, in each place the worker of `apply_auto_names`,
//! `rename_lecture`, `replace_lecture` and `split_source` reads or writes: the member list, the
//! settings, the sync's files, the locks, the flags and the journal of the moves in flight (and
//! the files its records name), the class folder, its manifest, its digests, its study files, the
//! progress and history files of the members, the folder of a source, the courses file, and the
//! index database with its side files. Each is refused as "Invalid path" before the worker is
//! asked, and nothing outside the library is touched, read into an answer or made. The same
//! places are looked at again once a command has waited for the repository lock, and before the
//! command is registered, so a library that is busy answers "Invalid path" too.
//!
//! The worker is a stand-in that only records that it was asked.

mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::api::digests::{read_reading_state, write_reading_state};
use arbor_core::api::digests::{ReadReadingStateArgs, WriteReadingStateArgs};
use arbor_core::repo_locks::hold_repo_lock_within;
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{job_ended, make_repository, submit_update, Running, Setup, WAIT};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  update|generate)
    echo '{"type":"run_started"}'
    if [ -p "$here/job-enter" ]; then printf x > "$here/job-enter"; read x < "$here/job-gate"; fi
    echo '{"type":"run_done"}' ;;
  apply-auto-names) echo '[]' ;;
  replace-lecture) echo '{"digest_file":"digests/a.md","removed":{"cards":0,"questions":0,"nodes":0,"progress":0}}' ;;
  split-source) echo '{"from":"Bio/a.pdf","to":"Bio/a-2.pdf"}' ;;
  rename-lecture) echo '{"digest":"Bio/digests/a.md","title":"New","source_path":null,"source_renamed":false,"commit":null,"warning":null}' ;;
esac
"#;

const LOCAL: &str = ".arbor/users/me@x.org/local";
const ME: &str = ".arbor/users/me@x.org";
const OTHER: &str = ".arbor/users/o@x.org";
const MACHINE: &str = "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";
const MARKER: &str = "kept-outside-marker";

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

fn put(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A library with a class, a lecture and a source that is flagged to be named, a member list, the
/// settings (which ask for a sync after each commit), the sync's own files, an empty journal of
/// moves, the courses file, the lock files, the study files, the members' progress and history
/// and the index database's side files.
fn library(run: &Running) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/a.md", "# Cells\n");
    put(&root, "Bio/a.pdf", "pdf");
    put(&root, "Bio/course.md", "# Bio\n");
    for file in [
        "flashcards.json",
        "quiz.json",
        "concepts.json",
        "manifest.json",
        "origins.json",
        "progress.json",
    ] {
        put(&root, &format!("Bio/study/{file}"), "{}");
    }
    put(
        &root,
        "Bio/arbor-course.json",
        &json!({"version": 1, "records": [
            {"digest_file": "digests/a.md", "source_path": "Bio/a.pdf"},
        ]})
        .to_string(),
    );
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "me@x.org", "members": [
            {"email": "me@x.org", "role": "owner"},
        ]})
        .to_string(),
    );
    put(
        &root,
        ".arbor/settings.json",
        r#"{"sync_after_commit": true}"#,
    );
    put(&root, ".arbor/sync.json", "{}");
    put(&root, ".arbor/courses.json", r#"{"courses": {}}"#);
    put(&root, ".arbor/.courses.json.tmp", "");
    put(&root, ".gitignore", "");
    put(&root, ".git/info/exclude", "");
    for file in ["jobs-running", "git.lock", "sync-owed"] {
        put(&root, &format!(".git/arbor-locks/{file}"), "");
    }
    for lock in ["progress-Bio.lock", "study-Bio.lock"] {
        put(&root, &format!(".git/arbor-locks/{lock}"), "");
    }
    // What a member's progress and history hold: this machine's own, another member's (which a
    // replace reads, and which is someone else's to edit), and the machine's id.
    put(&root, &format!("{ME}/Bio/progress.json"), "{}");
    put(&root, &format!("{ME}/Bio/history/{MACHINE}.jsonl"), "");
    put(
        &root,
        &format!("{OTHER}/Bio/history/o.jsonl"),
        &format!("{{\"note\": \"{MARKER}\"}}\n"),
    );
    put(
        &root,
        &format!("{LOCAL}/machine.json"),
        &json!({ "machine_id": MACHINE }).to_string(),
    );
    put(&root, &format!("{LOCAL}/.machine.json.lock"), "");
    put(&root, &format!("{LOCAL}/sync.json"), "{}");
    for side in ["", "-wal", "-shm", "-journal"] {
        put(&root, &format!(".arbor/arbor.db{side}"), "");
    }
    put(
        &root,
        &format!("{LOCAL}/source-flags.json"),
        r#"{"Bio/a.pdf": {"auto_name": true, "rebuild": false, "replace_pending": false}}"#,
    );
    put(
        &root,
        &format!("{LOCAL}/source-moves.json"),
        r#"{"moves": []}"#,
    );
    put(&root, &format!("{LOCAL}/source-flags.lock"), "");
    root
}

/// Moves what stands at `relative` to a folder outside the library, leaves a link to it there, and
/// gives the outside folder with what it held, for a comparison.
fn linked_out(run: &Running, root: &Path, relative: &str) -> PathBuf {
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("note.txt"), MARKER).unwrap();
    let kept = outside.join(relative.replace('/', "_"));
    let at = root.join(relative);
    fs::rename(&at, &kept).unwrap();
    symlink(&kept, &at).unwrap();
    outside
}

/// The commands' worker was asked for none of them.
fn asked(run: &Running) -> Vec<String> {
    run.calls()
        .into_iter()
        .filter(|call| {
            [
                "apply-auto-names",
                "rename-lecture",
                "replace-lecture",
                "split-source",
            ]
            .iter()
            .any(|command| call.starts_with(command))
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Command {
    Names,
    Rename,
    Replace,
    Split,
}

const COMMANDS: [(Command, &str, char); 4] = [
    (Command::Names, "apply_auto_names", 'N'),
    (Command::Rename, "rename_lecture", 'E'),
    (Command::Replace, "replace_lecture", 'R'),
    (Command::Split, "split_source", 'S'),
];

/// `which` on the library `root`: the lecture `Bio/digests/a.md` and the source `Bio/a.pdf`.
fn call(core: &Core, root: &Path, which: Command) -> Result<String, ApiError> {
    call_on_source(core, root, which, "Bio/a.pdf")
}

/// [`call`] with `source`, which a split takes as its argument.
fn call_on_source(
    core: &Core,
    root: &Path,
    which: Command,
    source: &str,
) -> Result<String, ApiError> {
    match which {
        Command::Names => apply_auto_names(core, ApplyAutoNamesArgs { root: text(root) })
            .map(|answer| format!("{answer:?}")),
        Command::Rename => rename_lecture(
            core,
            RenameLectureArgs {
                root: text(root),
                course: "Bio".into(),
                digest: "digests/a.md".into(),
                title: "New".into(),
            },
        )
        .map(|answer| format!("{answer:?}")),
        Command::Replace => replace_lecture(
            core,
            ReplaceLectureArgs {
                root: text(root),
                course: "Bio".into(),
                digest: "digests/a.md".into(),
            },
        )
        .map(|answer| format!("{answer:?}")),
        Command::Split => split_source(
            core,
            SplitSourceArgs {
                root: text(root),
                course: "Bio".into(),
                path: source.into(),
            },
        )
        .map(|answer| format!("{answer:?}")),
    }
}

fn assert_invalid_path(answer: Result<String, ApiError>, label: &str) {
    let error = answer.expect_err(label);
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path"),
        "{label}"
    );
}

/// Where a link leads out of the library, and which of the commands look there (and so refuse it):
/// the worker reads or writes the place, or something under it. The letters are the commands that
/// refuse: N `apply_auto_names`, E `rename_lecture`, R `replace_lecture`, S `split_source`.
const LEVELS: [(&str, &str); 46] = [
    (".arbor", "NERS"),
    (".arbor/library.json", "NERS"),
    (".arbor/settings.json", "NERS"),
    (".arbor/sync.json", "NERS"),
    (".arbor/courses.json", "ER"),
    (".arbor/.courses.json.tmp", "ER"),
    (".arbor/users", "NERS"),
    (LOCAL, "NERS"),
    (".arbor/users/me@x.org/local/source-flags.json", "NERS"),
    (".arbor/users/me@x.org/local/source-moves.json", "NERS"),
    (".arbor/users/me@x.org/local/source-flags.lock", "NERS"),
    (".arbor/users/me@x.org/local/sync.json", "NERS"),
    (".arbor/users/me@x.org/local/machine.json", "R"),
    (".arbor/users/me@x.org/local/.machine.json.lock", "R"),
    (".gitignore", "NERS"),
    (".git/info/exclude", "NERS"),
    (".git/arbor-locks", "NERS"),
    (".git/arbor-locks/jobs-running", "NERS"),
    (".git/arbor-locks/git.lock", "NERS"),
    (".git/arbor-locks/sync-owed", "NERS"),
    (".git/arbor-locks/progress-Bio.lock", "R"),
    (".git/arbor-locks/study-Bio.lock", "R"),
    ("Bio", "NERS"),
    ("Bio/digests", "NERS"),
    ("Bio/digests/a.md", "NERS"),
    ("Bio/arbor-course.json", "NERS"),
    ("Bio/course.md", "NERS"),
    ("Bio/study", "NERS"),
    ("Bio/study/flashcards.json", "NERS"),
    ("Bio/study/quiz.json", "NERS"),
    ("Bio/study/concepts.json", "NERS"),
    ("Bio/study/manifest.json", "R"),
    ("Bio/study/origins.json", "R"),
    ("Bio/study/progress.json", "R"),
    (".arbor/users/me@x.org/Bio", "R"),
    (".arbor/users/me@x.org/Bio/progress.json", "R"),
    (".arbor/users/me@x.org/Bio/history", "R"),
    (
        ".arbor/users/me@x.org/Bio/history/0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d.jsonl",
        "R",
    ),
    (".arbor/users/o@x.org", "R"),
    (".arbor/users/o@x.org/Bio", "R"),
    (".arbor/users/o@x.org/Bio/history", "R"),
    (".arbor/users/o@x.org/Bio/history/o.jsonl", "R"),
    (".arbor/arbor.db", "NERS"),
    (".arbor/arbor.db-wal", "NERS"),
    (".arbor/arbor.db-shm", "NERS"),
    (".arbor/arbor.db-journal", "NERS"),
];

#[test]
fn a_link_out_of_the_library_is_invalid_path_where_the_worker_looks_and_nothing_is_asked_or_changed_outside(
) {
    for (place, refusing) in LEVELS {
        for (which, name, letter) in COMMANDS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            let outside = linked_out(&run, &root, place);
            let before = common::tree_of(&outside);

            let answer = call(&run.core, &root, which);

            let label = format!("{name} / {place}");
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{label}: the outside changed"
            );
            assert!(
                fs::symlink_metadata(root.join(place))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{label}: the link is gone"
            );
            let shown = format!("{answer:?}");
            assert!(!shown.contains(MARKER), "{label}: {shown}");
            if refusing.contains(letter) {
                assert_invalid_path(answer, &label);
                assert!(asked(&run).is_empty(), "{label}: the worker was asked");
            } else {
                // A place the command doesn't look at is no refusal.
                answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
                assert_eq!(asked(&run).len(), 1, "{label}");
            }
        }
    }
}

/// Puts `record` as the only record of the journal of the moves in flight.
fn journal_of(root: &Path, record: serde_json::Value) {
    put(
        root,
        &format!("{LOCAL}/source-moves.json"),
        &json!({"moves": [record]}).to_string(),
    );
}

/// A record of `old` and `new` with `key` set to `value`.
fn record_with(key: &str, value: serde_json::Value) -> serde_json::Value {
    let mut record = json!({"course": "Bio", "old": "Bio/a.pdf", "new": "Bio/b.pdf"});
    record[key] = value;
    record
}

/// The journal of the moves in flight is a file anyone can edit: a record that names a file in a
/// folder that is a link out leads a recovery out of the library.
#[test]
fn a_journal_record_that_names_a_file_behind_a_link_out_is_invalid_path_in_all_four() {
    for (which, name, _) in COMMANDS {
        for key in ["old", "new", "paths", "digest"] {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            fs::create_dir_all(root.join("Bio/behind")).unwrap();
            let named = match key {
                "digest" => "behind/x.md",
                _ => "Bio/behind/x.pdf",
            };
            let value = match key {
                "paths" => json!([named]),
                _ => json!(named),
            };
            journal_of(&root, record_with(key, value));
            let outside = linked_out(&run, &root, "Bio/behind");
            let before = common::tree_of(&outside);

            let answer = call(&run.core, &root, which);

            let label = format!("{name} / a record's {key}");
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{label}: the outside changed"
            );
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}: the worker was asked");
        }
    }
}

/// A name with a `..` part that stays in the class by its text can still lead out of it: the
/// folder before the `..` may be a link. The worker reads the text only, so it takes the name for
/// its class's, and the file system resolves it through the link.
#[test]
fn a_journal_name_with_a_dotted_part_over_a_link_out_is_invalid_path_in_all_four() {
    // Written so that no string of this file is a way up out of a folder.
    let up: String = ['.', '.'].iter().collect();
    for (which, name, _) in COMMANDS {
        for key in ["old", "new", "paths", "digest"] {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            fs::create_dir_all(root.join("Bio/behind")).unwrap();
            let named = match key {
                "digest" => format!("behind/{up}/digests/a.md"),
                _ => format!("Bio/behind/{up}/a.pdf"),
            };
            let value = match key {
                "paths" => json!([&named]),
                _ => json!(&named),
            };
            journal_of(&root, record_with(key, value));
            let outside = linked_out(&run, &root, "Bio/behind");
            let before = common::tree_of(&outside);

            let answer = call(&run.core, &root, which);

            let label = format!("{name} / a dotted {key}");
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{label}: the outside changed"
            );
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}: the worker was asked");
        }
    }
}

/// A name of a record that is not in the class is the worker's to refuse, as it does before it
/// touches a file: nothing here is a way out, and the worker is asked.
#[test]
fn a_journal_record_that_names_a_file_outside_its_class_is_left_to_the_worker() {
    for (which, name, _) in COMMANDS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Other/x.pdf", "pdf");
        journal_of(&root, record_with("old", json!("Other/x.pdf")));

        let answer = call(&run.core, &root, which);

        answer.unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(asked(&run).len(), 1, "{name}");
    }
}

/// Core looks at a place before it opens it itself: a link out to a pipe nobody writes to is refused
/// at once. Opened, the call would wait for a writer without end.
#[test]
fn a_link_out_to_a_pipe_is_refused_without_being_opened() {
    for (place, refusing) in LEVELS {
        if !place.ends_with(".json") && !place.ends_with(".jsonl") {
            continue;
        }
        for (which, name, letter) in COMMANDS {
            if !refusing.contains(letter) {
                continue;
            }
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            let pipe = Fifo::new(&run.scratch.dir.path().join("outside"), "pipe");
            fs::remove_file(root.join(place)).unwrap();
            symlink(pipe.path(), root.join(place)).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let (core, from) = (run.core.clone(), root.clone());
            std::thread::spawn(move || {
                let _ = tx.send(call(&core, &from, which));
            });

            let label = format!("{name} / {place}");
            let answer = rx.recv_timeout(WAIT).unwrap_or_else(|_| {
                // Lets the reader go, so the test can end.
                pipe.signal(WAIT);
                panic!("{label}: the pipe was opened");
            });
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}: the worker was asked");
        }
    }
}

/// The worker reads the manifest of each flagged source's class, whatever is in it: a link out is
/// refused also when what it leads to names no lecture of the source, or is no manifest.
#[test]
fn a_manifest_that_is_a_link_out_is_refused_whatever_it_leads_to() {
    for body in [
        "not json at all",
        "[]",
        r#"{"records": 5}"#,
        r#"{"version": 1, "records": []}"#,
    ] {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Bio/arbor-course.json", body);
        let outside = linked_out(&run, &root, "Bio/arbor-course.json");
        let before = common::tree_of(&outside);

        for (which, name, _) in COMMANDS {
            assert_invalid_path(call(&run.core, &root, which), &format!("{name} / {body}"));
        }

        assert_eq!(common::tree_of(&outside), before, "{body}");
        assert!(asked(&run).is_empty(), "{body}");
    }
}

/// A record of another class is not finished by a command on this one, so what it names is not
/// looked at in this class. The auto-names finish the records of every class, each in its own.
#[test]
fn a_journal_record_of_another_class_does_not_refuse_a_command_on_this_one() {
    for (which, name, _) in COMMANDS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Other/a.pdf", "pdf");
        put(&root, "Bio/behind/x.md", "# X\n");
        journal_of(
            &root,
            json!({"course": "Other", "old": "Other/a.pdf", "new": "Other/b.pdf",
                "digest": "behind/x.md"}),
        );
        linked_out(&run, &root, "Bio/behind");

        let answer = call(&run.core, &root, which);

        answer.unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(asked(&run).len(), 1, "{name}");
    }
}

/// The worker takes a full path into the library for one of its files, so a link out on the way is
/// seen in it too: in the manifest's source of a rename and in each path of a journal record. A full
/// path with no link on the way refuses nothing.
#[test]
fn a_full_path_over_a_link_out_is_invalid_path_and_one_without_a_link_is_not() {
    for linked in [true, false] {
        for key in ["manifest", "old", "new", "paths"] {
            for (which, name, letter) in COMMANDS {
                if key == "manifest" && letter != 'E' {
                    continue;
                }
                let run = Setup::new().with_worker(WORKER).start();
                let root = library(&run);
                put(&root, "Bio/behind/x.pdf", "pdf");
                let named = text(&root.join("Bio/behind/x.pdf"));
                match key {
                    "manifest" => put(
                        &root,
                        "Bio/arbor-course.json",
                        &json!({"version": 1, "records": [
                            {"digest_file": "digests/a.md", "source_path": named},
                        ]})
                        .to_string(),
                    ),
                    "paths" => journal_of(&root, record_with(key, json!([named]))),
                    _ => journal_of(&root, record_with(key, json!(named))),
                }
                let label = format!("{name} / {key} / linked: {linked}");
                if !linked {
                    call(&run.core, &root, which)
                        .unwrap_or_else(|error| panic!("{label}: {error:?}"));
                    assert_eq!(asked(&run).len(), 1, "{label}");
                    continue;
                }
                let outside = linked_out(&run, &root, "Bio/behind");
                let before = common::tree_of(&outside);

                let answer = call(&run.core, &root, which);

                assert_eq!(common::tree_of(&outside), before, "{label}");
                assert_invalid_path(answer, &label);
                assert!(asked(&run).is_empty(), "{label}: the worker was asked");
            }
        }
    }
}

/// A recovery reads and writes the digest of a record in place, through a link at it. The name ends
/// in a newline, which the worker takes for a lecture's and the class index passes over, so only
/// the look at the record sees it. A link to nothing is refused as a place that is written.
#[test]
fn a_journal_digest_that_is_a_link_out_is_invalid_path_in_all_four() {
    for target in ["secret.md", "nowhere.md"] {
        for (which, name, _) in COMMANDS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            let outside = run.scratch.dir.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("secret.md"), "# Mine\n").unwrap();
            symlink(outside.join(target), root.join("Bio/digests/x.md\n")).unwrap();
            journal_of(
                &root,
                json!({"kind": "rename", "course": "Bio", "digest": "digests/x.md\n",
                    "title": "New", "paths": []}),
            );
            let before = common::tree_of(&outside);

            let answer = call(&run.core, &root, which);

            let label = format!("{name} / {target}");
            assert_eq!(common::tree_of(&outside), before, "{label}");
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}: the worker was asked");
        }
    }
}

/// What the worker passes over in the journal is passed over here too, and refuses nothing: a
/// record that says no class, or one that is no class, and records that are in no list.
#[test]
fn a_journal_the_worker_passes_over_refuses_no_command() {
    let behind = |course: serde_json::Value| {
        json!({"course": course, "old": "Bio/a.pdf", "new": "Bio/b.pdf",
            "digest": "behind/x.md"})
    };
    let no_class = json!({"old": "Bio/a.pdf", "new": "Bio/b.pdf", "digest": "behind/x.md"});
    let journals = [
        json!({"moves": [no_class]}),
        json!({"moves": [behind(json!(7))]}),
        json!({"moves": [{"course": "Bio/sub", "old": "Bio/sub/a.pdf",
            "new": "Bio/sub/behind/b.pdf"}]}),
        json!({"moves": {"m1": behind(json!("Bio"))}}),
        json!({"moves": ["Bio", null]}),
        json!([behind(json!("Bio"))]),
    ];
    for journal in journals {
        for (which, name, _) in COMMANDS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            put(&root, "Bio/behind/x.md", "# X\n");
            linked_out(&run, &root, "Bio/behind");
            fs::create_dir_all(root.join("Bio/sub")).unwrap();
            symlink(
                run.scratch.dir.path().join("outside"),
                root.join("Bio/sub/behind"),
            )
            .unwrap();
            put(
                &root,
                &format!("{LOCAL}/source-moves.json"),
                &journal.to_string(),
            );

            let answer = call(&run.core, &root, which);

            answer.unwrap_or_else(|error| panic!("{name} / {journal}: {error:?}"));
            assert_eq!(asked(&run).len(), 1, "{name} / {journal}");
        }
    }
}

/// A `..` part that stays in the class leads nowhere else in a library with no link out, and
/// refuses nothing: neither in the manifest nor in the journal, over a folder that is there, one
/// that is not, and a link to another folder of the library.
#[test]
fn a_path_with_a_dotted_part_that_stays_in_the_library_refuses_no_command() {
    // Written so that no string of this file is a way up out of a folder.
    let up: String = ['.', '.'].iter().collect();
    for folder in ["sub", "gone", "linked"] {
        for (which, name, _) in COMMANDS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            put(&root, "Bio/sub/note.txt", "x");
            symlink(root.join("Bio/sub"), root.join("Bio/linked")).unwrap();
            let named = format!("Bio/{folder}/{up}/a.pdf");
            put(
                &root,
                "Bio/arbor-course.json",
                &json!({"version": 1, "records": [
                    {"digest_file": "digests/a.md", "source_path": named},
                ]})
                .to_string(),
            );
            let mut record = record_with("old", json!(named));
            record["paths"] = json!([named, "Bio/b.pdf"]);
            journal_of(&root, record);

            let answer = call(&run.core, &root, which);

            answer.unwrap_or_else(|error| panic!("{name} / {folder}: {error:?}"));
            assert_eq!(asked(&run).len(), 1, "{name} / {folder}");
        }
    }
}

/// A path that climbs above the library and comes back into it, with no link anywhere, is the
/// library's own file, and refuses nothing.
#[test]
fn a_path_that_climbs_above_the_library_and_back_refuses_no_command() {
    let up: String = ['.', '.'].iter().collect();
    for (which, name, _) in COMMANDS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        let own_name = root.file_name().unwrap().to_str().unwrap();
        let named = format!("Bio/{up}/{up}/{own_name}/Bio/a.pdf");
        assert!(root.join(&named).is_file(), "the system opens it");
        put(
            &root,
            "Bio/arbor-course.json",
            &json!({"version": 1, "records": [
                {"digest_file": "digests/a.md", "source_path": named},
            ]})
            .to_string(),
        );
        journal_of(&root, record_with("old", json!(named)));

        let answer = call(&run.core, &root, which);

        answer.unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(asked(&run).len(), 1, "{name}");
    }
}

/// What Python's reader takes and a strict one refuses, as one more key of an object.
const ONLY_PYTHON_READS: [&str; 3] = [r#""n": NaN"#, r#""n": 1e400"#, r#""n": "\ud800""#];

/// How deep a key is nested: under, at and past the 128 levels `serde_json` reads.
const DEPTHS: [usize; 5] = [1, 126, 127, 128, 300];

/// Each one more key a file can have that only Python reads, with a short name for a message: the
/// three of [`ONLY_PYTHON_READS`], and a value nested [`DEPTHS`] deep.
fn forms_only_python_reads(depths: &[usize]) -> Vec<(String, String)> {
    let deep = depths.iter().map(|&depth| {
        let more = format!(r#""n": {}1{}"#, "[".repeat(depth), "]".repeat(depth));
        (format!("nested {depth} deep"), more)
    });
    ONLY_PYTHON_READS
        .map(|more| (more.to_string(), more.to_string()))
        .into_iter()
        .chain(deep)
        .collect()
}

/// The body of a JSON object with one more key, which only Python reads.
fn only_python_reads(object: &serde_json::Value, more: &str) -> String {
    let body = object.to_string();
    format!("{}, {more}}}", body.strip_suffix('}').unwrap())
}

/// A file the worker reads is looked into whatever else is in it: the machine id says which history
/// a replace writes, the flags which class the auto-names read, and the journal and the manifest
/// which files a command moves.
#[test]
fn a_link_out_named_by_a_file_only_python_reads_is_invalid_path() {
    let flags = json!({"Bio/a.pdf": {"auto_name": true}});
    let machine = json!({ "machine_id": MACHINE });
    let moves = json!({"moves": [record_with("old", json!("Bio/behind/a.pdf"))]});
    let manifest = json!({"version": 1, "records": [
        {"digest_file": "digests/a.md", "source_path": "Bio/behind/a.pdf"},
    ]});
    let history = format!("{ME}/Bio/history/{MACHINE}.jsonl");
    let local = |name: &str| format!("{LOCAL}/{name}");
    let cases = [
        (local("machine.json"), &machine, history.as_str(), "R"),
        (
            local("source-flags.json"),
            &flags,
            "Bio/arbor-course.json",
            "N",
        ),
        (local("source-moves.json"), &moves, "Bio/behind", "NERS"),
        (
            "Bio/arbor-course.json".to_string(),
            &manifest,
            "Bio/behind",
            "E",
        ),
    ];
    for (form, more) in forms_only_python_reads(&DEPTHS) {
        for (file, object, link, commands) in &cases {
            for (which, name, letter) in COMMANDS {
                if !commands.contains(letter) {
                    continue;
                }
                let run = Setup::new().with_worker(WORKER).start();
                let root = library(&run);
                let outside = if *link == history {
                    // The worker makes the file it writes.
                    linked_to_nothing(&run, &root, link)
                } else {
                    put(&root, "Bio/behind/a.pdf", "pdf");
                    linked_out(&run, &root, link)
                };
                put(&root, file, &only_python_reads(object, &more));
                let before = common::tree_of(&outside);

                let answer = call(&run.core, &root, which);

                let label = format!("{name} / {file} / {form}");
                assert_eq!(common::tree_of(&outside), before, "{label}");
                assert_invalid_path(answer, &label);
                assert!(asked(&run).is_empty(), "{label}: the worker was asked");
            }
        }
    }
}

/// The worker would name the source after a title whose name fails the path check. Core can't clear
/// the flag in a file it can't write back whole, so it says so and asks nothing.
#[test]
fn a_refused_name_flagged_in_a_file_only_python_reads_stops_the_auto_names() {
    // Only a value that `serde_json` refuses leaves the file one Core can't write back whole.
    for (form, more) in forms_only_python_reads(&DEPTHS[2..]) {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Bio/digests/a.md", "# a..b\n");
        let body = only_python_reads(&json!({"Bio/a.pdf": {"auto_name": true}}), &more);
        let file = format!("{LOCAL}/source-flags.json");
        put(&root, &file, &body);

        let error = call(&run.core, &root, Command::Names).expect_err(&form);

        assert_eq!(error.kind, ErrorKind::Io, "{form}");
        assert!(error.message.contains("damaged"), "{form}: {error:?}");
        assert!(asked(&run).is_empty(), "{form}: the worker was asked");
        assert_eq!(fs::read_to_string(root.join(&file)).unwrap(), body);
    }
}

/// The folder a source is in, and so the one the worker lists for names and moves the file in.
#[test]
fn a_source_in_a_folder_that_is_a_link_out_is_invalid_path_in_all_four() {
    for (which, name, _) in COMMANDS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Bio/sub/s.pdf", "pdf");
        put(
            &root,
            "Bio/arbor-course.json",
            &json!({"version": 1, "records": [
                {"digest_file": "digests/a.md", "source_path": "Bio/sub/s.pdf"},
            ]})
            .to_string(),
        );
        put(
            &root,
            &format!("{LOCAL}/source-flags.json"),
            r#"{"Bio/sub/s.pdf": {"auto_name": true, "rebuild": false, "replace_pending": false}}"#,
        );
        let outside = linked_out(&run, &root, "Bio/sub");
        let before = common::tree_of(&outside);

        let answer = call_on_source(&run.core, &root, which, "Bio/sub/s.pdf");

        let label = format!("{name} / the folder of a source");
        assert_eq!(
            common::tree_of(&outside),
            before,
            "{label}: the outside changed"
        );
        match which {
            // A replace never looks at the source: the lecture's files are what it works on.
            Command::Replace => {
                answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            }
            _ => assert_invalid_path(answer, &label),
        }
    }
}

/// A source with a name too long for a file can't be moved, so the look at the move has nothing to
/// say about it; the folder it names is still one the worker lists.
#[test]
fn the_folder_of_a_source_whose_name_is_too_long_is_looked_at_too() {
    let source = format!("Bio/sub/{}.pdf", "s".repeat(300));
    for (which, name) in [
        (Command::Split, "split_source"),
        (Command::Rename, "rename_lecture"),
    ] {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Bio/sub/other.pdf", "pdf");
        put(
            &root,
            "Bio/arbor-course.json",
            &json!({"version": 1, "records": [
                {"digest_file": "digests/a.md", "source_path": source},
            ]})
            .to_string(),
        );
        let outside = linked_out(&run, &root, "Bio/sub");
        let before = common::tree_of(&outside);

        let answer = call_on_source(&run.core, &root, which, &source);

        assert_eq!(common::tree_of(&outside), before, "{name}");
        assert_invalid_path(answer, name);
        assert!(asked(&run).is_empty(), "{name}: the worker was asked");
    }
}

/// A split lists the folder of its source and reads the manifest of each folder from the source's
/// own up to the class, to tell which names are sources'.
#[test]
fn a_split_looks_at_the_manifest_of_each_folder_the_source_is_in() {
    for manifest in [
        "Bio/sub/deeper/arbor-course.json",
        "Bio/sub/arbor-course.json",
    ] {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(&root, "Bio/sub/deeper/s.pdf", "pdf");
        put(&root, manifest, r#"{"version": 1, "records": []}"#);
        let outside = linked_out(&run, &root, manifest);
        let before = common::tree_of(&outside);

        let answer = call_on_source(&run.core, &root, Command::Split, "Bio/sub/deeper/s.pdf");

        assert_eq!(common::tree_of(&outside), before, "{manifest}");
        assert_invalid_path(answer, manifest);
        assert!(asked(&run).is_empty(), "{manifest}: the worker was asked");
    }
}

/// A link at the source itself is the entry the worker moves. `rename-lecture` and `split-source`
/// move it and leave what it leads to alone, and a replace never looks at the source, so those are
/// not refused; `apply-auto-names` also reads the file (to see whether a job holds it back), so a
/// link that leads out is refused there.
#[test]
fn a_link_at_a_source_is_moved_by_the_others_and_refused_where_the_worker_reads_it() {
    for (which, name, letter) in COMMANDS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        let outside = linked_out(&run, &root, "Bio/a.pdf");
        let before = common::tree_of(&outside);

        let answer = call(&run.core, &root, which);

        let label = format!("{name} / a link at the source");
        assert_eq!(
            common::tree_of(&outside),
            before,
            "{label}: the outside changed"
        );
        if letter == 'N' {
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}");
        } else {
            answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(asked(&run).len(), 1, "{label}");
        }
    }
}

/// The flagged source's lecture is a digest the manifest names with a final newline (the worker's
/// pattern ends before one): its name is not `*.md`, so the class index doesn't list it, and only
/// the look at the digest of each source sees a link at it.
#[test]
fn a_digest_the_index_does_not_list_is_looked_at_by_the_auto_names() {
    let run = Setup::new().with_worker(WORKER).start();
    let root = library(&run);
    put(&root, "Bio/digests/x.md\n", "# X\n");
    put(
        &root,
        "Bio/arbor-course.json",
        &json!({"version": 1, "records": [
            {"digest_file": "digests/x.md\n", "source_path": "Bio/a.pdf"},
        ]})
        .to_string(),
    );
    let outside = linked_out(&run, &root, "Bio/digests/x.md\n");
    let before = common::tree_of(&outside);

    let answer = call(&run.core, &root, Command::Names);

    assert_eq!(common::tree_of(&outside), before);
    assert_invalid_path(answer, "the digest of a source");
    assert!(asked(&run).is_empty());
}

/// A rename writes the digest it was asked for. One that is not there yet is the worker's to
/// report; a link at its name that leads nowhere is a file the worker would make outside the
/// library, which the look at what exists can't see.
#[test]
fn a_rename_looks_at_the_digest_it_names_also_when_the_link_at_it_leads_nowhere() {
    let run = Setup::new().with_worker(WORKER).start();
    let root = library(&run);
    let args = |digest: &str| RenameLectureArgs {
        root: text(&root),
        course: "Bio".into(),
        digest: digest.into(),
        title: "New".into(),
    };

    // Not there at all: nothing to refuse, and the worker says so in its words.
    rename_lecture(&run.core, args("digests/new.md")).unwrap();
    assert_eq!(asked(&run).len(), 1);

    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(
        outside.join("not-there.md"),
        root.join("Bio/digests/new.md"),
    )
    .unwrap();
    let before = common::tree_of(&outside);

    let answer =
        rename_lecture(&run.core, args("digests/new.md")).map(|answer| format!("{answer:?}"));

    assert_eq!(common::tree_of(&outside), before);
    assert_invalid_path(answer, "a digest that is a link to nothing");
    assert_eq!(asked(&run).len(), 1, "the worker was asked again");
}

/// Once a command has waited for the repository lock, the files are looked at again: a link put
/// in while it waited is a way out the first look did not see. The test holds the lock, waits
/// until the command is registered (its next step is the lock), puts the link in and lets go.
#[test]
fn a_link_put_in_while_the_command_waits_for_the_repo_lock_is_invalid_path_and_nothing_runs() {
    for (which, name, _) in COMMANDS {
        let setup = Setup::new().with_worker(WORKER).with_timings(Timings {
            import_repo_lock: Duration::from_secs(300),
            ..Timings::fast()
        });
        let run = setup.start();
        let root = library(&run);
        write_reading_state(
            &run.core,
            WriteReadingStateArgs {
                root: text(&root),
                digest: "Bio/digests/a.md".into(),
                fraction: 0.5,
            },
        )
        .unwrap();
        let held = hold_repo_lock_within(&root, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let core = run.core.clone();
        let from = root.clone();
        let command = std::thread::spawn(move || call(&core, &from, which));
        assert!(
            core_support::until(WAIT, || run
                .core
                .runner()
                .hub()
                .read(|sched| sched.commands_running())
                == 1),
            "{name}: the command never began"
        );
        let outside = linked_out(&run, &root, ".git/info/exclude");
        let before = common::tree_of(&outside);
        drop(held);

        let answer = command.join().unwrap();

        assert_eq!(common::tree_of(&outside), before, "{name}");
        assert_invalid_path(answer, name);
        assert!(asked(&run).is_empty(), "{name}: the worker was asked");
        let read = read_reading_state(&run.core, ReadReadingStateArgs { root: text(&root) })
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>();
        assert_eq!(
            read,
            ["Bio/digests/a.md"],
            "{name}: the lecture was cleared"
        );
        assert_eq!(
            run.core
                .runner()
                .hub()
                .read(|sched| sched.commands_running()),
            0,
            "{name}"
        );
    }
}

/// The files are looked at before the command is registered, so a library with a job in it and a
/// link out answers "Invalid path" and not that it is busy (or, for the auto-names, nothing).
#[test]
fn a_link_out_is_invalid_path_before_a_busy_library_is_asked_about() {
    let run = Setup::new().with_worker(WORKER).start();
    let root = library(&run);
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);
    let outside = linked_out(&run, &root, ".git/info/exclude");
    let before = common::tree_of(&outside);

    for (which, name, _) in COMMANDS {
        assert_invalid_path(call(&run.core, &root, which), name);
    }

    assert_eq!(common::tree_of(&outside), before);
    assert!(asked(&run).is_empty());
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

/// Where the worker writes, as `LEVELS` for a link that leads nowhere: the worker would make the
/// file it leads to, outside the library, which a look at what exists does not see. The letters are
/// the commands that write the place.
const WRITTEN: [(&str, &str); 24] = [
    (".arbor/courses.json", "ER"),
    (".arbor/.courses.json.tmp", "ER"),
    (".arbor/users/me@x.org/local/sync.json", "NERS"),
    (".arbor/users/me@x.org/local/machine.json", "R"),
    (".arbor/users/me@x.org/local/.machine.json.lock", "R"),
    // A flags file that can't be read has no flagged source: the auto-names write nothing then.
    (".arbor/users/me@x.org/local/source-flags.json", "ERS"),
    (".arbor/users/me@x.org/local/source-moves.json", "NERS"),
    (".arbor/users/me@x.org/local/source-flags.lock", "NERS"),
    (".gitignore", "NERS"),
    (".git/info/exclude", "NERS"),
    (".git/arbor-locks/git.lock", "NERS"),
    (".git/arbor-locks/sync-owed", "NERS"),
    (".git/arbor-locks/progress-Bio.lock", "R"),
    (".git/arbor-locks/study-Bio.lock", "R"),
    ("Bio/arbor-course.json", "E"),
    ("Bio/digests/a.md", "E"),
    ("Bio/study/flashcards.json", "R"),
    ("Bio/study/quiz.json", "R"),
    ("Bio/study/concepts.json", "R"),
    ("Bio/study/manifest.json", "R"),
    ("Bio/study/origins.json", "R"),
    ("Bio/study/progress.json", "R"),
    ("Bio/study/progress.json.bak", "R"),
    (
        ".arbor/users/me@x.org/Bio/history/0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d.jsonl",
        "R",
    ),
];

/// Takes what is at `relative` away and leaves a link there that leads to a file that is not
/// there, in a folder outside the library. Returns that folder.
fn linked_to_nothing(run: &Running, root: &Path, relative: &str) -> PathBuf {
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("note.txt"), MARKER).unwrap();
    let at = root.join(relative);
    if at.exists() {
        fs::remove_file(&at).unwrap();
    }
    symlink(outside.join("nowhere"), &at).unwrap();
    outside
}

#[test]
fn a_link_to_nothing_where_the_worker_writes_is_invalid_path_and_nothing_is_made_outside() {
    for (place, writing) in WRITTEN {
        for (which, name, letter) in COMMANDS {
            if !writing.contains(letter) {
                continue;
            }
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            let outside = linked_to_nothing(&run, &root, place);
            let before = common::tree_of(&outside);

            let answer = call(&run.core, &root, which);

            let label = format!("{name} / {place}");
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{label}: the outside changed"
            );
            assert_invalid_path(answer, &label);
            assert!(asked(&run).is_empty(), "{label}: the worker was asked");
        }
    }
}

/// The folder of a source that is a link to nothing: the worker lists it, and moves the file in it.
#[test]
fn a_source_in_a_folder_that_is_a_link_to_nothing_is_invalid_path_where_it_is_moved() {
    for (which, name) in [
        (Command::Split, "split_source"),
        (Command::Rename, "rename_lecture"),
    ] {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        put(
            &root,
            "Bio/arbor-course.json",
            &json!({"version": 1, "records": [
                {"digest_file": "digests/a.md", "source_path": "Bio/sub/s.pdf"},
            ]})
            .to_string(),
        );
        let outside = linked_to_nothing(&run, &root, "Bio/sub");
        let before = common::tree_of(&outside);

        let answer = call_on_source(&run.core, &root, which, "Bio/sub/s.pdf");

        assert_eq!(common::tree_of(&outside), before, "{name}");
        assert_invalid_path(answer, name);
        assert!(asked(&run).is_empty(), "{name}: the worker was asked");
    }
}
