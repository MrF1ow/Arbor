//! Naming sources after their lectures (`apply_auto_names`) and renaming a lecture
//! (`rename_lecture`) through a started Core, with a stand-in for the worker: what each asks the
//! worker, what it refuses before asking, what it leaves when the library is busy, held or locked,
//! what a name that fails the path check does, and what a quit does to a call under way.
//! `api_lecture_names_real.rs` runs both against the real worker.
//!
//! Events are ordered with pipes the stand-in writes to and reads from, never with a sleep.

mod common;
mod core_support;

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::job_hub::ManualSync;
use arbor_core::job_scheduler::SyncOutcome;
use arbor_core::repo_locks::hold_repo_lock_within;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{job_ended, make_repository, submit_update, Running, Setup, WAIT};
use serde_json::{json, Value};

/// The flags the worker was started with are copied to `flags-seen`, so a test sees what a name
/// check left behind before the worker moved anything.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  update|generate)
    echo '{"type":"run_started"}'
    if [ -p "$here/job-enter" ]; then printf x > "$here/job-enter"; read x < "$here/job-gate"; fi
    echo '{"type":"run_done"}' ;;
  sync) echo '{"ok":true,"action":"pushed"}' ;;
  apply-auto-names|rename-lecture)
    cp "$3/.arbor/users/me@x.org/local/source-flags.json" "$here/flags-seen" 2>/dev/null
    if [ -p "$here/enter" ]; then printf x > "$here/enter"; read x < "$here/gate"; fi
    if [ -e "$here/stderr-$1" ]; then cat "$here/stderr-$1" >&2; fi
    if [ -e "$here/kill-$1" ]; then kill -9 $$; fi
    if [ -e "$here/stdout-$1" ]; then cat "$here/stdout-$1"; fi
    if [ -e "$here/exit-$1" ]; then exit "$(cat "$here/exit-$1")"; fi
    if [ -e "$here/stdout-$1" ]; then exit 0; fi
    case "$1" in
      apply-auto-names) echo '[]' ;;
      rename-lecture) echo '{"digest":"Bio/digests/a.md","title":"New","source_path":"Bio/New.pdf","source_renamed":true,"commit":"abc123","warning":null}' ;;
    esac ;;
esac
"#;

const DIGEST: &str = "Bio/digests/a.md";
const SOURCE: &str = "Bio/a.pdf";
const FLAGS: &str = ".arbor/users/me@x.org/local/source-flags.json";
const LOCAL: &str = ".arbor/users/me@x.org/local";

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// A library with one class, one lecture (`digests/a.md`, titled "Cells") and its source. The
/// manifest names the source of the lecture. `role` is the user's role in a shared library
/// (`"stranger"` for one who is not a member), or `None` for a library nobody shares.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join(DIGEST), "# Cells\n").unwrap();
    fs::write(root.join(SOURCE), "pdf").unwrap();
    manifest(
        &root,
        json!([{"digest_file": "digests/a.md", "source_path": SOURCE}]),
    );
    if let Some(role) = role {
        let members = if role == "stranger" {
            json!([{"email": "o@x.org", "role": "owner"}])
        } else {
            json!([{"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": role}])
        };
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor/library.json"),
            json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        )
        .unwrap();
    }
    root
}

fn manifest(root: &Path, records: Value) {
    fs::write(
        root.join("Bio/arbor-course.json"),
        json!({"version": 1, "records": records}).to_string(),
    )
    .unwrap();
}

/// Another source of the class with its lecture, its flag set.
fn add_source(root: &Path, name: &str, title: &str) -> String {
    let source = format!("Bio/{name}.pdf");
    fs::write(root.join(&source), "pdf").unwrap();
    fs::write(
        root.join(format!("Bio/digests/{name}.md")),
        format!("# {title}\n"),
    )
    .unwrap();
    let mut records: Vec<Value> =
        serde_json::from_slice::<Value>(&fs::read(root.join("Bio/arbor-course.json")).unwrap())
            .unwrap()["records"]
            .as_array()
            .unwrap()
            .clone();
    records.push(json!({"digest_file": format!("digests/{name}.md"), "source_path": source}));
    manifest(root, Value::Array(records));
    source
}

/// What is under the library, but for the index database: a job that runs writes there.
fn tree_without_the_database(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    common::tree_of(root)
        .into_iter()
        .filter(|(path, _)| !path.to_string_lossy().starts_with(".arbor/arbor.db"))
        .collect()
}

fn set_flags(root: &Path, entries: &[(&str, Value)]) {
    let file = root.join(FLAGS);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut doc = serde_json::Map::new();
    for (path, entry) in entries {
        doc.insert(path.to_string(), entry.clone());
    }
    fs::write(
        file,
        serde_json::to_string_pretty(&Value::Object(doc)).unwrap() + "\n",
    )
    .unwrap();
}

fn named() -> Value {
    json!({"auto_name": true, "rebuild": false, "replace_pending": false})
}

fn flags(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join(FLAGS)).unwrap()).unwrap()
}

fn auto(root: &Path) -> ApplyAutoNamesArgs {
    ApplyAutoNamesArgs { root: text(root) }
}

fn rename(root: &Path, title: &str) -> RenameLectureArgs {
    RenameLectureArgs {
        root: text(root),
        course: "Bio".into(),
        digest: "digests/a.md".into(),
        title: title.into(),
    }
}

/// Every call to the two commands' worker, with its arguments.
fn asked(run: &Running) -> Vec<String> {
    run.calls()
        .into_iter()
        .filter(|call| call.starts_with("apply-auto-names") || call.starts_with("rename-lecture"))
        .collect()
}

fn answer(run: &Running, command: &str, stdout: &str, stderr: &str, code: i32) {
    let put = |what: &str, body: &str| {
        fs::write(run.scratch.root.join(format!("{what}-{command}")), body).unwrap()
    };
    put("stdout", stdout);
    put("stderr", stderr);
    put("exit", &code.to_string());
}

fn kind_and_text(error: &ApiError) -> (ErrorKind, &str) {
    (error.kind, error.message.as_str())
}

