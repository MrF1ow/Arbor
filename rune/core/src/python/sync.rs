//! `uv sync`, once per app run, before the first worker call.
//!
//! v0.6.3 had no such step: `uv run` made the environment on the first call, which could take a
//! minute with no word. Running `uv sync` first, under a lock, makes that wait one named step.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::error::ApiError;
use crate::process::CancelToken;

/// How often a caller that waits looks at its own token.
const LOOK: Duration = Duration::from_millis(50);

/// Why [`Once::ensure`] gave no success.
#[derive(Debug)]
pub enum Stop {
    /// The caller's own token was cancelled while it waited. The step is not stopped, and the
    /// cancel is not remembered as its failure.
    Cancelled,
    /// The step failed (or panicked, or its thread did not start).
    Failed(ApiError),
}

/// How one run of the step ended, once it has. The callers that waited for it read it here, so
/// none of them can be told how a later attempt ended.
type Attempt = Arc<OnceLock<Result<(), ApiError>>>;

#[derive(Default)]
struct State {
    done: bool,
    /// The attempt that is running.
    running: Option<Attempt>,
    /// Callers waiting for the attempt that is running.
    waiting: usize,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Rung when an attempt ends.
    ended: Condvar,
    /// Rung when a caller starts to wait, so a test can know it is waiting without guessing.
    arrived: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs a setup step until it has worked once.
///
/// The step belongs to no caller: it runs on a thread of its own, and every caller, the one that
/// started it too, waits for its end, or for its own token to be cancelled (looked at every
/// [`LOOK`]), whichever comes first. A caller that leaves does not stop the step. If the step
/// works they all go on. If it fails, the callers that waited get that same failure (they don't
/// each run it again, which would make the last wait for as many tries as there are callers), and
/// it is not remembered: the next caller to arrive afterwards tries again. A step that panics
/// counts as a failure, and a thread that cannot be started is one as well.
#[derive(Default)]
pub struct Once {
    shared: Arc<Shared>,
}

impl Once {
    /// Whether the step has worked.
    pub fn is_done(&self) -> bool {
        self.shared.lock().done
    }

    /// Waits for the step to have worked, starting it if it is not running. `step` is used only
    /// if this call is the one that starts it.
    pub fn ensure(
        &self,
        cancel: &CancelToken,
        step: impl FnOnce() -> Result<(), ApiError> + Send + 'static,
    ) -> Result<(), Stop> {
        self.ensure_unless(&|| cancel.is_cancelled(), step)
    }

