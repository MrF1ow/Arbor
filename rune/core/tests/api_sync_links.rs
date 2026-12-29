//! A link that leaves the library, in each place the worker of the sync functions reads or
//! writes: the member list, the sync's own file, the conflict session, the user's local sync file,
//! the files that keep the local state out of git, the locks, the class folders and the index
//! database with its side files, and the files a conflict's choices are written to. Each is
//! refused as "Invalid path" before the worker is asked, and nothing outside the library is
//! touched, read into an answer or made. A place the worker does not look at is no refusal.
//!
//! The worker is a stand-in that only records that it was asked.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use api_support::{put, text};
use arbor_core::api::study::{study_plan_toggle, StudyPlanToggleArgs};
use arbor_core::api::sync::*;
use arbor_core::{ApiError, Core, ErrorKind};
use common::library_in;
use common::standin::Fifo;
use core_support::{add_sync_branch, make_repository, Running, Setup, WAIT};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  sync)
    case " $* " in
      *" --show "*) echo '{"remote":null,"shared":false}' ;;
      *" --set-remote="*) echo '{"remote":"https://example.org/lib.git"}' ;;
      *" --shared "*|*" --no-shared "*) echo '{"shared":true}' ;;
      *) echo '{"ok":false,"action":"conflict","files":["Bio/a.md"]}'; exit 2 ;;
    esac ;;
  sync-resolve) echo '{"ok":true,"path":"Bio/a.md"}' ;;
  sync-continue) echo '{"ok":true,"action":"integrated","commit":"abc1234","head_changed":true}' ;;
  sync-abort) echo '{"ok":true,"action":"aborted","had_conflict":true}' ;;
esac
"#;

const LOCAL: &str = ".arbor/users/me@x.org/local";
const SESSION: &str = ".arbor/sync-conflict.json";
const MARKER: &str = "kept-outside-marker";

/// A library with a class, the member list, the sync's own files, the locks and the index
/// database's side files.
fn library(run: &Running) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/a.md", "# Cells\n");
    put(&root, "Bio/a.pdf", "pdf");
    put(&root, "Bio/course.md", "# Bio\n");
    put(&root, "Bio/study/flashcards.json", "{}");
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
    put(&root, ".arbor/settings.json", "{}");
    put(&root, ".arbor/sync.json", "{}");
    put(&root, ".arbor/courses.json", r#"{"courses": {}}"#);
    put(&root, ".gitignore", "");
    put(&root, ".git/info/exclude", "");
    for file in ["jobs-running", "git.lock", "sync-owed"] {
        put(&root, &format!(".git/arbor-locks/{file}"), "");
    }
    put(&root, &format!("{LOCAL}/sync.json"), "{}");
    put(&root, &format!("{LOCAL}/machine.json"), "{}");
    for side in ["", "-wal", "-shm", "-journal"] {
        put(&root, &format!(".arbor/arbor.db{side}"), "");
    }
    root
}

/// The conflict a sync stopped on, as the worker writes it, with `files` as its files.
fn write_session(root: &Path, files: serde_json::Value) {
    put(
        root,
        SESSION,
        &json!({
            "strategy": "merge",
            "upstream": "arbor/main",
            "branch": "main",
            "files": files,
        })
        .to_string(),
    );
}