const RENAME_BUSY: &str = "A job is running in this library. Rename the lecture when it finishes.";

fn moved(from: &str, to: &str) -> SourceMove {
    SourceMove {
        from: from.into(),
        to: to.into(),
    }
}

// --- apply_auto_names: what the worker says --------------------------------------------------

#[test]
fn apply_auto_names_asks_the_worker_and_gives_its_moves() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "[{\"from\":\"Bio/lecture-2.pdf\",\"to\":\"Bio/Cells.pdf\"}]\n",
        "",
        0,
    );

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(
        done,
        AutoNamesResult {
            moves: vec![moved("Bio/lecture-2.pdf", "Bio/Cells.pdf")],
            failures: vec![],
        }
    );
    assert_eq!(
        asked(&run),
        [format!("apply-auto-names --root {}", text(&root))]
    );
    // Nothing to name is the empty result.
    answer(&run, "apply-auto-names", "[]\n", "", 0);
    assert_eq!(
        apply_auto_names(&run.core, auto(&root)).unwrap(),
        AutoNamesResult::default()
    );
}

#[test]
fn apply_auto_names_with_some_sources_failing_is_a_partial_success() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "[{\"from\":\"Bio/a-2.pdf\",\"to\":\"Bio/Cells.pdf\"}]\n",
        "Couldn't name Bio/b-2.pdf: the file is gone.\nCouldn't name Bio/c-2.pdf: the commit failed.\n",
        1,
    );

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(
        done,
        AutoNamesResult {
            moves: vec![moved("Bio/a-2.pdf", "Bio/Cells.pdf")],
            failures: vec![
                "Couldn't name Bio/b-2.pdf: the file is gone.".into(),
                "Couldn't name Bio/c-2.pdf: the commit failed.".into(),
            ],
        }
    );
    assert_eq!(run.core.runner().hub().read(|s| s.commands_running()), 0);
}

#[test]
fn apply_auto_names_with_nothing_named_and_failures_is_an_error_with_their_lines() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "",
        "Couldn't name Bio/b-2.pdf: the file is gone.\nCouldn't name Bio/c-2.pdf: no title.\n",
        1,
    );

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "Couldn't name Bio/b-2.pdf: the file is gone.\nCouldn't name Bio/c-2.pdf: no title."
        )
    );
    assert_eq!(run.core.runner().hub().read(|s| s.commands_running()), 0);
}

/// What `uv run` writes to standard error before the worker's own lines.
const UV_CHATTER: &str = "Building arbor-worker @ file:///app/python\nBuilt arbor-worker @ file:///app/python\nUninstalled 1 package in 0.59ms\nInstalled 1 package in 1ms\n";

#[test]
fn apply_auto_names_partial_success_lists_only_the_workers_failure_lines() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "[{\"from\":\"Bio/a-2.pdf\",\"to\":\"Bio/Cells.pdf\"}]\n",
        &format!(
            "{UV_CHATTER}Couldn't name Bio/b-2.pdf after its title: the file is gone.\nCouldn't finish an earlier change to Bio/c.pdf: not UTF-8.\n"
        ),
        1,
    );

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(done.moves, vec![moved("Bio/a-2.pdf", "Bio/Cells.pdf")]);
    assert_eq!(
        done.failures,
        [
            "Couldn't name Bio/b-2.pdf after its title: the file is gone.",
            "Couldn't finish an earlier change to Bio/c.pdf: not UTF-8."
        ]
    );
}

#[test]
fn apply_auto_names_with_nothing_named_reports_only_the_workers_failure_lines() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "",
        &format!("{UV_CHATTER}Couldn't name Bio/b-2.pdf after its title: no title.\n"),
        1,
    );

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "Couldn't name Bio/b-2.pdf after its title: no title."
        )
    );
}

#[test]
fn apply_auto_names_refused_whole_says_the_workers_own_line_not_the_build_lines() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "",
        &format!("{UV_CHATTER}A sync is half done in this library. Finish it first.\n"),
        1,
    );

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "A sync is half done in this library. Finish it first."
        )
    );
    // The viewer's refusal and "busy" keep the kinds the text of a worker's error gives them.
    answer(
        &run,
        "apply-auto-names",
        "",
        &format!("{VIEWER_WRITE_DENIED}\n"),
        1,
    );
    assert_eq!(
        apply_auto_names(&run.core, auto(&root)).unwrap_err().kind,
        ErrorKind::Invalid
    );
    answer(
        &run,
        "apply-auto-names",
        "",
        "The library is busy. Try again in a moment.\n",
        1,
    );
    assert_eq!(
        apply_auto_names(&run.core, auto(&root)).unwrap_err().kind,
        ErrorKind::Busy
    );
}

#[test]
fn apply_auto_names_partial_success_without_a_recognised_failure_line_still_says_why() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "apply-auto-names",
        "[{\"from\":\"Bio/a-2.pdf\",\"to\":\"Bio/Cells.pdf\"}]\n",
        &format!("{UV_CHATTER}Something else went wrong.\n"),
        1,
    );

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(done.moves.len(), 1);
    assert_eq!(done.failures, ["Something else went wrong."]);
}

#[test]
fn an_answer_that_is_not_a_list_of_moves_is_an_error() {
    let run = start();
    let root = library(&run, None);
    answer(&run, "apply-auto-names", "{\"from\":\"x\"}\n", "", 0);

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "The worker's answer to apply-auto-names was not a list of moves."
        )
    );
}

// --- the viewer -----------------------------------------------------------------------------

