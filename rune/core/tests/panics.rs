//! What a panic is allowed to take: only the call, job or event it happened in.
//!
//! The calls run through `Calls` (the pool of four threads and the threads of their own) and
//! `Core::call`; a job's panic is in `job_runner.rs`. Every test reads what a panic did from the
//! answer and the test's own log, never from the process-wide panic hook.

mod common;
mod core_support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::guard;
use arbor_core::{
    ApiError, Calls, ErrorKind, How, MemorySecretStore, SecretError, SecretStore, Thread,
};
use common::{capture_log, LogLines};
use core_support::{until, Setup, WAIT};

fn calls() -> (Calls, LogLines, Arc<arbor_core::LogWriter>) {
    let (log, lines) = capture_log();
    (Calls::new(log.clone()), lines, log)
}

fn text(lines: &LogLines) -> String {
    lines.lines().join("\n")
}

fn internal(message: &str) -> ApiError {
    ApiError::io(format!("Internal error: {message}"))
}

// --- a call that panics ------------------------------------------------------------------------

#[test]
fn a_call_that_panics_fails_as_an_internal_error_and_the_next_call_runs() {
    for thread in [Thread::Pool, Thread::Own] {
        let (calls, lines, _) = calls();
        let failed = calls
            .run(thread, "grade", || -> Result<u8, ApiError> {
                panic!("the grade could not be kept")
            })
            .wait();
        assert_eq!(failed, Err(internal("the grade could not be kept")));
        assert_eq!(failed.unwrap_err().kind, ErrorKind::Io);
        // The next call is run by the same pool, or by a thread of its own, as if nothing happened.
        assert_eq!(calls.run(thread, "next", || Ok(7)).wait(), Ok(7));
        let log = text(&lines);
        assert!(
            log.contains("panicked while running grade: the grade could not be kept"),
            "{log}"
        );
        let name = match thread {
            Thread::Pool => "thread 'arbor-pool-1'",
            Thread::Own => "thread 'arbor-call-grade'",
        };
        assert!(log.contains(name), "{log}");
    }
}

#[test]
fn a_panic_that_carries_no_text_says_so_and_a_formatted_one_gives_its_text() {
    let (calls, _, _) = calls();
    let none = calls
        .run(Thread::Pool, "odd", || -> Result<(), ApiError> {
            std::panic::panic_any(42_u8)
        })
        .wait();
    assert_eq!(none, Err(internal("a panic with no message")));
    let formatted = calls
        .run(Thread::Pool, "fmt", || -> Result<(), ApiError> {
            panic!("{} of {}", 3, 4)
        })
        .wait();
    assert_eq!(formatted, Err(internal("3 of 4")));
}

/// What a panic can carry: a value whose own drop panics.
struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("the drop of what the panic carried");
        }
    }
}

#[test]
fn a_panic_that_carries_a_value_whose_drop_panics_takes_no_more_than_any_other() {
    let (calls, _, log) = calls();
    let failed = calls
        .run(Thread::Own, "odd", || -> Result<(), ApiError> {
            std::panic::panic_any(PanicsOnDrop)
        })
        .wait();
    assert_eq!(failed, Err(internal("a panic with no message")));
    // An event's panic stays inside, so the thread that serves the events goes on.
    let thread = std::thread::spawn(move || {
        guard::catch_event(&log, "an event", || std::panic::panic_any(PanicsOnDrop))
    });
    assert!(matches!(thread.join(), Ok(false)));
}

#[test]
fn a_key_in_a_panics_text_reaches_neither_the_answer_nor_the_log() {
    let (calls, lines, log) = calls();
    log.register_secret("sk-in-a-panic");
    let failed = calls
        .run(Thread::Pool, "keyed", || -> Result<(), ApiError> {
            panic!("the request with sk-in-a-panic failed")
        })
        .wait()
        .unwrap_err();
    assert_eq!(
        failed.message,
        "Internal error: the request with *** failed"
    );
    assert!(!text(&lines).contains("sk-in-a-panic"), "{}", text(&lines));
}

#[test]
fn a_long_panic_text_is_cut_for_the_answer() {
    let (calls, _, _) = calls();
    let failed = calls
        .run(Thread::Pool, "long", || -> Result<(), ApiError> {
            panic!("{}", "x".repeat(5000))
        })
        .wait()
        .unwrap_err();
    let kept = failed.message.strip_prefix("Internal error: ").unwrap();
    assert_eq!(kept.chars().count(), guard::MESSAGE_CHARS + 1, "{kept}");
    assert!(kept.ends_with('…'));
}

