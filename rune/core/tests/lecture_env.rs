//! The library-wide command registration: refused while a job runs, waits or syncs, the wait for
//! `git.lock`, a hold that appears during it, and the end on drop (an early return and a panic
//! included). Every library is made with `library_in`.

mod common;

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::job_hub::{JobHub, ManualSync, Next};
use arbor_core::job_scheduler::{Admit, JobKind, JobScope, JobTicket, LaunchSpec};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::lecture_env::{withdraw_queued_command, LectureEnv, LibraryCommand, LIBRARY_BUSY};
use arbor_core::repo_locks::{acquire_repo_lock, RepoLockWait};
use arbor_core::{ApiError, ErrorKind, LogWriter};
use common::files;
use common::{capture_log, fixed_clock, library_in, CollectSink, LogLines, Scratch};
use serde_json::json;

struct Harness {
    scratch: Scratch,
    hub: JobHub,
    log: Arc<LogWriter>,
    lines: LogLines,
    clock: Arc<arbor_core::FixedClock>,
    advanced: Mutex<Vec<Next>>,
}

impl Harness {
    fn new(cap: usize) -> Harness {
        let scratch = Scratch::new();
        let (log, lines) = capture_log();
        let clock = fixed_clock();
        let hub = JobHub::new(
            cap,
            Arc::new(CollectSink::default()),
            log.clone(),
            clock.clone(),
        );
        Harness {
            scratch,
            hub,
            log,
            lines,
            clock,
            advanced: Mutex::new(Vec::new()),
        }
    }

    /// A library that looks like a git repository: the lock files live under `.git`.
    fn library(&self, name: &str) -> String {
        let root = library_in(&self.scratch, name);
        fs::create_dir_all(root.join(".git")).unwrap();
        root.to_string_lossy().into_owned()
    }

    fn submit_job(&self, id: &str, root: &str, course: &str) -> Admit {
        let ticket = JobTicket {
            id: id.to_string(),
            scope: JobScope::Class {
                root: root.to_string(),
                course: course.to_string(),
            },
            selected_at: 1,
            kind: JobKind::Update,
            trigger: JobTrigger::Manual,
        };
        let spec = LaunchSpec::Update {
            root: root.to_string(),
            model: "m".to_string(),
            provider: "claude".to_string(),
            selections: Vec::new(),
            courses: vec![course.to_string()],
            trigger: JobTrigger::Manual,
        };
        self.hub.submit(ticket, spec)
    }

    fn with_timeout<T>(&self, timeout: Duration, f: impl FnOnce(&LectureEnv) -> T) -> T {
        let advance = |next: Next| self.advanced.lock().unwrap().push(next);
        let lecture = LectureEnv {
            hub: &self.hub,
            log: &self.log,
            clock: self.clock.as_ref(),
            advance: &advance,
            repo_lock_timeout: timeout,
        };
        f(&lecture)
    }

    fn run<T>(&self, f: impl FnOnce(&LectureEnv) -> T) -> T {
        self.with_timeout(Duration::from_secs(5), f)
    }

    fn busy(&self, root: &str) -> bool {
        self.hub.read(|s| s.is_active_for(root, None))
    }

    fn advanced_ids(&self) -> Vec<String> {
        self.advanced
            .lock()
            .unwrap()
            .iter()
            .flat_map(|next| next.launch.iter().map(|t| t.id.clone()))
            .collect()
    }
}

#[test]
fn a_command_ticket_that_somehow_queued_is_taken_out_again() {
    // `JobScheduler::submit` never queues a command, so `LibraryCommand::begin` can't see
    // `Admit::Queued`. Were it ever to, the ticket must leave the queue: the caller has no
    // registration to end it with.
    let h = Harness::new(1);
    let root = h.library("command-queued");
    let other = h.library("command-queued-other");
    assert_eq!(h.submit_job("elsewhere", &other, "Bio"), Admit::Started);
    assert!(matches!(
        h.submit_job("orphan", &root, "Chemistry"),
        Admit::Queued { .. }
    ));

    h.run(|lecture| withdraw_queued_command(lecture, "orphan"));

    assert_eq!(h.hub.queued_tickets().len(), 0, "the hub holds no orphan");
    assert!(
        h.hub.read(|s| s.running_ticket("elsewhere").is_some()),
        "other jobs are left alone"
    );
}