#[test]
fn a_viewer_a_stranger_and_a_broken_member_list_are_refused_auto_names_and_rename_before_anything()
{
    for role in [Some("viewer"), Some("stranger"), Some("broken")] {
        let run = start();
        let root = library(&run, role.filter(|role| *role != "broken"));
        if role == Some("broken") {
            fs::create_dir_all(root.join(".arbor")).unwrap();
            fs::write(root.join(".arbor/library.json"), "[").unwrap();
        }
        let source = add_source(&root, "b", "Intro... part 2");
        set_flags(&root, &[(&source, named())]);
        let before = common::tree_of(&root);

        let named_all = apply_auto_names(&run.core, auto(&root)).unwrap_err();
        let renamed = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();

        for error in [&named_all, &renamed] {
            if role == Some("broken") {
                assert_eq!(
                    kind_and_text(error),
                    (ErrorKind::Io, "Invalid library.json"),
                    "{role:?}"
                );
            } else {
                assert_eq!(
                    kind_and_text(error),
                    (ErrorKind::Invalid, VIEWER_WRITE_DENIED),
                    "{role:?}"
                );
            }
        }
        assert!(asked(&run).is_empty(), "{role:?}: the worker was asked");
        assert_eq!(
            common::tree_of(&root),
            before,
            "{role:?}: something changed"
        );
        let hub = run.core.runner().hub();
        assert!(
            !hub.read(|jobs| jobs.is_active_for(&text(&root), None)),
            "{role:?}: something is registered"
        );
        assert!(
            !root.join(".git/arbor-locks/git.lock").exists(),
            "{role:?}: the library was locked"
        );
    }
}

#[test]
fn a_rename_opens_the_watch_window_of_the_library_and_a_refused_one_does_not() {
    let start = || {
        Setup::new()
            .with_worker(WORKER)
            .with_timings(Timings {
                watch_ignore: Duration::from_secs(3600),
                ..Timings::fast()
            })
            .start()
    };
    let run = start();
    let root = library(&run, None);
    assert!(!run.core.watch_window_open(&root));
    rename_lecture(&run.core, rename(&root, "New")).unwrap();
    assert!(run.core.watch_window_open(&root), "after a rename");
    let run = start();
    let root = library(&run, Some("viewer"));
    rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
    assert!(
        !run.core.watch_window_open(&root),
        "a refused rename opened one"
    );
}

#[test]
fn an_editor_an_owner_and_a_library_nobody_shares_may_name_and_rename() {
    for role in [Some("editor"), Some("owner"), None] {
        let run = start();
        let root = library(&run, role);
        apply_auto_names(&run.core, auto(&root)).unwrap();
        rename_lecture(&run.core, rename(&root, "New")).unwrap();
        assert_eq!(asked(&run).len(), 2, "{role:?}");
    }
}

// --- a library that is busy or held -----------------------------------------------------------