// --- what a panic leaves ---------------------------------------------------------------------------

/// Runs `count` calls at once that each wait until all of them are inside: they all finish only
/// when `count` threads exist. True when they did.
fn that_many_run_at_once(calls: &Calls, count: usize) -> bool {
    let inside = Arc::new(AtomicUsize::new(0));
    let running: Vec<_> = (0..count)
        .map(|n| {
            let inside = inside.clone();
            calls.run(Thread::Pool, &format!("meet-{n}"), move || {
                inside.fetch_add(1, Ordering::SeqCst);
                Ok(until(Duration::from_secs(10), || {
                    inside.load(Ordering::SeqCst) == count
                }))
            })
        })
        .collect();
    running.into_iter().all(|call| call.wait() == Ok(true))
}

#[test]
fn four_panics_in_a_row_leave_four_working_pool_threads() {
    let (calls, _, _) = calls();
    for n in 0..9 {
        let failed = calls
            .run(Thread::Pool, "boom", move || -> Result<(), ApiError> {
                panic!("panic {n}")
            })
            .wait();
        assert_eq!(failed, Err(internal(&format!("panic {n}"))));
    }
    assert!(that_many_run_at_once(&calls, 4), "fewer than four threads");
    assert_eq!(calls.pool_threads(), 4);
}

#[test]
fn panics_at_the_same_time_fail_only_their_own_calls() {
    let (calls, _, _) = calls();
    let calls_made: Vec<_> = (0..12)
        .map(|n| {
            calls.run(Thread::Pool, "mixed", move || {
                if n % 2 == 0 {
                    panic!("even {n}")
                }
                Ok(n)
            })
        })
        .collect();
    for (n, call) in calls_made.into_iter().enumerate() {
        match call.wait() {
            Ok(value) => assert_eq!((n % 2, value), (1, n)),
            Err(error) => assert_eq!(error, internal(&format!("even {n}"))),
        }
    }
}

#[test]
fn the_pool_serves_calls_in_the_order_they_were_made() {
    let (calls, _, _) = calls();
    // Four calls hold every thread; each is let go by its own signal.
    let (started_tx, started_rx) = channel::<String>();
    let mut gates: Vec<Sender<()>> = Vec::new();
    let mut held = Vec::new();
    for n in 0..4 {
        let (gate_tx, gate_rx) = channel::<()>();
        gates.push(gate_tx);
        let started = started_tx.clone();
        held.push(calls.run(Thread::Pool, "held", move || {
            started.send(format!("held {n}")).unwrap();
            let _ = gate_rx.recv_timeout(Duration::from_secs(30));
            Ok(())
        }));
    }
    for _ in 0..4 {
        started_rx.recv_timeout(WAIT).unwrap();
    }
    let queued: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            let started = started_tx.clone();
            calls.run(Thread::Pool, name, move || {
                started.send(name.to_string()).unwrap();
                Ok(())
            })
        })
        .collect();
    // Nothing queued has begun while all four threads are held.
    assert!(started_rx.recv_timeout(Duration::from_millis(200)).is_err());
    for (gate, expected) in gates.iter().zip(["a", "b", "c"]) {
        gate.send(()).unwrap();
        assert_eq!(started_rx.recv_timeout(WAIT).unwrap(), expected);
    }
    for call in queued.into_iter().chain(held) {
        // The last gate is let go by the drop of the sender.
        drop(gates.pop());
        assert_eq!(call.wait(), Ok(()));
    }
}

#[test]
fn a_caller_that_has_gone_harms_nobody() {
    let (calls, lines, _) = calls();
    let (inside_tx, inside_rx) = channel::<()>();
    let (go_tx, go_rx) = channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let call = calls.run(
        Thread::Pool,
        "abandoned",
        move || -> Result<(), ApiError> {
            inside_tx.send(()).unwrap();
            let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
            panic!("nobody is waiting for this")
        },
    );
    inside_rx.recv_timeout(WAIT).unwrap();
    drop(call);
    go_tx.send(()).unwrap();
    // The call's panic is logged and the thread takes the next call.
    assert!(until(WAIT, || text(&lines).contains("nobody is waiting")));
    assert_eq!(calls.run(Thread::Pool, "after", || Ok(1)).wait(), Ok(1));
}

/// An answer that panics as it is dropped. When the caller has gone, that happens on the pool's
/// thread, outside the call's own catch.
struct DropsBadly;

impl Drop for DropsBadly {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("an answer that panics as it is dropped");
        }
    }
}