fn a_session(root: &Path) {
    write_session(
        root,
        json!([
            {"path": "Bio/a.md", "binary": false, "mine": "m\n", "theirs": "t\n"},
            {"path": "Bio/pic.png", "binary": true},
        ]),
    );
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

/// The sync commands the worker was asked for.
fn asked(run: &Running) -> usize {
    run.calls()
        .into_iter()
        .filter(|call| call.starts_with("sync"))
        .count()
}

#[derive(Clone, Copy, PartialEq)]
enum Function {
    Show,
    Remote,
    Shared,
    Now,
    Resolve,
    Continue,
    Abort,
    Read,
}

/// Each function with its name and the letter `LEVELS` uses for it.
const FUNCTIONS: [(Function, &str, char); 8] = [
    (Function::Show, "sync_show", 'H'),
    (Function::Remote, "sync_set_remote", 'M'),
    (Function::Shared, "sync_set_shared", 'T'),
    (Function::Now, "sync_now", 'N'),
    (Function::Resolve, "sync_resolve", 'R'),
    (Function::Continue, "sync_continue", 'C'),
    (Function::Abort, "sync_abort", 'A'),
    (Function::Read, "read_sync_conflict", 'F'),
];

/// `function` on the library `root`.
fn call(core: &Core, root: &Path, function: Function) -> Result<String, ApiError> {
    let root = text(root);
    match function {
        Function::Show => sync_show(core, SyncShowArgs { root }).map(|a| format!("{a:?}")),
        Function::Remote => sync_set_remote(
            core,
            SyncSetRemoteArgs {
                root,
                url: "https://example.org/lib.git".into(),
            },
        )
        .map(|a| format!("{a:?}")),
        Function::Shared => sync_set_shared(core, SyncSetSharedArgs { root, shared: true })
            .map(|a| format!("{a:?}")),
        Function::Now => sync_now(core, SyncNowArgs { root }).map(|a| format!("{a:?}")),
        Function::Resolve => sync_resolve(
            core,
            SyncResolveArgs {
                root,
                path: "Bio/a.md".into(),
                side: "mine".into(),
                content: None,
            },
        )
        .map(|a| format!("{a:?}")),
        Function::Continue => {
            sync_continue(core, SyncContinueArgs { root }).map(|a| format!("{a:?}"))
        }
        Function::Abort => sync_abort(core, SyncAbortArgs { root }).map(|a| format!("{a:?}")),
        Function::Read => {
            read_sync_conflict(core, ReadSyncConflictArgs { root }).map(|a| format!("{a:?}"))
        }
    }
}

/// Puts the library in the state `function` needs: a conflict held and its session for the two
/// that end one, the session for the two that read it.
fn prepare(run: &Running, root: &Path, function: Function) {
    match function {
        Function::Continue | Function::Abort => {
            call(&run.core, root, Function::Now).expect("the first sync");
            add_sync_branch(&run.scratch, root);
            a_session(root);
        }
        Function::Resolve | Function::Read => a_session(root),
        _ => {}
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

/// Where a link leads out of the library, and which of the functions look there (and so refuse
/// it): the worker reads or writes the place, or something under it. The letters are the
/// functions that refuse: H `sync_show`, M `sync_set_remote`, T `sync_set_shared`, N `sync_now`,
/// R `sync_resolve`, C `sync_continue`, A `sync_abort`, F `read_sync_conflict`.
const LEVELS: [(&str, &str); 26] = [
    (".arbor", "HTNCRAF"),
    (".arbor/library.json", "NC"),
    (".arbor/settings.json", ""),
    (".arbor/courses.json", ""),
    (".arbor/sync.json", "HTNC"),
    (".arbor/sync-conflict.json", "NCRAF"),
    (".arbor/users", "HNC"),
    (LOCAL, "HNC"),
    (".arbor/users/me@x.org/local/sync.json", "HNC"),
    (".arbor/users/me@x.org/local/machine.json", ""),
    (".gitignore", "NC"),
    (".git/info/exclude", "NC"),
    (".git/arbor-locks", "NCA"),
    (".git/arbor-locks/git.lock", "NCA"),
    (".git/arbor-locks/sync-owed", "NCA"),
    (".git/arbor-locks/jobs-running", ""),
    ("Bio", "NC"),
    ("Bio/digests", "NC"),
    ("Bio/digests/a.md", "NC"),
    ("Bio/course.md", "NC"),
    ("Bio/study", "NC"),
    ("Bio/study/flashcards.json", "NC"),
    ("Bio/arbor-course.json", "NC"),
    (".arbor/arbor.db", "NC"),
    (".arbor/arbor.db-wal", "NC"),
    (".arbor/arbor.db-shm", "NC"),
];

#[test]
fn a_link_out_of_the_library_is_invalid_path_where_the_sync_looks_and_nothing_is_asked_or_changed_outside(
) {
    for (place, refusing) in LEVELS {
        for (function, name, letter) in FUNCTIONS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            prepare(&run, &root, function);
            if !root.join(place).exists() {
                // The session is only there for the functions that need one.
                a_session(&root);
            }
            let outside = linked_out(&run, &root, place);
            let before = common::tree_of(&outside);
            let asked_before = asked(&run);

            let answer = call(&run.core, &root, function);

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
                assert_eq!(asked(&run), asked_before, "{label}: the worker was asked");
            } else {
                // A place the function doesn't look at is no refusal.
                answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
                if function != Function::Read {
                    assert_eq!(asked(&run), asked_before + 1, "{label}");
                }
            }
        }
    }
}

/// Core looks at a place before it opens it itself: a link out to a pipe nobody writes to is
/// refused at once. Opened, the call would wait for a writer without end.
#[test]
fn a_link_out_to_a_pipe_is_refused_without_being_opened() {
    for (place, refusing) in LEVELS {
        if !place.ends_with(".json") && place != ".gitignore" {
            continue;
        }
        for (function, name, letter) in FUNCTIONS {
            if !refusing.contains(letter) {
                continue;
            }
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            prepare(&run, &root, function);
            if !root.join(place).exists() {
                a_session(&root);
            }
            let pipe = Fifo::new(&run.scratch.dir.path().join("outside"), "pipe");
            fs::remove_file(root.join(place)).unwrap();
            symlink(pipe.path(), root.join(place)).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let (core, from) = (run.core.clone(), root.clone());
            std::thread::spawn(move || {
                let _ = tx.send(call(&core, &from, function));
            });

            let label = format!("{name} / {place}");
            let answer = rx.recv_timeout(WAIT).unwrap_or_else(|_| {
                // Lets the reader go, so the test can end.
                pipe.signal(WAIT);
                panic!("{label}: the pipe was opened");
            });
            assert_invalid_path(answer, &label);
        }
    }
}

/// The conflict session is a file anyone can edit: `sync_continue` writes each file it names, so
/// a name that leads out of the library, by a link, a way up or an absolute path, is refused
/// before the worker is asked. A binary file is not written, and so is not looked at.
#[test]
fn a_session_path_that_leads_out_of_the_library_is_invalid_path_for_sync_continue() {
    // Written so that no string of this file is a way up out of a folder.
    let up: String = ['.', '.'].iter().collect();
    let names = [
        "Bio/behind/x.md".to_string(),
        format!("{up}/x.md"),
        format!("Bio/{up}/{up}/x.md"),
        format!("Bio/behind/{up}/a.md"),
        "ABSOLUTE".to_string(),
        "Bio/link.md".to_string(),
    ];
    for named in names {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        prepare(&run, &root, Function::Continue);
        fs::create_dir_all(root.join("Bio/behind")).unwrap();
        let outside = linked_out(&run, &root, "Bio/behind");
        fs::write(outside.join("x.md"), MARKER).unwrap();
        symlink(outside.join("x.md"), root.join("Bio/link.md")).unwrap();
        // The place of the file in the outside folder, as an absolute name.
        let named = if named == "ABSOLUTE" {
            outside.join("x.md").display().to_string()
        } else {
            named
        };
        write_session(
            &root,
            json!([{"path": named, "binary": false, "mine": "m", "theirs": "t"}]),
        );
        let before = common::tree_of(&outside);
        let asked_before = asked(&run);

        let answer = call(&run.core, &root, Function::Continue);

        let label = format!("sync_continue / {named}");
        assert_eq!(
            common::tree_of(&outside),
            before,
            "{label}: the outside changed"
        );
        assert_invalid_path(answer, &label);
        assert_eq!(asked(&run), asked_before, "{label}: the worker was asked");
    }

    // A binary file behind the link is not written, and so is not refused; neither is a file that
    // is in the library.
    let run = Setup::new().with_worker(WORKER).start();
    let root = library(&run);
    prepare(&run, &root, Function::Continue);
    fs::create_dir_all(root.join("Bio/behind")).unwrap();
    let outside = linked_out(&run, &root, "Bio/behind");
    write_session(
        &root,
        json!([
            {"path": "Bio/behind/pic.png", "binary": true},
            {"path": "Bio/a.md", "binary": false, "mine": "m", "theirs": "t"},
        ]),
    );
    let before = common::tree_of(&outside);
    let asked_before = asked(&run);
    call(&run.core, &root, Function::Continue).expect("a session that stays in the library");
    assert_eq!(asked(&run), asked_before + 1);
    assert_eq!(common::tree_of(&outside), before);
}

/// A commit that a sync follows (the settings ask for it) looks at what the sync touches: the
/// conflict session, and the class files and index the sync reads again after a pull. With no sync
/// after the commit, the same links are no refusal.
#[test]
fn a_commit_that_syncs_after_itself_looks_where_a_sync_looks() {
    for place in [
        SESSION,
        "Bio/digests",
        "Bio/digests/a.md",
        ".arbor/arbor.db",
        ".arbor/arbor.db-journal",
    ] {
        for syncs in [true, false] {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            put(
                &root,
                ".arbor/settings.json",
                &json!({ "sync_after_commit": syncs }).to_string(),
            );
            if !root.join(place).exists() {
                a_session(&root);
            }
            let outside = linked_out(&run, &root, place);
            let before = common::tree_of(&outside);

            let answer = study_plan_toggle(
                &run.core,
                StudyPlanToggleArgs {
                    root: text(&root),
                    course: "Bio".into(),
                    task: "0123456789".into(),
                    done: true,
                },
            )
            .map(|answer| format!("{answer:?}"));

            let label = format!("syncs {syncs} / {place}");
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{label}: the outside changed"
            );
            if syncs {
                assert_invalid_path(answer, &label);
                assert_eq!(asked(&run), 0, "{label}");
            } else {
                // The stand-in has no plan to answer with: anything but a refused path will do.
                let error = answer.expect_err(&label);
                assert_ne!(error.message, "Invalid path", "{label}");
            }
        }
    }
}