#[test]
fn apply_auto_names_does_nothing_while_a_job_runs() {
    let run = start();
    let root = library(&run, None);
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(done, AutoNamesResult::default());
    assert!(asked(&run).is_empty());
    let hub = run.core.runner().hub();
    assert_eq!(
        hub.queued_tickets().len(),
        0,
        "it did not queue behind the job"
    );
    assert_eq!(hub.read(|s| s.commands_running()), 0);
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

#[test]
fn apply_auto_names_does_nothing_while_the_library_is_held_for_a_sync_conflict() {
    let run = start();
    let root = library(&run, None);
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").ok();
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
    let source = add_source(&root, "b", "Intro... part 2");
    set_flags(&root, &[(&source, named())]);
    let before = common::tree_of(&root);

    let done = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(
        done,
        AutoNamesResult::default(),
        "the same empty result as while a job runs"
    );
    assert!(asked(&run).is_empty());
    assert_eq!(
        common::tree_of(&root),
        before,
        "a held library's flags are not cleared"
    );
}

#[test]
fn apply_auto_names_does_nothing_while_a_sync_runs_and_runs_once_it_ended() {
    let run = start();
    let root = library(&run, None);
    let key = text(&root);
    let hub = run.core.runner().hub().clone();
    assert_eq!(hub.begin_manual_sync(&key), ManualSync::Begun);

    let held = apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(held, AutoNamesResult::default());
    assert!(asked(&run).is_empty(), "held by the sync: no worker");
    hub.sync_done(&key, SyncOutcome::Ok);
    answer(
        &run,
        "apply-auto-names",
        "[{\"from\":\"Bio/lec.pdf\",\"to\":\"Bio/Cells.pdf\"}]\n",
        "",
        0,
    );
    let done = apply_auto_names(&run.core, auto(&root)).unwrap();
    assert_eq!(done.moves, vec![moved("Bio/lec.pdf", "Bio/Cells.pdf")]);
    assert_eq!(asked(&run).len(), 1);
}

#[test]
fn a_command_that_waited_for_the_repo_lock_runs_when_the_sync_that_held_it_ended_clean_and_stops_when_it_ended_in_a_conflict(
) {
    for (conflict, names) in [(false, true), (true, true), (false, false), (true, false)] {
        let label = format!("conflict: {conflict}, names: {names}");
        let setup = Setup::new().with_worker(WORKER).with_timings(Timings {
            import_repo_lock: Duration::from_secs(300),
            ..Timings::fast()
        });
        let run = setup.start();
        let root = library(&run, None);
        let source = add_source(&root, "b", "Intro... part 2");
        set_flags(&root, &[(&source, named())]);
        let held = hold_repo_lock_within(&root, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let core = run.core.clone();
        let rename_args = rename(&root, "New");
        let name_args = auto(&root);
        let call = std::thread::spawn(move || {
            if names {
                apply_auto_names(&core, name_args).map(|_| ())
            } else {
                rename_lecture(&core, rename_args).map(|_| ())
            }
        });
        // The command is registered, so its next step is the lock, which is held.
        assert!(
            core_support::until(WAIT, || run
                .core
                .runner()
                .hub()
                .read(|sched| sched.commands_running())
                == 1),
            "{label}: the command never began"
        );
        assert!(asked(&run).is_empty(), "{label}");
        assert_eq!(flags(&root)[&source]["auto_name"], json!(true), "{label}");
        if conflict {
            fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
        }
        drop(held);

        let answered = call.join().unwrap();

        if conflict {
            if names {
                answered.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            } else {
                let error = answered.unwrap_err();
                assert_eq!(
                    kind_and_text(&error),
                    (ErrorKind::Busy, RENAME_BUSY),
                    "{label}"
                );
            }
            assert!(asked(&run).is_empty(), "{label}");
            assert_eq!(
                flags(&root)[&source]["auto_name"],
                json!(true),
                "{label}: a flag was cleared for a library that is held"
            );
        } else {
            answered.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(asked(&run).len(), 1, "{label}");
        }
        assert_eq!(
            run.core
                .runner()
                .hub()
                .read(|sched| sched.commands_running()),
            0,
            "{label}"
        );
    }
}

// --- the names a model chose ------------------------------------------------------------------

#[test]
fn a_name_the_path_check_refuses_is_skipped_with_a_log_line_before_the_worker_is_asked() {
    let run = start();
    let root = library(&run, None);
    let refused = add_source(&root, "r", "Intro... part 2");
    let fine = add_source(&root, "f", "Cell Respiration");
    set_flags(
        &root,
        &[(&refused, named()), (&fine, named()), (SOURCE, named())],
    );
    let enter = Fifo::new(&run.scratch.root, "enter");
    let gate = Fifo::new(&run.scratch.root, "gate");
    let seen_by_worker = RefCell::new(Value::Null);
    let args = auto(&root);
    let core = run.core.clone();
    let call = std::thread::spawn(move || apply_auto_names(&core, args));
    enter.wait(WAIT);
    // The worker is running: what the check did is done.
    *seen_by_worker.borrow_mut() =
        serde_json::from_slice(&fs::read(run.scratch.root.join("flags-seen")).unwrap()).unwrap();
    gate.signal(WAIT);
    call.join().unwrap().unwrap();

    let seen = seen_by_worker.borrow().clone();
    assert!(
        seen.get(&refused).is_none(),
        "{seen}: the refused source still has its flag"
    );
    assert_eq!(seen[&fine]["auto_name"], json!(true));
    assert_eq!(seen[SOURCE]["auto_name"], json!(true));
    assert_eq!(
        flags(&root)
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        {
            let mut kept = [fine.clone(), SOURCE.to_string()];
            kept.sort();
            kept
        }
    );
    assert_eq!(
        fs::read(root.join(&refused)).unwrap(),
        b"pdf",
        "the source keeps its name"
    );
    let lines: Vec<String> = run
        .log()
        .lines()
        .filter(|line| line.contains("path check"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "one line for the one refused name: {lines:?}"
    );
    for secret in ["Intro", "part 2", "Bio/r", "r.pdf", "Cell"] {
        assert!(!lines[0].contains(secret), "{secret}: {}", lines[0]);
    }
    assert_eq!(asked(&run).len(), 1, "the others are named as always");
}

#[test]
fn a_source_the_worker_leaves_to_itself_keeps_its_flag_and_the_worker_is_asked() {
    let run = start();
    let root = library(&run, None);
    // No lecture yet; the file is gone; a name that is its own with the case aside; no title.
    let no_lecture = "Bio/no-lecture.pdf";
    fs::write(root.join(no_lecture), "pdf").unwrap();
    let gone = add_source(&root, "gone", "Intro... gone");
    fs::remove_file(root.join(&gone)).unwrap();
    let own = add_source(&root, "own", "x");
    fs::write(root.join("Bio/digests/own.md"), "# OWN\n").unwrap();
    let untitled = add_source(&root, "untitled", "x");
    fs::write(root.join("Bio/digests/untitled.md"), "no heading\n").unwrap();
    // A name of its own that the path check would refuse for its `..`: the worker leaves it, so
    // Core does not clear the flag or say a name was refused.
    let dotted = add_source(&root, "one..two", "one..two");
    set_flags(
        &root,
        &[
            (no_lecture, named()),
            (&gone, named()),
            (&untitled, named()),
            (&own, named()),
            (&dotted, named()),
            ("Bio//escape.pdf", named()),
            ("a", named()),
        ],
    );
    let before = fs::read(root.join(FLAGS)).unwrap();

    apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(
        fs::read(root.join(FLAGS)).unwrap(),
        before,
        "no flag was touched"
    );
    assert!(!run.log().contains("path check"), "{}", run.log());
    assert_eq!(asked(&run).len(), 1);
}

#[test]
fn a_flag_set_by_hand_to_a_number_counts_as_set_as_the_worker_reads_it() {
    let run = start();
    let root = library(&run, None);
    let refused = add_source(&root, "r", "Intro... part 2");
    set_flags(&root, &[(&refused, json!({"auto_name": 1, "rebuild": 0}))]);

    apply_auto_names(&run.core, auto(&root)).unwrap();

    assert!(flags(&root).get(&refused).is_none());
    assert_eq!(asked(&run).len(), 1);
}

#[test]
fn a_flags_lock_that_stays_held_stops_the_command_before_the_worker_with_the_flags_as_they_were() {
    let run = start();
    let root = library(&run, None);
    let refused = add_source(&root, "r", "Intro... part 2");
    set_flags(&root, &[(&refused, named())]);
    let before = fs::read(root.join(FLAGS)).unwrap();
    let lock = fs::File::create(root.join(LOCAL).join("source-flags.lock")).unwrap();
    lock.lock().unwrap();

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "Couldn't update the library's flags. Try again."
        )
    );
    drop(lock);
    assert!(asked(&run).is_empty());
    assert_eq!(fs::read(root.join(FLAGS)).unwrap(), before);
    assert_eq!(run.core.runner().hub().read(|s| s.commands_running()), 0);
}

#[test]
fn a_repo_lock_that_stays_held_is_busy_and_clears_no_flag() {
    let run = start();
    let root = library(&run, None);
    let refused = add_source(&root, "r", "Intro... part 2");
    set_flags(&root, &[(&refused, named())]);
    let before = fs::read(root.join(FLAGS)).unwrap();
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Busy,
            "The library is busy. Try again in a moment."
        )
    );
    drop(held);
    assert!(asked(&run).is_empty());
    assert_eq!(fs::read(root.join(FLAGS)).unwrap(), before);
}

// --- rename_lecture -----------------------------------------------------------------------------