#[test]
fn a_command_is_refused_while_a_job_runs_or_waits_or_another_command_runs() {
    let h = Harness::new(3);
    let root = h.library("refused");
    h.run(|lecture| {
        let first = LibraryCommand::begin(lecture, &root).expect("an idle library admits it");
        assert!(
            LibraryCommand::begin(lecture, &root).is_none(),
            "one command at a time"
        );
        drop(first);
        assert!(
            LibraryCommand::begin(lecture, &root).is_some(),
            "and the next, once it ended"
        );
    });
    assert_eq!(h.submit_job("job", &root, "Bio"), Admit::Started);
    h.run(|lecture| {
        assert!(
            LibraryCommand::begin(lecture, &root).is_none(),
            "a running job"
        )
    });
    h.hub.finish("job");
    // A waiting job refuses it too: cap 1 with a job in another library.
    let h = Harness::new(1);
    let (root, other) = (h.library("waits"), h.library("waits-other"));
    assert_eq!(h.submit_job("elsewhere", &other, "Bio"), Admit::Started);
    assert!(matches!(
        h.submit_job("waiting", &root, "Bio"),
        Admit::Queued { .. }
    ));
    h.run(|lecture| {
        assert!(
            LibraryCommand::begin(lecture, &root).is_none(),
            "a waiting job"
        )
    });
    assert!(!h.busy("not-a-library"));
}

#[test]
fn a_command_is_refused_while_a_sync_runs_or_a_conflict_holds_the_library() {
    let h = Harness::new(3);
    let root = h.library("held");
    assert_eq!(h.hub.begin_manual_sync(&root), ManualSync::Begun);
    h.run(|lecture| {
        assert!(
            LibraryCommand::begin(lecture, &root).is_none(),
            "a sync that runs"
        )
    });
    h.hub
        .sync_done(&root, arbor_core::job_scheduler::SyncOutcome::Conflict);
    h.run(|lecture| {
        assert!(
            LibraryCommand::begin(lecture, &root).is_none(),
            "a conflict that is open"
        )
    });
    h.hub.conflict_resolved(&root);
    h.run(|lecture| {
        assert!(
            LibraryCommand::begin(lecture, &root).is_some(),
            "once it is resolved"
        )
    });
}

#[test]
fn the_lock_wait_times_out_with_nothing_run_and_nothing_changed() {
    let h = Harness::new(3);
    let root = h.library("lock-timeout");
    let held = match acquire_repo_lock(files::as_path(&root), &h.log, || true) {
        RepoLockWait::Held(lock) => lock,
        other => panic!("{other:?}"),
    };
    let changed = std::sync::atomic::AtomicBool::new(false);
    let ran = std::sync::atomic::AtomicBool::new(false);
    let started = Instant::now();
    let error = h.with_timeout(Duration::from_millis(150), |lecture| {
        let command = LibraryCommand::begin(lecture, &root).unwrap();
        command
            .run_after(
                || {
                    changed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                || {
                    ran.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap_err()
    });
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Busy, LIBRARY_BUSY)
    );
    assert!(
        !changed.load(std::sync::atomic::Ordering::SeqCst),
        "the change waits for the lock"
    );
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!h.busy(&root), "the command ended with the error");
    drop(held);
}

#[test]
fn a_hold_that_appears_during_the_wait_stops_the_command_before_it_changes_anything() {
    let h = Harness::new(3);
    let root = h.library("hold-appears");
    let held = match acquire_repo_lock(files::as_path(&root), &h.log, || true) {
        RepoLockWait::Held(lock) => lock,
        other => panic!("{other:?}"),
    };
    let changed = std::sync::atomic::AtomicBool::new(false);
    let ran = std::sync::atomic::AtomicBool::new(false);
    let result = h.run(|lecture| {
        let command = LibraryCommand::begin(lecture, &root).expect("nothing holds it yet");
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                command.run_after(
                    || {
                        changed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    },
                    || {
                        ran.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    },
                )
            });
            // A sync that Core did not start ended in a conflict: its session file is there
            // before it lets go of the lock.
            fs::create_dir_all(files::as_path(&root).join(".arbor")).unwrap();
            fs::write(
                files::as_path(&root).join(".arbor/sync-conflict.json"),
                "{\"files\":[\"A/course.md\"]}",
            )
            .unwrap();
            drop(held);
            waiting.join().unwrap()
        })
    });
    assert_eq!(result.unwrap(), None, "nothing ran");
    assert!(
        !changed.load(std::sync::atomic::Ordering::SeqCst),
        "and nothing changed"
    );
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_hold_only_the_hub_knows_of_stops_the_command_that_waits_for_the_lock() {
    let h = Harness::new(3);
    let root = h.library("hub-hold");
    let held = match acquire_repo_lock(files::as_path(&root), &h.log, || true) {
        RepoLockWait::Held(lock) => lock,
        other => panic!("{other:?}"),
    };
    let changed = std::sync::atomic::AtomicBool::new(false);
    let ran = std::sync::atomic::AtomicBool::new(false);
    let (began, has_begun) = std::sync::mpsc::channel();
    let result = h.run(|lecture| {
        let command = LibraryCommand::begin(lecture, &root).expect("nothing holds it yet");
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                began.send(()).unwrap();
                command.run_after(
                    || {
                        changed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    },
                    || {
                        ran.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    },
                )
            });
            // What this shows and what it doesn't: the hold comes after the command is made and
            // before the lock is let go of, so the check the command makes once it has the lock
            // must see it. It does not show that the command was waiting by then: the thread has
            // only started when this returns, and the wait for the lock shows nothing a test can
            // look at (no log line, no hook), so the hold may come before it begins to wait. A
            // check made only before the wait is therefore not what this test would catch.
            has_begun.recv().unwrap();
            // The hub hears of a conflict while the command waits, and no session file is
            // there: the lock is still held, so nothing it holds can be let go of first.
            h.hub.hold_for_conflict(&root);
            assert!(
                !files::as_path(&root)
                    .join(".arbor/sync-conflict.json")
                    .exists(),
                "the hub is the only one that knows"
            );
            drop(held);
            waiting.join().unwrap()
        })
    });
    assert_eq!(result.unwrap(), None, "nothing ran");
    assert!(
        !changed.load(std::sync::atomic::Ordering::SeqCst),
        "and nothing changed"
    );
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_command_runs_what_it_is_given_in_order_and_notes_a_conflict_it_caused() {
    let h = Harness::new(3);
    let root = h.library("runs");
    let order = Mutex::new(Vec::new());
    let value = h.run(|lecture| {
        let command = LibraryCommand::begin(lecture, &root).unwrap();
        let out = command
            .run_after(
                || {
                    order.lock().unwrap().push("before");
                    Ok(())
                },
                || {
                    order.lock().unwrap().push("run");
                    Ok(json!({"ok": false, "action": "conflict", "files": ["A/course.md"]}))
                },
            )
            .unwrap()
            .unwrap();
        assert!(!command.library_is_held());
        command.note_result(&Ok(out.clone()));
        assert!(
            command.library_is_held(),
            "a conflict the command caused holds the library"
        );
        out
    });
    assert_eq!(*order.lock().unwrap(), ["before", "run"]);
    assert_eq!(value["action"], "conflict");
    // A result that isn't a conflict holds nothing.
    let other = h.library("runs-clean");
    h.run(|lecture| {
        let command = LibraryCommand::begin(lecture, &other).unwrap();
        command.note_result(&Ok(json!({"ok": true})));
        command.note_result(&Err(ApiError::io("boom")));
        assert!(!command.library_is_held());
    });
}

