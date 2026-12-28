//! The step every child's start takes first, so that a `fork` in this process can't kill its child.
//!
//! On macOS `fork` runs the system's own handlers in the child before it returns, and one of them
//! (`_notify_fork_child`, of the notification library every process links) waits for that
//! library's one-time set-up to be done. When another thread of ours is in the middle of that
//! set-up at the moment of the `fork`, the child inherits a set-up that no thread is doing any
//! more, and aborts inside `fork`: it ends by signal 9 before it runs a line, with nothing on its
//! standard error. In a process that has not used the library yet, anything can be that first use,
//! on any thread: a log line's local time, a preference read, a file watcher's first stream.
//!
//! The cure is to have the set-up finished before the first `fork`. A thread of our own makes the
//! one call that finishes it, and the forking thread waits for that thread. The call asks the
//! notification service nothing, so it takes no time when no other thread is in the middle of the
//! set-up, and when one is, it waits for that thread to finish. The wait has a limit
//! ([`READY_WAIT`]); past it the child starts without waiting longer, rather than a start that
//! waits for ever on a thread that does not come back.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::Builder;
use std::time::Duration;

/// The longest a child's start waits for the set-up of the notification library.
pub(crate) const READY_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Nobody has asked yet.
    New,
    /// The work runs on a thread of its own, and the callers wait for it.
    Running,
    /// The work was not done within the limit: no later call waits for it.
    Late,
    Done,
}

/// Runs a piece of work once, on a thread of its own, and lets callers wait for it up to a limit.
pub(crate) struct Ready {
    phase: Mutex<Phase>,
    changed: Condvar,
}

impl Ready {
    pub(crate) const fn new() -> Ready {
        Ready {
            phase: Mutex::new(Phase::New),
            changed: Condvar::new(),
        }
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        // Nothing runs while the lock is held, so a panic can't leave a half-made change.
        self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts `work` the first time, then waits until it is done or `limit` has passed. A later
    /// call returns at once when the work is done, or when an earlier call has given up waiting.
    pub(crate) fn wait(self: &Arc<Self>, limit: Duration, work: impl FnOnce() + Send + 'static) {
        let mut phase = self.phase();
        if *phase == Phase::New {
            *phase = Phase::Running;
            let me = self.clone();
            let spawned = Builder::new()
                .name("arbor-fork-ready".into())
                .spawn(move || {
                    work();
                    *me.phase() = Phase::Done;
                    me.changed.notify_all();
                });
            if spawned.is_err() {
                *phase = Phase::Late;
                return;
            }
        }
        let (mut phase, _) = self
            .changed
            .wait_timeout_while(phase, limit, |phase| *phase == Phase::Running)
            .unwrap_or_else(|e| e.into_inner());
        if *phase == Phase::Running {
            *phase = Phase::Late;
        }
    }

    #[cfg(any(test, target_os = "macos"))]
    fn is_done(&self) -> bool {
        *self.phase() == Phase::Done
    }
}

/// The step of this process, made by the first [`before_fork`].
#[cfg(target_os = "macos")]
static READY: std::sync::OnceLock<Arc<Ready>> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
extern "C" {
    /// Whether `token` is a valid notification token. It answers from the library's own table, and
    /// the first call finishes the library's set-up.
    fn notify_is_valid_token(token: std::os::raw::c_int) -> bool;
}

/// Makes the set-up of the notification library done in this process, before a `fork`.
pub(crate) fn before_fork() {
    #[cfg(target_os = "macos")]
    {
        READY
            .get_or_init(|| Arc::new(Ready::new()))
            .wait(READY_WAIT, || {
                // SAFETY: a plain call that takes an integer and keeps nothing.
                let _ = unsafe { notify_is_valid_token(-1) };
            });
    }
}

/// Whether the step is done in this process: [`before_fork`] has been called and its work has
/// ended.
#[cfg(target_os = "macos")]
pub(crate) fn is_done() -> bool {
    READY.get().is_some_and(|ready| ready.is_done())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::time::Instant;

    #[test]
    fn the_work_runs_once_and_a_caller_waits_until_it_is_done() {
        let ready = Arc::new(Ready::new());
        let runs = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let counted = runs.clone();
            ready.wait(Duration::from_secs(60), move || {
                std::thread::sleep(Duration::from_millis(30));
                counted.fetch_add(1, Ordering::SeqCst);
            });
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            assert!(ready.is_done());
        }
    }

    #[test]
    fn work_that_never_returns_holds_one_caller_for_the_limit_and_no_later_one() {
        let ready = Arc::new(Ready::new());
        let (_hold, never) = channel::<()>();
        let begun = Instant::now();
        ready.wait(Duration::from_millis(100), move || {
            let _ = never.recv();
        });
        let first = begun.elapsed();
        assert!(first >= Duration::from_millis(100), "{first:?}");
        assert!(first < Duration::from_secs(5), "{first:?}");
        assert!(!ready.is_done());

        let begun = Instant::now();
        for _ in 0..3 {
            ready.wait(Duration::from_secs(5), || panic!("the work runs once"));
        }
        assert!(
            begun.elapsed() < Duration::from_secs(2),
            "{:?}",
            begun.elapsed()
        );
    }

    #[test]
    fn two_callers_at_once_both_wait_for_the_one_run() {
        let ready = Arc::new(Ready::new());
        let (release, gate) = channel::<()>();
        let (started, running) = channel::<()>();
        let first = {
            let ready = ready.clone();
            std::thread::spawn(move || {
                ready.wait(Duration::from_secs(60), move || {
                    started.send(()).unwrap();
                    let _ = gate.recv();
                });
            })
        };
        running.recv().unwrap();
        let second = {
            let ready = ready.clone();
            std::thread::spawn(move || {
                ready.wait(Duration::from_secs(60), || panic!("the work runs once"));
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!first.is_finished() && !second.is_finished());
        release.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        assert!(ready.is_done());
    }
}