    /// [`Once::ensure`] for a caller whose reason to stop waiting is not a token: `stop` is asked
    /// every [`LOOK`] while the step runs.
    pub fn ensure_unless(
        &self,
        stop: &dyn Fn() -> bool,
        step: impl FnOnce() -> Result<(), ApiError> + Send + 'static,
    ) -> Result<(), Stop> {
        let mut state = self.shared.lock();
        if state.done {
            return Ok(());
        }
        let attempt = match &state.running {
            Some(attempt) => Arc::clone(attempt),
            None => {
                let attempt = self.start(step).map_err(Stop::Failed)?;
                state.running = Some(Arc::clone(&attempt));
                attempt
            }
        };
        state.waiting += 1;
        self.shared.arrived.notify_all();
        let result = loop {
            if let Some(result) = attempt.get() {
                break result.clone().map_err(Stop::Failed);
            }
            if stop() {
                break Err(Stop::Cancelled);
            }
            state = self
                .shared
                .ended
                .wait_timeout(state, LOOK)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        state.waiting -= 1;
        result
    }

    /// Runs `step` on a thread of its own. Called with the lock held, which the thread needs to
    /// say that it has ended: so it can't end before the caller has noted the attempt.
    fn start(
        &self,
        step: impl FnOnce() -> Result<(), ApiError> + Send + 'static,
    ) -> Result<Attempt, ApiError> {
        let attempt = Attempt::default();
        let (shared, own) = (Arc::clone(&self.shared), Arc::clone(&attempt));
        std::thread::Builder::new()
            .name("uv-sync".to_string())
            .spawn(move || {
                // A step that panics must not leave every caller waiting for it.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(step))
                    .unwrap_or_else(|_| {
                        Err(ApiError::io(
                            "the setup step stopped unexpectedly".to_string(),
                        ))
                    });
                let mut state = shared.lock();
                state.running = None;
                state.done = result.is_ok();
                let _ = own.set(result);
                shared.ended.notify_all();
            })
            .map_err(|error| ApiError::io(format!("could not start the setup step: {error}")))?;
        Ok(attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;

    /// How long a test lets a caller that must come back at once take.
    const BACK: Duration = Duration::from_secs(2);

    fn failure(text: &str) -> ApiError {
        ApiError::io(text.to_string())
    }

    fn message(result: Result<(), Stop>) -> String {
        match result {
            Err(Stop::Failed(error)) => error.message,
            Err(Stop::Cancelled) => "cancelled".to_string(),
            Ok(()) => "ok".to_string(),
        }
    }

    impl Once {
        /// Blocks until `count` callers are waiting for the running attempt.
        fn wait_for_waiters(&self, count: usize) {
            let mut state = self.shared.lock();
            while state.waiting < count {
                state = self
                    .shared
                    .arrived
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    /// Runs `ensure` on a thread, and gives what it answered through the channel.
    fn ensure_on_thread(
        once: &Arc<Once>,
        cancel: &CancelToken,
        step: impl FnOnce() -> Result<(), ApiError> + Send + 'static,
    ) -> mpsc::Receiver<Result<(), Stop>> {
        let (once, cancel) = (Arc::clone(once), cancel.clone());
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(once.ensure(&cancel, step));
        });
        receive
    }

    /// Callers that wait for a failed attempt get its failure, run nothing themselves, and the
    /// next caller after it tries again.
    #[test]
    fn callers_that_waited_share_a_failure_and_the_next_caller_tries_again() {
        let once = Arc::new(Once::default());
        let never = CancelToken::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (release, hold) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let first = {
            let runs = Arc::clone(&runs);
            ensure_on_thread(&once, &never, move || {
                runs.fetch_add(1, Ordering::SeqCst);
                started.send(()).unwrap();
                hold.recv().unwrap();
                Err(failure("first attempt failed"))
            })
        };
        running.recv().unwrap();
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let runs = Arc::clone(&runs);
                ensure_on_thread(&once, &never, move || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .collect();
        once.wait_for_waiters(4);
        release.send(()).unwrap();
        assert_eq!(message(first.recv().unwrap()), "first attempt failed");
        for waiter in waiters {
            assert_eq!(message(waiter.recv().unwrap()), "first attempt failed");
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "only the first caller's step ran"
        );
        assert!(!once.is_done());
        let again = Arc::clone(&runs);
        once.ensure(&never, move || {
            again.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(once.is_done());
        // Done once: nothing runs again.
        once.ensure(&never, || panic!("ran again")).unwrap();
    }

    /// Callers that waited for an attempt that worked go on with no step of their own.
    #[test]
    fn callers_that_waited_for_a_success_run_nothing() {
        let once = Arc::new(Once::default());
        let never = CancelToken::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (release, hold) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let first = {
            let runs = Arc::clone(&runs);
            ensure_on_thread(&once, &never, move || {
                runs.fetch_add(1, Ordering::SeqCst);
                started.send(()).unwrap();
                hold.recv().unwrap();
                Ok(())
            })
        };
        running.recv().unwrap();
        let waiter = ensure_on_thread(&once, &never, || panic!("a waiter ran the step"));
        once.wait_for_waiters(2);
        release.send(()).unwrap();
        first.recv().unwrap().unwrap();
        waiter.recv().unwrap().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A step that panics leaves no caller waiting for it.
    #[test]
    fn a_step_that_panics_does_not_leave_later_callers_waiting() {
        let once = Arc::new(Once::default());
        let never = CancelToken::new();
        let crashed = once.ensure(&never, || panic!("step crashed"));
        assert!(matches!(crashed, Err(Stop::Failed(_))), "{crashed:?}");
        assert!(!once.is_done());
        once.ensure(&never, || Ok(())).unwrap();
        assert!(once.is_done());
    }

    /// A caller whose token is cancelled leaves within a moment, as cancelled; the step goes on
    /// and ends once, and what it did is not touched by the cancel.
    #[test]
    fn a_cancelled_caller_leaves_at_once_and_the_step_goes_on() {
        let once = Arc::new(Once::default());
        let (release, hold) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let runs = Arc::new(AtomicUsize::new(0));
        let own = CancelToken::new();
        let first = {
            let runs = Arc::clone(&runs);
            ensure_on_thread(&once, &own, move || {
                runs.fetch_add(1, Ordering::SeqCst);
                started.send(()).unwrap();
                hold.recv().unwrap();
                Ok(())
            })
        };
        running.recv().unwrap();
        let other = ensure_on_thread(&once, &CancelToken::new(), || panic!("ran a second step"));
        once.wait_for_waiters(2);
        own.cancel();
        let left = first.recv_timeout(BACK).expect("the caller left");
        assert!(matches!(left, Err(Stop::Cancelled)), "{left:?}");
        // The caller that did not cancel is still waiting, and the step has not been touched.
        assert!(other.try_recv().is_err());
        assert!(!once.is_done());
        release.send(()).unwrap();
        other.recv_timeout(BACK).unwrap().unwrap();
        assert!(once.is_done());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A caller whose token is cancelled is not the step's failure: when the step then fails, the
    /// next caller tries again.
    #[test]
    fn a_cancel_is_never_the_steps_remembered_error() {
        let once = Arc::new(Once::default());
        let (release, hold) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let own = CancelToken::new();
        let first = ensure_on_thread(&once, &own, move || {
            started.send(()).unwrap();
            hold.recv().unwrap();
            Err(failure("sync failed"))
        });
        running.recv().unwrap();
        let other = ensure_on_thread(&once, &CancelToken::new(), || Ok(()));
        once.wait_for_waiters(2);
        own.cancel();
        assert!(matches!(
            first.recv_timeout(BACK).unwrap(),
            Err(Stop::Cancelled)
        ));
        release.send(()).unwrap();
        assert_eq!(message(other.recv_timeout(BACK).unwrap()), "sync failed");
        once.ensure(&CancelToken::new(), || Ok(())).unwrap();
        assert!(once.is_done());
    }

    /// A caller hears how the attempt it waited for ended, also when a new attempt has started and
    /// failed before it woke. Only a race shows it, so it is run many times.
    #[test]
    fn a_caller_is_never_told_how_a_later_attempt_ended() {
        for round in 0..300 {
            let once = Arc::new(Once::default());
            let never = CancelToken::new();
            let (release, hold) = mpsc::channel::<()>();
            let first = ensure_on_thread(&once, &never, move || {
                hold.recv().unwrap();
                Err(failure("first"))
            });
            once.wait_for_waiters(1);
            let waiter = ensure_on_thread(&once, &never, || Err(failure("not run")));
            once.wait_for_waiters(2);
            release.send(()).unwrap();
            while message(once.ensure(&never, || Err(failure("second")))) == "first" {}
            assert_eq!(message(first.recv().unwrap()), "first", "round {round}");
            assert_eq!(message(waiter.recv().unwrap()), "first", "round {round}");
        }
    }
}