#[test]
fn the_command_ends_on_a_normal_finish_an_early_return_and_a_panic_and_hands_on_what_waited() {
    for how in ["finish", "early return", "panic"] {
        let h = Harness::new(3);
        let root = h.library("ends");
        let waiting = AssertUnwindSafe(|| {
            h.run(|lecture| -> Result<(), ApiError> {
                let command = LibraryCommand::begin(lecture, &root).unwrap();
                // A job asked for the library meanwhile and waits behind the command.
                assert!(matches!(
                    h.submit_job("waiting", &root, "Bio"),
                    Admit::Queued { .. }
                ));
                match how {
                    "early return" => {
                        command.run(|| Err::<(), _>(ApiError::io("the change failed")))?;
                    }
                    "panic" => {
                        let _ = &command;
                        panic!("a command that panics");
                    }
                    _ => {}
                }
                Ok(())
            })
        });
        let outcome = catch_unwind(waiting);
        match how {
            "panic" => assert!(outcome.is_err()),
            "early return" => {
                assert_eq!(outcome.unwrap().unwrap_err().message, "the change failed")
            }
            _ => outcome.unwrap().unwrap(),
        }
        assert_eq!(
            h.advanced_ids(),
            ["waiting"],
            "{how}: what waited is handed on"
        );
        assert!(
            !admits_a_command(&h, &root),
            "{how}: the job that waited now runs"
        );
        h.hub.finish("waiting");
        assert!(
            admits_a_command(&h, &root),
            "{how}: the library is free for the next command"
        );
    }
}

#[test]
fn a_launcher_that_panics_does_not_turn_the_end_into_an_abort_and_is_logged() {
    let h = Harness::new(3);
    let root = h.library("advance-panics");
    let advance = |_next: Next| panic!("the launcher fails");
    let lecture = LectureEnv {
        hub: &h.hub,
        log: &h.log,
        clock: h.clock.as_ref(),
        advance: &advance,
        repo_lock_timeout: Duration::from_secs(5),
    };
    // Both ways the command can end: normally, and while a panic of its own is unwinding.
    drop(LibraryCommand::begin(&lecture, &root).unwrap());
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let _command = LibraryCommand::begin(&lecture, &root).unwrap();
        panic!("the command panics too");
    }));
    assert!(unwound.is_err());
    let logged = h.lines.lines();
    assert!(
        LibraryCommand::begin(&lecture, &root).is_some(),
        "the library was freed both times"
    );
    assert_eq!(
        logged
            .iter()
            .filter(|l| l.contains("the launcher panicked"))
            .count(),
        2,
        "{logged:?}"
    );
}

/// Whether a new command is admitted in `root` (and ends again at once).
fn admits_a_command(h: &Harness, root: &str) -> bool {
    h.run(|lecture| LibraryCommand::begin(lecture, root).is_some())
}