#[test]
fn rename_lecture_asks_the_worker_with_the_trimmed_title_and_gives_the_typed_result() {
    let run = start();
    let root = library(&run, None);

    let done = rename_lecture(&run.core, rename(&root, "  New  ")).unwrap();

    assert_eq!(
        done,
        RenameLectureResult {
            digest: DIGEST.into(),
            title: "New".into(),
            source_path: Some("Bio/New.pdf".into()),
            source_renamed: true,
            commit: Some("abc123".into()),
            warning: None,
        }
    );
    assert_eq!(
        asked(&run),
        [format!(
            "rename-lecture --root {} --course Bio --digest digests/a.md --title=New",
            text(&root)
        )]
    );
    // The class-relative form is the same lecture.
    let mut other = rename(&root, "New");
    other.digest = DIGEST.into();
    rename_lecture(&run.core, other).unwrap();
    assert_eq!(asked(&run)[0], asked(&run)[1]);
}

#[test]
fn a_rename_the_worker_answers_without_a_source_or_a_commit_is_typed_too() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "rename-lecture",
        "{\"digest\":\"Bio/digests/a.md\",\"title\":\"New\",\"source_path\":null,\"source_renamed\":false,\"commit\":null,\"warning\":null,\"later\":1}\n",
        "",
        0,
    );

    let done = rename_lecture(&run.core, rename(&root, "New")).unwrap();

    assert_eq!(done.source_path, None);
    assert!(!done.source_renamed);
    assert_eq!(done.commit, None);
    // A required field that is missing is an invalid answer.
    answer(&run, "rename-lecture", "{\"digest\":\"x\"}\n", "", 0);
    let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
}

#[test]
fn a_title_that_starts_with_a_dash_reaches_the_worker_as_a_title_and_not_as_an_option() {
    let run = start();
    let root = library(&run, None);

    rename_lecture(&run.core, rename(&root, "--keep-source-name")).unwrap();
    rename_lecture(&run.core, rename(&root, "-5 cells")).unwrap();

    let calls = asked(&run);
    assert!(
        calls[0].ends_with("--title=--keep-source-name"),
        "{}",
        calls[0]
    );
    assert!(calls[1].ends_with("--title=-5 cells"), "{}", calls[1]);
    assert!(!calls[0].contains(" --keep-source-name"), "{}", calls[0]);
}

#[test]
fn a_title_the_worker_would_refuse_is_invalid_and_nothing_is_asked_registered_or_locked() {
    let run = start();
    let root = library(&run, None);
    let before = common::tree_of(&root);
    let long = "x".repeat(121);
    let table: [(&str, &str); 8] = [
        ("", "The title can't be empty."),
        ("   ", "The title can't be empty."),
        ("\t\n", "The title can't be empty."),
        ("\u{1f}", "The title can't be empty."),
        (&long, "Keep the title under 120 characters."),
        ("bell\u{7}", "Invalid title"),
        ("del\u{7f}", "Invalid title"),
        ("c1\u{80}", "Invalid title"),
    ];
    for (title, words) in table {
        let error = rename_lecture(&run.core, rename(&root, title)).unwrap_err();
        assert_eq!(
            kind_and_text(&error),
            (ErrorKind::Invalid, words),
            "{title:?}"
        );
    }
    assert!(asked(&run).is_empty());
    assert_eq!(common::tree_of(&root), before);
    assert!(!root.join(".git/arbor-locks/git.lock").exists());
    // 120 characters, and white space that collapses, pass.
    rename_lecture(&run.core, rename(&root, &"x".repeat(120))).unwrap();
    rename_lecture(&run.core, rename(&root, &format!("{}  ", "x ".repeat(59)))).unwrap();
    assert_eq!(asked(&run).len(), 2);
}

#[test]
fn a_rename_is_refused_while_a_job_runs_a_sync_runs_or_a_conflict_holds_and_changes_nothing() {
    let run = start();
    let root = library(&run, None);
    let key = text(&root);
    let hub = run.core.runner().hub().clone();
    let source = add_source(&root, "b", "Intro... part 2");
    set_flags(&root, &[(&source, named())]);
    let refused = |label: &str| {
        let before = tree_without_the_database(&root);
        let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
        assert_eq!(
            kind_and_text(&error),
            (ErrorKind::Busy, RENAME_BUSY),
            "{label}"
        );
        assert!(asked(&run).is_empty(), "{label}");
        assert_eq!(tree_without_the_database(&root), before, "{label}");
    };

    // A job that runs.
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);
    refused("a job runs");
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    // A sync that runs, and one that ended in a conflict.
    assert_eq!(hub.begin_manual_sync(&key), ManualSync::Begun);
    refused("a sync runs");
    hub.sync_done(&key, SyncOutcome::Conflict);
    refused("a conflict is open");
    hub.conflict_resolved(&key);
    // The session file alone is a hold too.
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
    let before_session = common::tree_of(&root);
    let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
    assert_eq!(kind_and_text(&error), (ErrorKind::Busy, RENAME_BUSY));
    assert_eq!(common::tree_of(&root), before_session);
    // Seeing the session file held the library; ending the session lets it go.
    fs::remove_file(root.join(".arbor/sync-conflict.json")).unwrap();
    hub.conflict_resolved(&key);
    rename_lecture(&run.core, rename(&root, "New")).unwrap();
    assert_eq!(asked(&run).len(), 1);
}

/// Runs `call` on a thread of its own and gives what it said once the stand-in has been let go.
fn while_the_command_runs<T: Send + 'static>(
    run: &Running,
    call: impl FnOnce(Arc<Core>) -> T + Send + 'static,
    meanwhile: impl FnOnce(&Running),
) -> T {
    let enter = Fifo::new(&run.scratch.root, "enter");
    let gate = Fifo::new(&run.scratch.root, "gate");
    let core = run.core.clone();
    let thread = std::thread::spawn(move || call(core));
    enter.wait(WAIT);
    meanwhile(run);
    gate.signal(WAIT);
    thread.join().unwrap()
}

