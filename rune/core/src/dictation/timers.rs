//! The two waits of a dictation (the auto-stop and the wait for the final text), made a seam so
//! a test holds one open and fires it when it chooses.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Builder;
use std::time::Duration;

use crate::guard;
use crate::log::LogWriter;

/// Runs a closure once after a wait.
pub trait Timers: Send + Sync {
    /// Runs `f` once, on a thread of the timer's, after `wait`, unless the returned [`Timer`] is
    /// dropped first. It never runs `f` before it returns: the caller holds a lock of its own.
    ///
    /// Errors: the system gave no thread to wait on. Nothing will ever run `f`, and the caller
    /// must not wait for it.
    fn after(&self, wait: Duration, f: Box<dyn FnOnce() + Send>) -> io::Result<Timer>;
}

/// A wait that has been asked for. Dropping it cancels the wait; a closure that has already
/// started is not stopped.
pub struct Timer {
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl Timer {
    pub fn new(cancel: impl FnOnce() + Send + 'static) -> Timer {
        Timer {
            cancel: Some(Box::new(cancel)),
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// Timers whose closure that panics is caught on the timer's thread and logged with the thread's
/// name, so a panic is never lost to the process's own hook. Whatever [`Timers`] it wraps, the
/// closure it is given is the one that is run, inside the catch.
pub(super) struct Caught {
    inner: Arc<dyn Timers>,
    log: Arc<LogWriter>,
}

impl Caught {
    pub(super) fn new(inner: Arc<dyn Timers>, log: Arc<LogWriter>) -> Caught {
        Caught { inner, log }
    }
}

impl Timers for Caught {
    fn after(&self, wait: Duration, f: Box<dyn FnOnce() + Send>) -> io::Result<Timer> {
        let log = self.log.clone();
        self.inner.after(
            wait,
            Box::new(move || {
                let _ = guard::catch(&log, "running a dictation timer", f);
            }),
        )
    }
}

/// One thread for each wait, which ends when the wait is over or cancelled, so no thread outlives
/// the session it waited for by more than a moment.
#[derive(Clone, Default)]
pub struct ThreadTimers {
    running: Arc<AtomicUsize>,
}

impl ThreadTimers {
    pub fn new() -> ThreadTimers {
        ThreadTimers::default()
    }

    /// How many timer threads have not ended.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }
}

/// Counts a timer thread as running until it ends, however it ends.
struct Running(Arc<AtomicUsize>);

impl Running {
    fn start(count: &Arc<AtomicUsize>) -> Running {
        count.fetch_add(1, Ordering::SeqCst);
        Running(count.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Timers for ThreadTimers {
    fn after(&self, wait: Duration, f: Box<dyn FnOnce() + Send>) -> io::Result<Timer> {
        let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
        let running = Running::start(&self.running);
        let seen = cancelled.clone();
        // A thread that can't be made drops this closure, and with it the count of the thread.
        Builder::new()
            .name("arbor-dictation-timer".to_string())
            .spawn(move || {
                let _running = running;
                let (flag, changed) = &*seen;
                let flag = flag.lock().unwrap_or_else(|e| e.into_inner());
                let (flag, _) = changed
                    .wait_timeout_while(flag, wait, |cancelled| !*cancelled)
                    .unwrap_or_else(|e| e.into_inner());
                let cancelled = *flag;
                drop(flag);
                if !cancelled {
                    f();
                }
            })?;
        Ok(Timer::new(move || {
            let (flag, changed) = &*cancelled;
            *flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
            changed.notify_all();
        }))
    }
}
