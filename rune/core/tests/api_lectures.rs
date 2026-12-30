//! Replace, New lecture and Keep progress through a started Core, with a stand-in for the worker:
//! what each asks the worker, what it refuses before asking, what it leaves when the library is
//! busy, held or locked, and that what waits behind a command starts when it ends however it ends.
//! `api_lectures_real.rs` runs the same functions against the real worker.
//!
//! Events are ordered with pipes the stand-in writes to and reads from, never with a sleep.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::api::courses::*;
use arbor_core::api::digests::{read_reading_state, write_reading_state};
use arbor_core::api::digests::{ReadReadingStateArgs, WriteReadingStateArgs};
use arbor_core::job_hub::ManualSync;
use arbor_core::job_scheduler::SyncOutcome;
use arbor_core::repo_locks::{hold_repo_lock_within, jobs_running_marker_path};
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::{pid_exists, pid_in, wait_until_dead, Fifo};
use core_support::{job_ended, make_repository, submit_update, Running, Setup, WAIT};
use serde_json::{json, Value};

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  update|generate)
    echo '{"type":"run_started"}'
    if [ -p "$here/job-enter" ]; then printf x > "$here/job-enter"; read x < "$here/job-gate"; fi
    echo '{"type":"run_done"}' ;;
  sync) echo '{"ok":true,"action":"pushed"}' ;;
  replace-lecture|split-source)
    if [ "$1" = replace-lecture ] && [ -e "$here/reading-file" ]; then
      if [ -e "$(cat "$here/reading-file")" ]; then cat "$(cat "$here/reading-file")" > "$here/reading-at-start"; else echo missing > "$here/reading-at-start"; fi
    fi
    if [ -p "$here/enter" ]; then printf x > "$here/enter"; read x < "$here/gate"; fi
    if [ -e "$here/stderr-$1" ]; then cat "$here/stderr-$1" >&2; fi
    if [ -e "$here/kill-$1" ]; then kill -9 $$; fi
    if [ -e "$here/holder-$1" ]; then
      /bin/sh -c 'read x < "$1"' sh "$here/hold" &
      echo $! > "$here/holder"
    fi
    if [ -e "$here/stdout-$1" ]; then cat "$here/stdout-$1"; fi
    if [ -e "$here/exit-$1" ]; then exit "$(cat "$here/exit-$1")"; fi
    if [ -e "$here/stdout-$1" ]; then exit 0; fi
    case "$1" in
      replace-lecture) echo '{"digest_file":"digests/a.md","removed":{"cards":2,"questions":1,"nodes":0,"progress":3}}' ;;
      split-source) echo '{"from":"Bio/a.pdf","to":"Bio/a-2.pdf"}' ;;
    esac ;;
esac
"#;

const DIGEST: &str = "Bio/digests/a.md";
const SOURCE: &str = "Bio/a.pdf";

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

/// A library with one class, one lecture and one source. `role` is the user's role in a shared
/// library (`"stranger"` for one who is not a member), or `None` for a library nobody shares.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join(DIGEST), "# Cells\n").unwrap();
    fs::write(root.join(SOURCE), "pdf").unwrap();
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

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

fn replace(root: &Path) -> ReplaceLectureArgs {
    ReplaceLectureArgs {
        root: text(root),
        course: "Bio".into(),
        digest: "digests/a.md".into(),
    }
}

fn split(root: &Path) -> SplitSourceArgs {
    SplitSourceArgs {
        root: text(root),
        course: "Bio".into(),
        path: SOURCE.into(),
    }
}

fn keep(root: &Path) -> KeepProgressArgs {
    KeepProgressArgs {
        root: text(root),
        course: "Bio".into(),
        path: SOURCE.into(),
    }
}

/// Every call to the lecture commands' worker, with its arguments.
fn asked(run: &Running) -> Vec<String> {
    run.calls()
        .into_iter()
        .filter(|call| call.starts_with("replace-lecture") || call.starts_with("split-source"))
        .collect()
}

fn read_digests(run: &Running, root: &Path) -> Vec<String> {
    read_reading_state(&run.core, ReadReadingStateArgs { root: text(root) })
        .unwrap()
        .into_keys()
        .collect()
}

fn mark_read(run: &Running, root: &Path) {
    write_reading_state(
        &run.core,
        WriteReadingStateArgs {
            root: text(root),
            digest: DIGEST.into(),
            fraction: 0.5,
        },
    )
    .unwrap();
}

/// The file the reading state is in.
const READING: &str = ".arbor/users/me@x.org/local/reading.json";

const FLAGS: &str = ".arbor/users/me@x.org/local/source-flags.json";

/// The flags file as the worker's `source_flags.py` writes it, with `entry` for the source.
fn seed_flags(root: &Path, entry: Value) {
    let file = root.join(FLAGS);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let text = serde_json::to_string_pretty(&json!({ SOURCE: entry })).unwrap() + "\n";
    fs::write(file, text).unwrap();
}