#[test]
fn a_job_submitted_while_a_rename_or_the_auto_names_run_waits_and_starts_when_they_end_however_they_end(
) {
    for (label, names, ends_well) in [
        ("rename succeeds", false, true),
        ("rename fails", false, false),
        ("names succeed", true, true),
        ("names fail", true, false),
    ] {
        let run = start();
        let root = library(&run, None);
        if !ends_well {
            let command = if names {
                "apply-auto-names"
            } else {
                "rename-lecture"
            };
            answer(&run, command, "", "Lecture not found\n", 1);
        }
        let (rename_args, name_args) = (rename(&root, "New"), auto(&root));
        let job = RefCell::new(String::new());
        let said = while_the_command_runs(
            &run,
            move |core| {
                if names {
                    apply_auto_names(&core, name_args).map(drop)
                } else {
                    rename_lecture(&core, rename_args).map(drop)
                }
            },
            |run| {
                *job.borrow_mut() = submit_update(&run.core, &root, "Bio", 1);
                assert!(
                    run.calls_to("update").is_empty(),
                    "{label}: a job started beside it"
                );
            },
        );
        assert_eq!(said.is_ok(), ends_well, "{label}");
        let id = job.borrow().clone();
        run.events
            .wait_until("the queued job to end", |events| job_ended(events, &id));
        assert_eq!(run.calls_to("update").len(), 1, "{label}");
    }
}

#[test]
fn a_rename_holds_the_whole_library_and_a_second_command_is_refused_while_one_runs() {
    let run = start();
    let root = library(&run, None);
    let key = text(&root);
    let args = rename(&root, "New");
    let seen = RefCell::new(None);
    let second = RefCell::new(None);

    let first = while_the_command_runs(
        &run,
        move |core| rename_lecture(&core, args),
        |run| {
            let hub = run.core.runner().hub();
            *seen.borrow_mut() = Some((
                hub.read(|sched| sched.is_active_for(&key, None)),
                hub.read(|sched| sched.is_active_for(&key, Some("Chemistry"))),
            ));
            *second.borrow_mut() = Some(rename_lecture(&run.core, rename(&root, "Other")));
        },
    );

    assert!(first.is_ok());
    assert_eq!(*seen.borrow(), Some((true, true)));
    let refused = second.borrow_mut().take().unwrap().unwrap_err();
    assert_eq!(kind_and_text(&refused), (ErrorKind::Busy, RENAME_BUSY));
    assert!(!run
        .core
        .runner()
        .hub()
        .read(|sched| sched.is_active_for(&text(&root), None)));
}

#[test]
fn a_rename_whose_repo_lock_stays_held_is_busy_and_asks_nothing() {
    let run = start();
    let root = library(&run, None);
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();

    let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Busy,
            "The library is busy. Try again in a moment."
        )
    );
    assert!(asked(&run).is_empty());
    drop(held);
    rename_lecture(&run.core, rename(&root, "New")).unwrap();
}

#[test]
fn what_the_worker_says_of_a_rename_is_read_as_v063_read_it() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "rename-lecture",
        "",
        "Installed 3 packages\n\nLecture not found: Bio/digests/a.md\n",
        1,
    );
    let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (ErrorKind::Io, "Lecture not found: Bio/digests/a.md")
    );
    answer(
        &run,
        "rename-lecture",
        "",
        "A job is running in this library. Rename the lecture when it finishes.\n",
        1,
    );
    let error = rename_lecture(&run.core, rename(&root, "New")).unwrap_err();
    assert_eq!(error.message, RENAME_BUSY);
    answer(&run, "rename-lecture", "", "boom\n", 3);
    assert_eq!(
        rename_lecture(&run.core, rename(&root, "New"))
            .unwrap_err()
            .message,
        "worker failed (exit 3): boom"
    );
}

// --- the file name of a typed title ------------------------------------------------------------

fn keeps_the_source_name(call: &str) -> bool {
    call.ends_with(" --keep-source-name")
}

#[test]
fn a_typed_title_whose_file_name_is_refused_changes_the_title_and_keeps_the_source_name() {
    let run = start();
    let root = library(&run, None);

    rename_lecture(&run.core, rename(&root, "Intro... part 2")).unwrap();
    rename_lecture(&run.core, rename(&root, "Cell Respiration")).unwrap();

    let calls = asked(&run);
    assert!(keeps_the_source_name(&calls[0]), "{}", calls[0]);
    assert!(calls[0].contains("--title=Intro... part 2"), "{}", calls[0]);
    assert!(!keeps_the_source_name(&calls[1]), "{}", calls[1]);
    let lines: Vec<String> = run
        .log()
        .lines()
        .filter(|line| line.contains("path check"))
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for secret in ["Intro", "part 2", "a.pdf", "Bio", "Cell"] {
        assert!(!lines[0].contains(secret), "{secret}: {}", lines[0]);
    }
}

#[test]
fn a_title_is_checked_as_the_worker_will_name_the_source_and_only_when_it_will_move() {
    let run = start();
    let root = library(&run, None);
    // The source is shared by two lectures: the worker leaves its name.
    manifest(
        &root,
        json!([
            {"digest_file": "digests/a.md", "source_path": SOURCE},
            {"digest_file": "digests/other.md", "source_path": SOURCE},
        ]),
    );
    rename_lecture(&run.core, rename(&root, "Intro... shared")).unwrap();
    // The source file is gone.
    manifest(
        &root,
        json!([{"digest_file": "digests/a.md", "source_path": SOURCE}]),
    );
    fs::remove_file(root.join(SOURCE)).unwrap();
    rename_lecture(&run.core, rename(&root, "Intro... gone")).unwrap();
    // The title makes the name the source has.
    fs::write(root.join(SOURCE), "pdf").unwrap();
    fs::rename(root.join(SOURCE), root.join("Bio/Intro... same.pdf")).unwrap();
    manifest(
        &root,
        json!([{"digest_file": "digests/a.md", "source_path": "Bio/Intro... same.pdf"}]),
    );
    rename_lecture(&run.core, rename(&root, "Intro... same")).unwrap();
    // The lecture has no source.
    manifest(&root, json!([]));
    rename_lecture(&run.core, rename(&root, "Intro... none")).unwrap();
    for call in asked(&run) {
        assert!(!keeps_the_source_name(&call), "{call}");
    }
    assert!(
        !run.log().contains("path check"),
        "no line for a name the worker would not use: {}",
        run.log()
    );
}