#[test]
fn an_answer_that_panics_as_it_is_dropped_leaves_the_pool_threads_working() {
    let (calls, lines, _) = calls();
    // More than the pool's four, so a thread lost to each would leave the last one unrun.
    let bombs = 6;
    for _ in 0..bombs {
        let (inside_tx, inside_rx) = channel::<()>();
        let (go_tx, go_rx) = channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let call = calls.run(Thread::Pool, "bomb", move || {
            inside_tx.send(()).unwrap();
            let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
            Ok(DropsBadly)
        });
        inside_rx.recv_timeout(WAIT).unwrap();
        // The caller goes before the answer is made: the answer is dropped on the pool's thread.
        drop(call);
        go_tx.send(()).unwrap();
    }
    let said = |lines: &LogLines| {
        text(lines)
            .matches("goes on after the panic while running a call on the pool")
            .count()
    };
    assert!(until(WAIT, || said(&lines) == bombs), "{}", text(&lines));
    assert!(text(&lines).contains("an answer that panics as it is dropped"));
    assert_eq!(calls.run(Thread::Pool, "after", || Ok(1)).wait(), Ok(1));
    assert!(that_many_run_at_once(&calls, 4), "fewer than four threads");
}

#[test]
fn a_call_that_waits_for_a_caller_that_gave_up_is_still_answered_once() {
    let (calls, _, _) = calls();
    let call = calls.run(Thread::Own, "slow", || {
        std::thread::sleep(Duration::from_millis(300));
        Ok(5)
    });
    assert!(call.wait_timeout(Duration::from_millis(20)).is_none());
    assert_eq!(call.wait_timeout(WAIT), Some(Ok(5)));
}

// --- a thread that can't be made -------------------------------------------------------------------

#[test]
fn a_thread_that_cannot_be_made_answers_its_caller() {
    let (log, lines) = capture_log();
    let refuse: arbor_core::Spawner = Arc::new(|_, _| Err(std::io::Error::other("out of threads")));
    let calls = Calls::with_spawner(log, refuse);
    let own = calls.run(Thread::Own, "chat", || Ok(1));
    assert_eq!(
        own.wait(),
        Err(ApiError::io(
            "could not start a thread for chat: out of threads"
        ))
    );
    let pooled = calls.run(Thread::Pool, "short", || Ok(1));
    let error = pooled.wait().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("out of threads"), "{error}");
    assert!(text(&lines).contains("could not start"), "{}", text(&lines));
}

#[test]
fn a_pool_that_can_make_only_one_thread_still_answers_every_call() {
    let (log, _) = capture_log();
    let made = Arc::new(AtomicUsize::new(0));
    let counted = made.clone();
    let one_only: arbor_core::Spawner = Arc::new(move |name, body| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::Builder::new().name(name).spawn(body).map(drop)
        } else {
            Err(std::io::Error::other("out of threads"))
        }
    });
    let calls = Calls::with_spawner(log, one_only);
    let all: Vec<_> = (0..6)
        .map(|n| calls.run(Thread::Pool, "one", move || Ok(n)))
        .collect();
    for (n, call) in all.into_iter().enumerate() {
        assert_eq!(call.wait(), Ok(n));
    }
    assert_eq!(calls.pool_threads(), 1);
}

// --- the end of the pool ---------------------------------------------------------------------------

#[test]
fn closing_answers_the_calls_that_have_not_begun_as_busy_and_refuses_the_later_ones() {
    let (calls, _, _) = calls();
    let (inside_tx, inside_rx) = channel::<()>();
    let (go_tx, go_rx) = channel::<()>();
    let go_rx = Arc::new(Mutex::new(go_rx));
    let holders: Vec<_> = (0..4)
        .map(|_| {
            let (inside, go) = (inside_tx.clone(), go_rx.clone());
            calls.run(Thread::Pool, "holder", move || {
                inside.send(()).unwrap();
                let _ = go.lock().unwrap().recv_timeout(Duration::from_secs(30));
                Ok(())
            })
        })
        .collect();
    for _ in 0..4 {
        inside_rx.recv_timeout(WAIT).unwrap();
    }
    let waiting = calls.run(Thread::Pool, "waiting", || Ok(()));
    calls.close();
    let busy = ApiError::busy("Arbor is quitting.");
    assert_eq!(waiting.wait(), Err(busy.clone()));
    assert_eq!(calls.run(Thread::Pool, "late", || Ok(())).wait(), Err(busy));
    // A call that had begun is let finish.
    drop(go_tx);
    for call in holders {
        assert_eq!(call.wait(), Ok(()));
    }
}