fn flags_json(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join(FLAGS)).unwrap()).unwrap()
}

/// The names in the folder of the flags file, which holds the file, its lock and nothing a write
/// leaves behind: no temporary file.
fn local_names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join(FLAGS).parent().unwrap())
        .map(|dir| {
            dir.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn assert_no_temporary_file(root: &Path) {
    let names = local_names(root);
    assert!(
        names.iter().all(|name| !name.ends_with(".tmp")),
        "a temporary file is left: {names:?}"
    );
}

fn pending() -> Value {
    json!({"auto_name": false, "rebuild": false, "replace_pending": true})
}

fn fail(run: &Running, command: &str, stderr: &str, code: i32) {
    fs::write(run.scratch.root.join(format!("stderr-{command}")), stderr).unwrap();
    fs::write(
        run.scratch.root.join(format!("exit-{command}")),
        code.to_string(),
    )
    .unwrap();
}

fn kind_and_text(error: &ApiError) -> (ErrorKind, &str) {
    (error.kind, error.message.as_str())
}

#[test]
fn replace_lecture_asks_the_worker_with_the_clock_and_gives_the_typed_result() {
    let run = start();
    let root = library(&run, None);
    mark_read(&run, &root);
    assert_eq!(read_digests(&run, &root), [DIGEST]);

    let done = replace_lecture(&run.core, replace(&root)).unwrap();

    assert_eq!(
        done,
        ReplaceLectureResult {
            digest_file: "digests/a.md".into(),
            removed: ReplaceRemoved {
                cards: 2,
                questions: 1,
                nodes: 0,
                progress: 3
            },
        }
    );
    let now = "2026-12-23T10:11:12Z";
    assert_eq!(
        asked(&run),
        [format!(
            "replace-lecture --root {} --course Bio --digest digests/a.md --now {now}",
            text(&root)
        )]
    );
    assert!(
        read_digests(&run, &root).is_empty(),
        "the lecture is unread"
    );
    // The class-relative form is the same lecture.
    let mut other = replace(&root);
    other.digest = DIGEST.into();
    replace_lecture(&run.core, other).unwrap();
    assert_eq!(asked(&run).len(), 2);
    assert_eq!(asked(&run)[0], asked(&run)[1]);
}

#[test]
fn split_source_asks_the_worker_and_gives_the_move() {
    let run = start();
    let root = library(&run, None);

    let moved = split_source(&run.core, split(&root)).unwrap();

    assert_eq!(
        moved,
        SourceMove {
            from: SOURCE.into(),
            to: "Bio/a-2.pdf".into()
        }
    );
    assert_eq!(
        asked(&run),
        [format!(
            "split-source --root {} --course Bio --path {SOURCE}",
            text(&root)
        )]
    );
}

#[test]
fn replace_and_split_open_the_watch_window_of_the_library_and_a_refused_one_does_not() {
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
    replace_lecture(&run.core, replace(&root)).unwrap();
    assert!(run.core.watch_window_open(&root), "after a Replace");
    let run = start();
    let root = library(&run, None);
    split_source(&run.core, split(&root)).unwrap();
    assert!(run.core.watch_window_open(&root), "after a split");
    // A call refused before it moves anything leaves the library's watch believed.
    let run = start();
    let root = library(&run, Some("viewer"));
    replace_lecture(&run.core, replace(&root)).unwrap_err();
    split_source(&run.core, split(&root)).unwrap_err();
    assert!(
        !run.core.watch_window_open(&root),
        "a refused call opened one"
    );
}

#[test]
fn keep_progress_swaps_replace_pending_for_rebuild_and_keeps_the_other_flags() {
    let run = start();
    let root = library(&run, None);
    seed_flags(
        &root,
        json!({"auto_name": true, "rebuild": false, "replace_pending": true}),
    );

    keep_progress(&run.core, keep(&root)).unwrap();

    assert_eq!(
        flags_json(&root),
        json!({SOURCE: {"auto_name": true, "rebuild": true, "replace_pending": false}})
    );
    assert_no_temporary_file(&root);
    assert!(asked(&run).is_empty(), "no worker is asked");
}

#[test]
fn keep_progress_leaves_a_source_that_is_not_replace_pending_as_it_is() {
    let run = start();
    let root = library(&run, None);
    seed_flags(
        &root,
        json!({"auto_name": true, "rebuild": false, "replace_pending": false}),
    );
    let before = fs::read(root.join(FLAGS)).unwrap();

    keep_progress(&run.core, keep(&root)).unwrap();
    let other = KeepProgressArgs {
        path: "Bio/never-heard-of.pdf".into(),
        ..keep(&root)
    };
    keep_progress(&run.core, other).unwrap();

    assert_no_temporary_file(&root);
    assert_eq!(fs::read(root.join(FLAGS)).unwrap(), before);
}

/// A library with no flags file keeps none: a call that has nothing to change makes no file, and
/// one that fails makes none either, and none leaves a temporary file.
#[test]
fn keep_progress_makes_no_flags_file_where_there_was_none_and_leaves_no_temporary_file() {
    let wait = Duration::from_millis(200);
    let run = Setup::new()
        .with_worker(WORKER)
        .with_timings(Timings {
            flags_lock: wait,
            ..Timings::fast()
        })
        .start();
    let root = library(&run, None);
    assert!(!root.join(FLAGS).exists());

    // Nothing is flagged for this source, so there is nothing to change.
    keep_progress(&run.core, keep(&root)).unwrap();
    assert!(!root.join(FLAGS).exists(), "a flags file was made");
    assert_no_temporary_file(&root);

    // The flags lock is held: the call fails, and makes no file.
    let lock =
        fs::File::create(root.join(".arbor/users/me@x.org/local/source-flags.lock")).unwrap();
    lock.lock().unwrap();
    keep_progress(&run.core, keep(&root)).unwrap_err();
    assert!(!root.join(FLAGS).exists(), "a flags file was made");
    assert_no_temporary_file(&root);
    drop(lock);

    // The repository lock is held: the call is busy, and makes no file.
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();
    keep_progress(&run.core, keep(&root)).unwrap_err();
    assert!(!root.join(FLAGS).exists(), "a flags file was made");
    assert_no_temporary_file(&root);
    drop(held);
}

#[test]
fn keep_progress_works_when_the_digest_is_gone_and_while_a_sync_conflict_holds_the_library() {
    let run = start();
    let root = library(&run, None);
    seed_flags(&root, pending());
    fs::remove_file(root.join(DIGEST)).unwrap();
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();

    keep_progress(&run.core, keep(&root)).unwrap();

    assert_eq!(flags_json(&root)[SOURCE]["rebuild"], json!(true));
    assert_no_temporary_file(&root);
}

#[test]
fn keep_progress_with_the_flags_lock_held_fails_and_changes_nothing() {
    // A wait long enough to measure against; the lower bound is all that is claimed of it.
    let wait = Duration::from_millis(200);
    let run = Setup::new()
        .with_worker(WORKER)
        .with_timings(Timings {
            flags_lock: wait,
            ..Timings::fast()
        })
        .start();
    let root = library(&run, None);
    seed_flags(&root, pending());
    let before = fs::read(root.join(FLAGS)).unwrap();
    let lock =
        fs::File::create(root.join(".arbor/users/me@x.org/local/source-flags.lock")).unwrap();
    lock.lock().unwrap();

    let started = Instant::now();
    let error = keep_progress(&run.core, keep(&root)).unwrap_err();
    let waited = started.elapsed();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Io,
            "Couldn't update the library's flags. Try again."
        )
    );
    assert!(waited >= wait, "gave up after {waited:?}, before the wait");
    assert_eq!(fs::read(root.join(FLAGS)).unwrap(), before);

    drop(lock);
    keep_progress(&run.core, keep(&root)).unwrap();
    assert_eq!(
        flags_json(&root)[SOURCE],
        json!({"auto_name": false, "rebuild": true, "replace_pending": false}),
        "once the lock is free the call goes through"
    );
    assert_no_temporary_file(&root);
}