// --- a quit ----------------------------------------------------------------------------------------

#[test]
fn a_call_under_way_when_arbor_quits_is_ended_at_the_grace_gives_busy_and_frees_the_library() {
    for names in [true, false] {
        let mut setup = Setup::new().with_worker(WORKER);
        setup.quit_grace = Some(Duration::from_millis(150));
        let run = setup.start();
        let root = library(&run, None);
        let enter = Fifo::new(&run.scratch.root, "enter");
        // The stand-in reads this pipe and nobody writes to it: only the quit ends it.
        let _gate = Fifo::new(&run.scratch.root, "gate");
        let (rename_args, name_args) = (rename(&root, "New"), auto(&root));
        let core = run.core.clone();
        let call = std::thread::spawn(move || {
            if names {
                apply_auto_names(&core, name_args).map(drop)
            } else {
                rename_lecture(&core, rename_args).map(drop)
            }
        });
        enter.wait(WAIT);

        run.core.shutdown();

        let error = call.join().unwrap().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Busy, "{names}: {error:?}");
        assert_eq!(error.message, "worker pool shut down", "{names}");
        assert_eq!(
            run.core.runner().hub().read(|hub| hub.commands_running()),
            0
        );
        assert_eq!(run.core.fleet().counts(), (0, 0));
        // New calls are refused as the quit refuses all work.
        for error in [
            apply_auto_names(&run.core, auto(&root)).unwrap_err(),
            rename_lecture(&run.core, rename(&root, "New")).unwrap_err(),
        ] {
            assert_eq!(
                kind_and_text(&error),
                (ErrorKind::Busy, "Arbor is quitting.")
            );
        }
        assert_eq!(asked(&run).len(), 1, "no worker was asked after the quit");
    }
}

#[test]
fn nothing_is_logged_of_what_a_lecture_a_title_or_the_worker_said() {
    let run = start();
    let root = library(&run, None);
    answer(
        &run,
        "rename-lecture",
        "",
        "Title: Secret Lecture Name\n",
        1,
    );
    let _ = rename_lecture(&run.core, rename(&root, "Secret Title... Two"));
    answer(
        &run,
        "apply-auto-names",
        "",
        "Couldn't name Bio/secret.pdf after its title: Secret Name\n",
        1,
    );
    let _ = apply_auto_names(&run.core, auto(&root));
    let log = run.log();
    for secret in ["Secret", "secret"] {
        assert!(!log.contains(secret), "{secret}: {log}");
    }
}

/// One table of equivalent forms: each is refused as `Invalid` before any file work, the worker
/// is not asked, nothing is registered and nothing in the library changes.
#[test]
fn awkward_class_digest_and_title_forms_are_refused_before_any_file_work() {
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join("Chem/digests")).unwrap();
    let before = common::tree_of(&root);
    let outside = text(&run.scratch.dir.path().join("elsewhere"));

    for course in common::awkward::LECTURE_CLASSES {
        let error = rename_lecture(
            &run.core,
            RenameLectureArgs {
                course: course.into(),
                ..rename(&root, "New")
            },
        )
        .expect_err(&format!("class {course:?} was taken"));
        assert_eq!(error.kind, ErrorKind::Invalid, "class {course:?}");
    }
    for digest in common::awkward::lecture_digests(&outside) {
        let error = rename_lecture(
            &run.core,
            RenameLectureArgs {
                digest: digest.clone(),
                ..rename(&root, "New")
            },
        )
        .expect_err(&format!("digest {digest:?} was taken"));
        assert_eq!(error.kind, ErrorKind::Invalid, "digest {digest:?}");
    }
    assert!(asked(&run).is_empty());
    assert_eq!(common::tree_of(&root), before);
    assert_eq!(
        run.core
            .runner()
            .hub()
            .read(|sched| sched.commands_running()),
        0
    );
}

#[test]
fn both_refuse_a_library_that_is_not_absolute_or_not_there_as_the_other_functions_do() {
    let run = start();
    let root = library(&run, None);
    let gone = run.scratch.dir.path().join("no-such-library");

    let mut args = auto(&root);
    args.root = "relative/lib".into();
    assert_eq!(
        apply_auto_names(&run.core, args).unwrap_err().kind,
        ErrorKind::Invalid
    );
    let mut args = rename(&root, "New");
    args.root = "relative/lib".into();
    assert_eq!(
        rename_lecture(&run.core, args).unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert_eq!(
        apply_auto_names(&run.core, auto(&gone)).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        rename_lecture(&run.core, rename(&gone, "New"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert!(asked(&run).is_empty());
}

// --- what a failed run says, and which record of a manifest decides ----------------------------

/// A failure line in a run that ended any way but the exit 1 of a refusal is not the answer: it is
/// told as v0.6.3 told any other end, with the code or the stop.
#[test]
fn a_run_that_ends_any_other_way_than_exit_1_says_so_with_the_workers_last_line() {
    let run = start();
    let root = library(&run, None);
    let line = "Couldn't name Bio/b-2.pdf after its title: the file is gone.\n";
    answer(&run, "apply-auto-names", "", line, 2);

    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "worker failed (exit 2): Couldn't name Bio/b-2.pdf after its title: the file is gone."
        )
    );
    answer(&run, "apply-auto-names", "", line, 0);
    fs::write(run.scratch.root.join("kill-apply-auto-names"), "").unwrap();
    let error = apply_auto_names(&run.core, auto(&root)).unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "worker was stopped: Couldn't name Bio/b-2.pdf after its title: the file is gone."
        )
    );
}

