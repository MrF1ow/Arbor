//! What a library-wide command (replace a lecture, add one, rename, apply auto-names) needs
//! from the app, and the registration that keeps the library to itself while it runs.
//!
//! A [`LibraryCommand`] is registered with the hub's scheduler, which refuses it while a job runs
//! or waits in the library, another command runs there, or the library is held (a sync runs, or a
//! sync conflict is open). Registering and the check are one step, so no job or sync starts in
//! between. It ends, and what waited behind it is let go, when it is dropped: an early return
//! and a panic end it as surely as a normal finish.
//!
//! What the command runs is the caller's. [`LibraryCommand::run_after`] sees to the order:
//!
//! 1. wait for the repository lock (`git.lock`), at most `repo_lock_timeout`: a lock that stays
//!    held fails the command with nothing changed;
//! 2. look again for a hold, which may have come while it waited (a sync Core didn't start, a
//!    committer's, ended in a conflict): then nothing runs and nothing changed, and the caller
//!    refuses as it does for a hold [`LibraryCommand::begin`] saw;
//! 3. run the change the command makes itself (`before`), and then the worker.
//!
//! What the hub says should start or sync now when the command ends (the library's waiting jobs
//! and owed sync) goes to `advance`, never dropped.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::clock::Clock;
use crate::error::ApiError;
use crate::job_hub::{conflict_session_exists, JobHub, Next};
use crate::job_rows::selected_at;
use crate::job_scheduler::{library_command, Admit};
use crate::log::{Level, LogWriter};
use crate::repo_locks::wait_for_repo_lock_unless;
use crate::sync_result::reports_sync_conflict;

/// How long a command waits for `git.lock` before it gives up.
pub const REPO_LOCK_WAIT: Duration = Duration::from_secs(30);

/// The text of a command that found the library's lock held for its whole wait.
pub const LIBRARY_BUSY: &str = "The library is busy. Try again in a moment.";

/// Everything a library command needs from the app, so a test can stand in for each part.
pub struct LectureEnv<'a> {
    pub hub: &'a JobHub,
    pub log: &'a LogWriter,
    pub clock: &'a dyn Clock,
    /// What to launch or sync now that a command ended and freed the library's waiting jobs.
    pub advance: &'a (dyn Fn(Next) + Sync),
    /// How long to wait for the repository lock.
    pub repo_lock_timeout: Duration,
}

/// A library-wide command registered with the scheduler. It ends when this drops.
pub struct LibraryCommand<'a> {
    lecture: &'a LectureEnv<'a>,
    id: String,
    root: String,
}

impl<'a> LibraryCommand<'a> {
    /// Registers the command, or `None` when the library is busy: a job runs or waits in it,
    /// another command runs, or the library is held.
    pub fn begin(lecture: &'a LectureEnv<'a>, root: &str) -> Option<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = format!(
            "lecture-command-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let (ticket, placeholder) = library_command(id.clone(), root, selected_at(lecture.clock));
        match lecture.hub.submit(ticket, placeholder) {
            Admit::Started => Some(LibraryCommand {
                lecture,
                id,
                root: root.to_string(),
            }),
            Admit::Refused => None,
            Admit::Queued { .. } => {
                // The scheduler never queues a command, so this arm can't run. Were a change to
                // it to get here, the ticket must not stay behind: nobody holds a registration
                // to end it with.
                debug_assert!(false, "the scheduler queued a library-wide command");
                withdraw_queued_command(lecture, &id);
                None
            }
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Runs `run` under the registration, in the order the module documents. `Ok(None)` means the
    /// library came to be held while the command waited for the lock: `run` and `before` didn't
    /// run.
    ///
    /// Errors: `Busy` [`LIBRARY_BUSY`] when the lock stayed held for the whole wait, with
    /// nothing run and nothing changed; what `before` or `run` return.
    pub fn run_after<T>(
        &self,
        before: impl FnOnce() -> Result<(), ApiError>,
        run: impl FnOnce() -> Result<T, ApiError>,
    ) -> Result<Option<T>, ApiError> {
        let started = Instant::now();
        let timeout = self.lecture.repo_lock_timeout;
        if !wait_for_repo_lock_unless(Path::new(&self.root), self.lecture.log, || {
            started.elapsed() >= timeout
        }) {
            return Err(ApiError::busy(LIBRARY_BUSY));
        }
        if self.library_is_held() {
            return Ok(None);
        }
        before()?;
        run().map(Some)
    }

    /// [`LibraryCommand::run_after`] with nothing to do between the lock wait and `run`.
    pub fn run<T>(&self, run: impl FnOnce() -> Result<T, ApiError>) -> Result<Option<T>, ApiError> {
        self.run_after(|| Ok(()), run)
    }

    /// Whether the library is held now: a sync runs in it or a sync conflict holds it. The
    /// conflict has two signs, because either can come first: a sync writes its session file
    /// (`.arbor/sync-conflict.json`) and lets go of the repository lock, and only then does the
    /// hub hear its outcome; a hub that already holds the library has heard it. Any one is a hold.
    pub fn library_is_held(&self) -> bool {
        conflict_session_exists(&self.root)
            || self.lecture.hub.read(|sched| sched.is_held(&self.root))
    }

    /// Tells the hub what a finished command printed, so a sync conflict it caused holds the
    /// library.
    pub fn note_result(&self, result: &Result<Value, ApiError>) {
        self.lecture
            .hub
            .note_worker_result(&self.root, result.as_ref().is_ok_and(reports_sync_conflict));
    }
}

impl Drop for LibraryCommand<'_> {
    fn drop(&mut self) {
        let next = self.lecture.hub.finish(&self.id);
        // A panic that is unwinding through here must not be turned into an abort by one in
        // `advance`: the command has ended either way, and what the hub freed is handed on.
        if catch_unwind(AssertUnwindSafe(|| (self.lecture.advance)(next))).is_err() {
            self.lecture.log.log(
                Level::Warn,
                "jobs",
                "what a library command freed could not be started: the launcher panicked",
            );
        }
    }
}

/// Takes a command ticket the scheduler left waiting out of the queue again and hands on what
/// its leaving frees. No job row exists for it, so the queue is all there is to clean.
pub fn withdraw_queued_command(lecture: &LectureEnv, id: &str) {
    let (_outcome, next) = lecture.hub.cancel(id);
    (lecture.advance)(next);
}