#[test]
fn keep_progress_takes_the_repo_lock_first_and_gives_up_busy_when_it_stays_held() {
    let run = start();
    let root = library(&run, None);
    seed_flags(&root, pending());
    let before = fs::read(root.join(FLAGS)).unwrap();
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();

    let error = keep_progress(&run.core, keep(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Busy,
            "The library is busy. Try again in a moment."
        )
    );
    drop(held);
    assert_eq!(
        fs::read(root.join(FLAGS)).unwrap(),
        before,
        "nothing changed"
    );
    assert_no_temporary_file(&root);
}

#[test]
fn a_viewer_a_stranger_and_a_broken_member_list_are_refused_replace_and_split_before_anything() {
    for role in [Some("viewer"), Some("stranger"), Some("broken")] {
        let run = start();
        let root = library(&run, role.filter(|role| *role != "broken"));
        if role == Some("broken") {
            fs::create_dir_all(root.join(".arbor")).unwrap();
            fs::write(root.join(".arbor/library.json"), "[").unwrap();
        }
        mark_read(&run, &root);
        let before = common::tree_of(&root);

        let replaced = replace_lecture(&run.core, replace(&root)).unwrap_err();
        let moved = split_source(&run.core, split(&root)).unwrap_err();

        if role == Some("broken") {
            for error in [&replaced, &moved] {
                assert_eq!(
                    kind_and_text(error),
                    (ErrorKind::Io, "Invalid library.json"),
                    "{role:?}"
                );
            }
        } else {
            for error in [&replaced, &moved] {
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
        assert!(
            !run.core
                .runner()
                .hub()
                .read(|jobs| jobs.is_active_for(&text(&root), None)),
            "{role:?}: something is registered"
        );
    }
}

#[test]
fn a_viewer_keeps_progress_because_it_changes_only_this_machines_flags() {
    let run = start();
    let root = library(&run, Some("viewer"));
    seed_flags(&root, pending());

    keep_progress(&run.core, keep(&root)).unwrap();

    assert_eq!(flags_json(&root)[SOURCE]["rebuild"], json!(true));
}

#[test]
fn an_editor_an_owner_and_a_library_nobody_shares_may_replace_and_split() {
    for role in [Some("editor"), Some("owner"), None] {
        let run = start();
        let root = library(&run, role);
        replace_lecture(&run.core, replace(&root)).unwrap();
        split_source(&run.core, split(&root)).unwrap();
        assert_eq!(asked(&run).len(), 2, "{role:?}");
    }
}

/// One table of equivalent forms: each is refused as `Invalid` before any file work, the worker
/// is not asked and nothing in the library changes.
#[test]
fn awkward_class_digest_and_source_paths_are_refused_before_any_file_work() {
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join("Chem/digests")).unwrap();
    let before = common::tree_of(&root);
    let outside = text(&run.scratch.dir.path().join("elsewhere"));

    let classes = common::awkward::LECTURE_CLASSES;
    let digests = common::awkward::lecture_digests(&outside);
    let sources = common::awkward::lecture_sources(&outside);
    for course in classes {
        let replaced = replace_lecture(
            &run.core,
            ReplaceLectureArgs {
                course: course.into(),
                ..replace(&root)
            },
        );
        let moved = split_source(
            &run.core,
            SplitSourceArgs {
                course: course.into(),
                ..split(&root)
            },
        );
        let kept = keep_progress(
            &run.core,
            KeepProgressArgs {
                course: course.into(),
                ..keep(&root)
            },
        );
        for (name, error) in [
            ("replace", replaced.err()),
            ("split", moved.err()),
            ("keep", kept.err()),
        ] {
            let error = error.unwrap_or_else(|| panic!("{name}: class {course:?} was taken"));
            assert_eq!(error.kind, ErrorKind::Invalid, "{name}: class {course:?}");
        }
    }
    for digest in &digests {
        let error = replace_lecture(
            &run.core,
            ReplaceLectureArgs {
                digest: digest.clone(),
                ..replace(&root)
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "digest {digest:?}");
    }
    for path in &sources {
        let moved = split_source(
            &run.core,
            SplitSourceArgs {
                path: path.clone(),
                ..split(&root)
            },
        );
        let kept = keep_progress(
            &run.core,
            KeepProgressArgs {
                path: path.clone(),
                ..keep(&root)
            },
        );
        for (name, error) in [("split", moved.err()), ("keep", kept.err())] {
            let error = error.unwrap_or_else(|| panic!("{name}: path {path:?} was taken"));
            assert_eq!(error.kind, ErrorKind::Invalid, "{name}: path {path:?}");
            assert_eq!(error.message, "Invalid path", "{name}: path {path:?}");
        }
    }
    assert!(asked(&run).is_empty());
    assert_eq!(common::tree_of(&root), before);
}

#[test]
fn replace_and_split_refuse_a_library_that_is_not_absolute_or_not_there_as_the_other_functions_do()
{
    let run = start();
    let root = library(&run, None);
    let mut args = replace(&root);
    args.root = "relative/lib".into();
    assert_eq!(
        replace_lecture(&run.core, args).unwrap_err().kind,
        ErrorKind::Invalid
    );
    let gone = run.scratch.dir.path().join("no-such-library");
    assert_eq!(
        split_source(&run.core, split(&gone)).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        keep_progress(&run.core, keep(&gone)).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn replace_and_split_are_refused_with_their_own_words_while_a_job_runs_and_change_nothing() {
    let run = start();
    let root = library(&run, None);
    mark_read(&run, &root);
    seed_flags(&root, pending());
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);
    let flags = fs::read(root.join(FLAGS)).unwrap();

    let replaced = replace_lecture(&run.core, replace(&root)).unwrap_err();
    let moved = split_source(&run.core, split(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&replaced),
        (
            ErrorKind::Busy,
            "A job is running in this library. Replace the lecture when it finishes."
        )
    );
    assert_eq!(
        kind_and_text(&moved),
        (
            ErrorKind::Busy,
            "A job is running in this library. Try again when it finishes."
        )
    );
    assert!(asked(&run).is_empty());
    assert_eq!(fs::read(root.join(FLAGS)).unwrap(), flags);
    assert_eq!(read_digests(&run, &root), [DIGEST]);
    // Keep progress edits this machine's flags only: a job in the library does not stop it.
    keep_progress(&run.core, keep(&root)).unwrap();
    assert_eq!(flags_json(&root)[SOURCE]["rebuild"], json!(true));
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

#[test]
fn a_command_refused_for_a_hold_leaves_the_lecture_read_and_asks_no_worker() {
    let run = start();
    let root = library(&run, None);
    mark_read(&run, &root);
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
    let before = common::tree_of(&root);

    let replaced = replace_lecture(&run.core, replace(&root)).unwrap_err();
    let moved = split_source(&run.core, split(&root)).unwrap_err();

    assert_eq!(
        kind_and_text(&replaced),
        (
            ErrorKind::Busy,
            "A job is running in this library. Replace the lecture when it finishes."
        )
    );
    assert_eq!(
        kind_and_text(&moved),
        (
            ErrorKind::Busy,
            "A job is running in this library. Try again when it finishes."
        )
    );
    assert!(asked(&run).is_empty());
    assert_eq!(common::tree_of(&root), before);
    assert_eq!(read_digests(&run, &root), [DIGEST]);
}

#[test]
fn a_replace_whose_repo_lock_stays_held_is_busy_and_leaves_the_lecture_read() {
    let run = start();
    let root = library(&run, None);
    mark_read(&run, &root);
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();

    let replaced = replace_lecture(&run.core, replace(&root)).unwrap_err();
    let moved = split_source(&run.core, split(&root)).unwrap_err();

    for error in [&replaced, &moved] {
        assert_eq!(
            kind_and_text(error),
            (
                ErrorKind::Busy,
                "The library is busy. Try again in a moment."
            )
        );
    }
    assert!(asked(&run).is_empty());
    assert_eq!(
        read_digests(&run, &root),
        [DIGEST],
        "the lecture is still read"
    );
    drop(held);
    // With the lock free it goes through, and the lecture is unread only now.
    replace_lecture(&run.core, replace(&root)).unwrap();
    assert!(read_digests(&run, &root).is_empty());
}

/// Once the repository lock is won, the lecture is unread before the worker is asked, so what the
/// worker finds is a lecture nobody has read. (While the lock is not won it is still read: see the
/// test above.)
#[test]
fn a_replace_clears_the_reading_state_once_the_lock_is_won_and_before_the_worker_runs() {
    let run = start();
    let root = library(&run, None);
    mark_read(&run, &root);
    let file = root.join(READING);
    assert!(fs::read_to_string(&file).unwrap().contains(DIGEST));
    // The worker notes what the file holds the moment it starts.
    fs::write(run.scratch.root.join("reading-file"), text(&file)).unwrap();

    replace_lecture(&run.core, replace(&root)).unwrap();

    let noted = run.scratch.root.join("reading-at-start");
    let at_start = fs::read_to_string(&noted).expect("the worker did not note the file");
    assert!(!at_start.contains(DIGEST), "{at_start}");
    assert_eq!(asked(&run).len(), 1);
    assert!(read_digests(&run, &root).is_empty());
}

#[test]
fn what_the_worker_says_is_read_as_v063_read_it() {
    let run = start();
    let root = library(&run, None);
    let key = "replace-lecture";
    // A refusal: exit 1, its one line last on standard error, after the lines `uv` prints.
    fail(
        &run,
        key,
        "Installed 3 packages\n\nLecture not found: Bio/digests/a.md\n",
        1,
    );
    let error = replace_lecture(&run.core, replace(&root)).unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (ErrorKind::Io, "Lecture not found: Bio/digests/a.md")
    );
    // Any other exit names the code.
    fail(&run, key, "boom\n", 3);
    assert_eq!(
        kind_and_text(&replace_lecture(&run.core, replace(&root)).unwrap_err()),
        (ErrorKind::Io, "worker failed (exit 3): boom")
    );
    fail(&run, key, "", 1);
    assert_eq!(
        kind_and_text(&replace_lecture(&run.core, replace(&root)).unwrap_err()),
        (ErrorKind::Io, "worker failed (exit 1)")
    );
    // A signal ends it.
    fs::write(run.scratch.root.join("kill-replace-lecture"), "").unwrap();
    fs::write(
        run.scratch.root.join("stderr-replace-lecture"),
        "last words\n",
    )
    .unwrap();
    assert_eq!(
        kind_and_text(&replace_lecture(&run.core, replace(&root)).unwrap_err()),
        (ErrorKind::Io, "worker was stopped: last words")
    );
    fs::write(run.scratch.root.join("stderr-replace-lecture"), "").unwrap();
    assert_eq!(
        kind_and_text(&replace_lecture(&run.core, replace(&root)).unwrap_err()),
        (ErrorKind::Io, "worker was stopped")
    );
    fs::remove_file(run.scratch.root.join("kill-replace-lecture")).unwrap();
    // The viewer's refusal, and "busy", keep the kinds the text of a worker's error gives them.
    fail(&run, key, &format!("{VIEWER_WRITE_DENIED}\n"), 1);
    assert_eq!(
        kind_and_text(&replace_lecture(&run.core, replace(&root)).unwrap_err()),
        (ErrorKind::Invalid, VIEWER_WRITE_DENIED)
    );
    fail(
        &run,
        key,
        "The library is busy. Try again in a moment.\n",
        1,
    );
    assert_eq!(
        replace_lecture(&run.core, replace(&root)).unwrap_err().kind,
        ErrorKind::Busy
    );
}

#[test]
fn an_answer_that_is_not_json_or_lacks_a_field_is_invalid_worker_json() {
    let run = start();
    let root = library(&run, None);
    let answer =
        |text: &str| fs::write(run.scratch.root.join("stdout-replace-lecture"), text).unwrap();
    answer("not json\n");
    let error = replace_lecture(&run.core, replace(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
    answer("{\"digest_file\":\"digests/a.md\"}\n");
    let error = replace_lecture(&run.core, replace(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
    // A field the type does not have is ignored.
    answer("{\"digest_file\":\"digests/a.md\",\"removed\":{\"cards\":0,\"questions\":0,\"nodes\":0,\"progress\":0,\"later\":1},\"x\":1}\n");
    assert_eq!(
        replace_lecture(&run.core, replace(&root))
            .unwrap()
            .digest_file,
        "digests/a.md"
    );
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
fn a_job_submitted_while_a_command_runs_waits_and_starts_when_the_command_ends_however_it_ends() {
    for (label, ends_well) in [("the worker succeeds", true), ("the worker fails", false)] {
        let run = start();
        let root = library(&run, None);
        if !ends_well {
            fail(&run, "replace-lecture", "Lecture not found\n", 1);
        }
        let args = replace(&root);
        let job = std::cell::RefCell::new(String::new());
        let answer = while_the_command_runs(
            &run,
            move |core| replace_lecture(&core, args),
            |run| {
                *job.borrow_mut() = submit_update(&run.core, &root, "Bio", 1);
                assert!(
                    run.calls_to("update").is_empty(),
                    "{label}: a job started beside the command"
                );
            },
        );
        assert_eq!(answer.is_ok(), ends_well, "{label}");
        let id = job.borrow().clone();
        run.events
            .wait_until("the queued job to end", |events| job_ended(events, &id));
        assert_eq!(run.calls_to("update").len(), 1, "{label}");
    }
}

#[test]
fn a_split_frees_the_library_for_what_waits_even_when_its_worker_fails() {
    let run = start();
    let root = library(&run, None);
    fail(&run, "split-source", "Invalid path\n", 1);
    let args = split(&root);
    let job = std::cell::RefCell::new(String::new());
    let answer = while_the_command_runs(
        &run,
        move |core| split_source(&core, args),
        |run| *job.borrow_mut() = submit_update(&run.core, &root, "Bio", 1),
    );
    assert_eq!(
        kind_and_text(&answer.unwrap_err()),
        (ErrorKind::Io, "Invalid path")
    );
    let id = job.borrow().clone();
    run.events
        .wait_until("the queued job to end", |events| job_ended(events, &id));
}

#[test]
fn a_second_command_is_refused_while_one_runs() {
    let run = start();
    let root = library(&run, None);
    let args = replace(&root);
    let second = std::cell::RefCell::new(None);
    let first = while_the_command_runs(
        &run,
        move |core| replace_lecture(&core, args),
        |run| *second.borrow_mut() = Some(split_source(&run.core, split(&root))),
    );
    assert!(first.is_ok());
    let refused = second.borrow_mut().take().unwrap().unwrap_err();
    assert_eq!(
        kind_and_text(&refused),
        (
            ErrorKind::Busy,
            "A job is running in this library. Try again when it finishes."
        )
    );
}

#[test]
fn nothing_is_logged_of_what_a_lecture_or_the_worker_said() {
    let run = start();
    let root = library(&run, None);
    fail(&run, "replace-lecture", "Title: Secret Lecture Name\n", 1);
    let _ = replace_lecture(&run.core, replace(&root));
    assert!(!run.log().contains("Secret Lecture Name"), "{}", run.log());
}

#[test]
fn split_source_frees_the_library_soon_after_a_worker_that_left_a_pipe_holder() {
    let run = start();
    let root = library(&run, None);
    // The worker leaves a child that keeps its pipes open until the test lets it go.
    let hold = Fifo::new(&run.scratch.root, "hold");
    fs::write(run.scratch.root.join("holder-split-source"), "").unwrap();
    let started = Instant::now();

    let moved = split_source(&run.core, split(&root)).unwrap();

    // The holder waits for a byte only this test writes: a call that waited for the end of the
    // pipes would stay until the command's own deadline (120 s) and then fail. The bound is a
    // limit on that hang, set well under the deadline and well over what a slow machine takes for
    // a call; it says nothing of how soon the call returns after the worker's end.
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        moved,
        SourceMove {
            from: SOURCE.into(),
            to: "Bio/a-2.pdf".into()
        }
    );
    let holder = pid_in(&run.scratch.root.join("holder")).expect("the holder's process id");
    assert!(pid_exists(holder), "the holder has to still hold the pipes");
    // The command is over: nothing is registered and a job submitted now starts and ends.
    assert_eq!(
        run.core.runner().hub().read(|hub| hub.commands_running()),
        0
    );
    let id = submit_update(&run.core, &root, "Bio", 1);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &id));
    assert_eq!(run.calls_to("update").len(), 1);
    hold.signal(WAIT);
    assert!(
        wait_until_dead(holder, Duration::from_secs(10)),
        "the holder is still running"
    );
}

#[test]
fn a_replace_under_way_when_arbor_quits_is_ended_at_the_grace_gives_busy_and_frees_the_library() {
    let mut setup = Setup::new().with_worker(WORKER);
    setup.quit_grace = Some(Duration::from_millis(150));
    let run = setup.start();
    let root = library(&run, None);
    mark_read(&run, &root);
    let enter = Fifo::new(&run.scratch.root, "enter");
    // The stand-in reads this pipe and nobody writes to it: only the quit ends it.
    let _gate = Fifo::new(&run.scratch.root, "gate");
    let args = replace(&root);
    let core = run.core.clone();
    let call = std::thread::spawn(move || replace_lecture(&core, args));
    enter.wait(WAIT);

    run.core.shutdown();

    let error = call.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy, "{error:?}");
    assert_eq!(error.message, "worker pool shut down");
    assert_eq!(
        run.core.runner().hub().read(|hub| hub.commands_running()),
        0
    );
    assert_eq!(run.core.fleet().counts(), (0, 0));
    // New calls are refused as the quit refuses all work.
    for error in [
        replace_lecture(&run.core, replace(&root)).unwrap_err(),
        split_source(&run.core, split(&root)).unwrap_err(),
        keep_progress(&run.core, keep(&root)).unwrap_err(),
    ] {
        assert_eq!(
            kind_and_text(&error),
            (ErrorKind::Busy, "Arbor is quitting.")
        );
    }
    assert_eq!(asked(&run).len(), 1, "no worker was asked after the quit");
}

const REPLACE_BUSY: &str =
    "A job is running in this library. Replace the lecture when it finishes.";
const SPLIT_BUSY: &str = "A job is running in this library. Try again when it finishes.";

#[test]
fn a_command_holds_the_whole_library_while_the_worker_runs_and_writes_no_jobs_running_marker() {
    let run = start();
    let root = library(&run, None);
    let key = text(&root);
    let args = replace(&root);
    let seen = std::cell::RefCell::new(None);

    let answer = while_the_command_runs(
        &run,
        move |core| replace_lecture(&core, args),
        |run| {
            let hub = run.core.runner().hub();
            *seen.borrow_mut() = Some((
                hub.read(|sched| sched.is_active_for(&key, None)),
                hub.read(|sched| sched.is_active_for(&key, Some("Chemistry"))),
                jobs_running_marker_path(&root).unwrap().is_file(),
            ));
        },
    );

    assert!(answer.is_ok());
    // The library is held for every class. The jobs-running marker is not written: the worker's own
    // commands read it as "a job runs" and would do nothing, and a sync is kept out by the repo lock.
    assert_eq!(*seen.borrow(), Some((true, true, false)));
    let hub = run.core.runner().hub();
    assert!(!hub.read(|sched| sched.is_active_for(&text(&root), None)));
    assert!(!jobs_running_marker_path(&root).unwrap().exists());
}

#[test]
fn replace_and_split_are_refused_while_a_sync_runs_or_a_conflict_holds_and_go_through_once_it_ended(
) {
    let run = start();
    let root = library(&run, None);
    let key = text(&root);
    let hub = run.core.runner().hub().clone();
    mark_read(&run, &root);
    seed_flags(&root, pending());
    let refused = |label: &str| {
        let replaced = replace_lecture(&run.core, replace(&root)).unwrap_err();
        let moved = split_source(&run.core, split(&root)).unwrap_err();
        assert_eq!(
            kind_and_text(&replaced),
            (ErrorKind::Busy, REPLACE_BUSY),
            "{label}"
        );
        assert_eq!(
            kind_and_text(&moved),
            (ErrorKind::Busy, SPLIT_BUSY),
            "{label}"
        );
        assert!(asked(&run).is_empty(), "{label}: a worker was asked");
        assert_eq!(read_digests(&run, &root), [DIGEST], "{label}");
    };

    // A sync that runs.
    assert_eq!(hub.begin_manual_sync(&key), ManualSync::Begun);
    refused("a sync runs");
    // The sync ends in a conflict: the library stays held, and Keep progress is not stopped by it.
    hub.sync_done(&key, SyncOutcome::Conflict);
    refused("a conflict is open");
    keep_progress(&run.core, keep(&root)).unwrap();
    assert_eq!(flags_json(&root)[SOURCE]["rebuild"], json!(true));
    // The conflict is resolved: both go through.
    hub.conflict_resolved(&key);
    replace_lecture(&run.core, replace(&root)).unwrap();
    split_source(&run.core, split(&root)).unwrap();
    assert_eq!(asked(&run).len(), 2);
    assert!(read_digests(&run, &root).is_empty());
    // A sync that runs and ends clean frees the library again.
    assert_eq!(hub.begin_manual_sync(&key), ManualSync::Begun);
    assert_eq!(
        kind_and_text(&split_source(&run.core, split(&root)).unwrap_err()),
        (ErrorKind::Busy, SPLIT_BUSY)
    );
    hub.sync_done(&key, SyncOutcome::Ok);
    split_source(&run.core, split(&root)).unwrap();
    assert_eq!(asked(&run).len(), 3);
}

#[test]
fn a_command_that_waited_for_the_repo_lock_runs_when_the_sync_that_held_it_ended_clean_and_stops_when_it_ended_in_a_conflict(
) {
    for (conflict, replaces) in [(false, true), (true, true), (false, false), (true, false)] {
        let label = format!("conflict: {conflict}, replace: {replaces}");
        let setup = Setup::new().with_worker(WORKER).with_timings(Timings {
            import_repo_lock: Duration::from_secs(300),
            ..Timings::fast()
        });
        let run = setup.start();
        let root = library(&run, None);
        mark_read(&run, &root);
        let held = hold_repo_lock_within(&root, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let core = run.core.clone();
        let (replace_args, split_args) = (replace(&root), split(&root));
        let call = std::thread::spawn(move || {
            if replaces {
                replace_lecture(&core, replace_args).map(|_| ())
            } else {
                split_source(&core, split_args).map(|_| ())
            }
        });
        // The command is registered, so its next step is the lock, which is held.
        assert!(
            core_support::until(WAIT, || {
                run.core
                    .runner()
                    .hub()
                    .read(|sched| sched.commands_running())
                    == 1
            }),
            "{label}: the command never began"
        );
        assert!(asked(&run).is_empty(), "{label}");
        assert_eq!(read_digests(&run, &root), [DIGEST], "{label}");
        if conflict {
            // A sync Core did not start ended in a conflict: its session file is there before it
            // lets go of the lock.
            fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
        }
        drop(held);

        let answer = call.join().unwrap();

        if conflict {
            let error = answer.unwrap_err();
            let busy = if replaces { REPLACE_BUSY } else { SPLIT_BUSY };
            assert_eq!(kind_and_text(&error), (ErrorKind::Busy, busy), "{label}");
            assert!(asked(&run).is_empty(), "{label}");
            assert_eq!(read_digests(&run, &root), [DIGEST], "{label}");
        } else {
            answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(asked(&run).len(), 1, "{label}");
            assert_eq!(read_digests(&run, &root).is_empty(), replaces, "{label}");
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

/// The commit a replace or a split makes may sync, and a sync that stops on a conflict says so in
/// the worker's answer: Core holds the library then, so nothing else starts in it until the
/// conflict is resolved. A clean answer holds nothing.
#[test]
fn an_answer_that_reports_a_sync_conflict_holds_the_library_and_a_clean_one_does_not() {
    let conflict = r#","ok":false,"action":"conflict","files":["Bio/digests/a.md"]"#;
    for (command, clean, replaces) in [
        (
            "replace-lecture",
            r#"{"digest_file":"digests/a.md","removed":{"cards":0,"questions":0,"nodes":0,"progress":0}"#,
            true,
        ),
        (
            "split-source",
            r#"{"from":"Bio/a.pdf","to":"Bio/a-2.pdf""#,
            false,
        ),
    ] {
        let run = start();
        let root = library(&run, None);
        let key = text(&root);
        let held = || {
            run.core
                .runner()
                .hub()
                .read(|sched| sched.is_conflicted(&key))
        };
        let stdout = run.scratch.root.join(format!("stdout-{command}"));

        fs::write(&stdout, format!("{clean}}}\n")).unwrap();
        run_it(&run, &root, replaces).unwrap();
        assert!(!held(), "{command}: a clean answer held the library");

        fs::write(&stdout, format!("{clean}{conflict}}}\n")).unwrap();
        run_it(&run, &root, replaces).unwrap();
        assert!(held(), "{command}: a conflict was not noted");
        let busy = if replaces { REPLACE_BUSY } else { SPLIT_BUSY };
        let error = run_it(&run, &root, replaces).unwrap_err();
        assert_eq!(kind_and_text(&error), (ErrorKind::Busy, busy), "{command}");
        assert_eq!(asked(&run).len(), 2, "{command}");
    }
}

/// Replace or split on `root`, whichever `replaces` says, and nothing of the answer.
fn run_it(run: &Running, root: &Path, replaces: bool) -> Result<(), ApiError> {
    if replaces {
        replace_lecture(&run.core, replace(root)).map(drop)
    } else {
        split_source(&run.core, split(root)).map(drop)
    }
}