/// The worker takes a digest whose name ends in a newline for a lecture's, so it goes on to name
/// its source: the name is looked at like any other.
#[test]
fn a_lecture_whose_digest_ends_in_a_newline_has_its_name_checked_too() {
    let run = start();
    let root = library(&run, None);
    let source = "Bio/s.pdf";
    fs::write(root.join(source), "pdf").unwrap();
    fs::write(root.join("Bio/digests/r.md\n"), "# Intro... part 2\n").unwrap();
    manifest(
        &root,
        json!([{"digest_file": "digests/r.md\n", "source_path": source}]),
    );
    set_flags(&root, &[(source, named())]);

    apply_auto_names(&run.core, auto(&root)).unwrap();

    assert!(flags(&root).get(source).is_none());
    assert!(run.log().contains("path check"));
}

/// The worker refuses a manifest whose `sources` is not an object, and names nothing from it: the
/// flag of a source in it stays for when the manifest is whole again.
#[test]
fn a_source_in_a_manifest_the_worker_refuses_keeps_its_flag() {
    let run = start();
    let root = library(&run, None);
    let source = add_source(&root, "r", "Intro... part 2");
    let path = root.join("Bio/arbor-course.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["sources"] = json!([]);
    fs::write(&path, doc.to_string()).unwrap();
    set_flags(&root, &[(&source, named())]);

    apply_auto_names(&run.core, auto(&root)).unwrap();

    assert_eq!(flags(&root)[&source]["auto_name"], json!(true));
    assert!(!run.log().contains("path check"));
}

/// The worker leaves the empty and `.` parts of a source's path out, so it moves the file of a path
/// that ends in a slash too, and of a full path into the library: the name it would get is looked
/// at like any other.
#[test]
fn a_rename_looks_at_the_new_name_of_a_source_however_its_path_is_written() {
    for path in [
        "Bio/a.pdf/",
        "Bio/a.pdf/.",
        "Bio//a.pdf",
        "<library>/Bio/a.pdf",
    ] {
        let run = start();
        let root = library(&run, None);
        let path = path.replace("<library>", &text(&root));
        manifest(
            &root,
            json!([{"digest_file": "digests/a.md", "source_path": path}]),
        );

        rename_lecture(&run.core, rename(&root, "Intro... part 2")).unwrap();

        let calls = asked(&run);
        assert!(keeps_the_source_name(&calls[0]), "{path}: {}", calls[0]);
        assert!(run.log().contains("path check"), "{path}");
    }
}

/// A command's own commit can sync and leave a conflict, and its worker can fail after that: the
/// library is held all the same, and a job that waited behind the command does not start into it.
#[test]
fn a_conflict_left_by_a_worker_that_then_fails_holds_the_library_and_what_waits() {
    for (command, code) in [
        ("apply-auto-names", 2),
        ("apply-auto-names", 1),
        ("rename-lecture", 1),
    ] {
        let run = start();
        let root = library(&run, None);
        let label = format!("{command} exit {code}");
        answer(&run, command, "", "push refused\n", code);
        let enter = Fifo::new(&run.scratch.root, "enter");
        let gate = Fifo::new(&run.scratch.root, "gate");
        let (core, from) = (run.core.clone(), root.clone());
        let call = std::thread::spawn(move || match command {
            "rename-lecture" => rename_lecture(&core, rename(&from, "New")).map(drop),
            _ => apply_auto_names(&core, auto(&from)).map(drop),
        });
        enter.wait(WAIT);
        let job = submit_update(&run.core, &root, "Bio", 1);
        // What the worker's sync writes when it stops at a conflict.
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
        gate.signal(WAIT);

        call.join().unwrap().unwrap_err();

        let key = text(&root);
        run.core.runner().hub().read(|sched| {
            assert!(sched.is_conflicted(&key), "{label}");
            assert_eq!(sched.running_in_library(&key), 0, "{label}");
            assert!(sched.queued().iter().any(|t| t.id == job), "{label}");
        });
        assert!(run.calls_to("update").is_empty(), "{label}");
    }
}

/// A source with two lectures is named after the first record the worker finds for it, which
/// decides whether its name is one the path check refuses.
#[test]
fn the_first_record_of_a_source_decides_the_name_the_check_looks_at() {
    for (first, second, refused) in [("r", "f", true), ("f", "r", false)] {
        let run = start();
        let root = library(&run, None);
        let source = "Bio/s.pdf";
        fs::write(root.join(source), "pdf").unwrap();
        fs::write(root.join("Bio/digests/r.md"), "# Intro... part 2\n").unwrap();
        fs::write(root.join("Bio/digests/f.md"), "# Cell Respiration\n").unwrap();
        manifest(
            &root,
            json!([
                {"digest_file": format!("digests/{first}.md"), "source_path": source},
                {"digest_file": format!("digests/{second}.md"), "source_path": source},
            ]),
        );
        set_flags(&root, &[(source, named())]);

        apply_auto_names(&run.core, auto(&root)).unwrap();

        let label = format!("first: {first}");
        assert_eq!(flags(&root).get(source).is_none(), refused, "{label}");
        assert_eq!(run.log().contains("path check"), refused, "{label}");
        assert_eq!(asked(&run).len(), 1, "{label}");
    }
}

/// A lecture whose records name two sources has the last as its source, which is the one a rename
/// looks at to see whether the name its title makes would be refused.
#[test]
fn the_last_record_of_a_lecture_names_the_source_a_rename_looks_at() {
    for (first, last, keeps) in [
        ("Bio/gone.pdf", SOURCE, true),
        (SOURCE, "Bio/gone.pdf", false),
    ] {
        let run = start();
        let root = library(&run, None);
        manifest(
            &root,
            json!([
                {"digest_file": "digests/a.md", "source_path": first},
                {"digest_file": "digests/a.md", "source_path": last},
            ]),
        );

        rename_lecture(&run.core, rename(&root, "Intro... part 2")).unwrap();

        let calls = asked(&run);
        assert_eq!(keeps_the_source_name(&calls[0]), keeps, "{}", calls[0]);
        assert_eq!(run.log().contains("path check"), keeps, "last: {last}");
    }
}