// --- a lock a panic poisoned -----------------------------------------------------------------------

#[test]
fn a_lock_a_panic_poisoned_is_taken_back_and_logged_once() {
    let (log, lines) = capture_log();
    let state = Arc::new(Mutex::new(vec![1, 2, 3]));
    let poisoner = state.clone();
    let _ = std::thread::spawn(move || {
        let _held = poisoner.lock().unwrap();
        panic!("a panic while the lock was held");
    })
    .join();
    assert!(state.is_poisoned());
    assert_eq!(*guard::lock(&state, &log, "the test list"), [1, 2, 3]);
    assert!(!state.is_poisoned());
    assert_eq!(*guard::lock(&state, &log, "the test list"), [1, 2, 3]);
    let said: Vec<_> = lines
        .lines()
        .into_iter()
        .filter(|line| line.contains("took back the lock of the test list"))
        .collect();
    assert_eq!(said.len(), 1, "{said:?}");
}

// --- Core's calls ------------------------------------------------------------------------------------

#[test]
fn core_runs_a_call_where_it_is_told_and_a_panic_fails_only_that_call() {
    let run = Setup::new().start();
    let failed = run
        .core
        .call("grade", How::pool(), || -> Result<(), ApiError> {
            panic!("the grade failed")
        })
        .wait();
    assert_eq!(failed, Err(internal("the grade failed")));
    assert_eq!(
        run.core.call("settings", How::pool(), || Ok(3)).wait(),
        Ok(3)
    );
    let on_its_own = run
        .core
        .call("sync", How::own(), || -> Result<(), ApiError> {
            panic!("the sync failed")
        })
        .wait();
    assert_eq!(on_its_own, Err(internal("the sync failed")));
    // Core itself is whole: it answers a read of its settings.
    assert!(run.core.settings().is_ok());
    assert!(
        run.log().contains("panicked while running grade"),
        "{}",
        run.log()
    );
}

// --- a panic on a thread of Core's -----------------------------------------------------------------

#[test]
fn a_sink_that_panics_on_a_watch_event_is_logged_with_the_thread_and_the_watch_goes_on() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    let first = AtomicBool::new(true);
    let watched = root.clone();
    run.events.on_event(move |event| {
        if core_support::files_changed(event, &watched) && first.swap(false, Ordering::SeqCst) {
            panic!("the window could not take the event");
        }
    });
    run.write_and_report(&root, "first.pdf", "one");
    // The thread writes two lines, the panic and then that it goes on: wait for the second.
    assert!(
        until(WAIT, || run.log().contains("goes on after the panic")),
        "{}",
        run.log()
    );
    let log = run.log();
    assert!(
        log.contains("panicked while telling the sink of a watch event"),
        "{log}"
    );
    assert!(log.contains("thread 'arbor-watch'"), "{log}");
    // The next event is told, by the same watch.
    run.write_and_report(&root, "second.pdf", "two");
    assert!(until(WAIT, || run
        .events
        .count(|e| core_support::files_changed(e, &root))
        >= 2));
}

/// Keys that panic when asked, once told to.
struct Exploding {
    keys: MemorySecretStore,
    explode: AtomicBool,
}

impl SecretStore for Exploding {
    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError> {
        self.keys.set(account, secret)
    }

    fn get(&self, account: &str) -> Result<Option<String>, SecretError> {
        if self.explode.load(Ordering::SeqCst) {
            panic!("the keychain exploded");
        }
        self.keys.get(account)
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.keys.delete(account)
    }
}

#[test]
fn a_panic_in_a_sign_in_check_is_logged_and_the_refresh_goes_on_to_the_next_check() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "openai_api".to_string();
    let keys = Arc::new(Exploding {
        keys: MemorySecretStore::new(),
        explode: AtomicBool::new(true),
    });
    keys.keys
        .set("openai_api", "sk-test-not-a-real-key")
        .unwrap();
    let mut setup = setup
        .with_settings(settings)
        .with_secret_store(keys.clone());
    setup.auth_refresh = Some(Duration::from_millis(30));
    setup.block_remote_api = false;
    let run = setup.start();
    assert!(until(WAIT, || run.log().contains(
        "panicked while checking a provider's sign-in: the keychain exploded"
    )));
    assert!(
        run.log().contains("thread 'arbor-signin-check'"),
        "{}",
        run.log()
    );
    // The refresh did not stop: once the keys answer, the next check asks the worker.
    keys.explode.store(false, Ordering::SeqCst);
    assert!(until(WAIT, || !run.calls_to("check-auth").is_empty()));
}
