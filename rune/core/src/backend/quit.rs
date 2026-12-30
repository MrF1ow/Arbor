//! The end of Core: [`Core::begin_quit`], [`Core::shutdown`] and [`Core::quit_now`].
//!
//! A normal quit is `begin_quit` on the UI thread (which returns at once) and `shutdown` on a
//! helper thread (which returns when the quit is over). A logout or a shutdown of the machine
//! skips the app's own cleanup, so the app calls `quit_now`, which does by itself, within two
//! seconds, what must not be lost. Dropping a `Core` without either ends the same way `quit_now`
//! does.
//!
//! # `begin_quit`
//!
//! Before it waits for anything, on the caller's thread, `begin_quit` makes the saves
//! ([`Inner::save_first`]: the grade queue's file, and a line in the thread's file for each chat
//! answer that is going, the text so far and a note that it was cut short), and only then does new
//! work get `Busy` "Arbor is quitting." A save waits for the queue's lock and the file's at most
//! [`SAVE_WAIT`] each (a change holds the first while its closure runs), the chat answers' saves
//! together at most [`SAVE_WAIT`], and a queue save that was not made is tried again at the end of
//! `shutdown`. A second call does nothing. The rest runs on a thread of Core's, in this order, and
//! every step is bounded:
//!
//! 1. a job that is released from now on ends cancelled without starting (a flag), and the asking
//!    begins: the background sign-in refresh stops, dictation is cancelled and the running jobs are
//!    told to stop. That runs on a thread of its own ([`Inner::ask_to_stop`], counted among Core's
//!    threads), because each of its steps can be stuck on something the app or a library holds: the
//!    hub's lock (a reconcile of a library holds it while another program writes the library), the
//!    runner's gate (a cancel file on a volume that does not answer), the app's own code. The quit's
//!    thread waits for it no longer than the end of the grace, and goes on whether it has ended or
//!    not;
//! 2. the running jobs, every api call that is at work
//!    ([`Calls::wait_idle`](crate::calls::Calls::wait_idle)), every chat answer and every grade
//!    write that is on its way get [`CoreConfig::quit_grace`] to end. No grade write begins after
//!    the quit has: the writes still in the queue stay in its file for the next start. A child
//!    that serves none of them (the login shell that is asked for the `PATH`, a check of the
//!    sign-in, the idle `serve` worker) holds the quit up for no time. An answer that ends in
//!    time replaces its cut-short line with the whole answer. One that is still going when the
//!    grace is over has its cut-short line rewritten with the text it has by then
//!    ([`Inner::save_late_chat_answers`], bounded by [`SAVE_WAIT`]), and what its worker says
//!    after that is not saved;
//! 3. the grace is over, whatever the asking is stuck on: no commit or sync begins, and every child
//!    is killed with its process group except a commit or sync that is already under way (a worker
//!    running `commit-written` or `sync`, a `git` that changes the repository). Nothing waits for
//!    the log before this, apart from the line of a step that panicked: a kill does not wait for a
//!    line;
//! 4. the commits and syncs under way get until [`Timings::quit_ceiling`], counted from the start
//!    of the quit (less 300 ms, which the kill of what is left and the stop of the bridge take).
//!    That time is theirs alone: when none is under way (at once, or when the last one ends) the
//!    jobs get [`JOB_END_WAIT`] to write their end, never past that time, and a job that has not
//!    ended by then is closed at the next start;
//! 5. whatever is left, those included, is killed, and then the lines say what was found.
//!
//! `shutdown` calls `begin_quit` when nobody did and waits for those steps up to the ceiling. It
//! has one deadline for everything after that, worked out once: [`THREAD_WAIT`] past the ceiling,
//! or past its own call when that comes later. What is left to do at the ceiling is to end what is
//! left, save the queue once more (it retries a write that failed, and waits for each of its locks
//! at most [`SAVE_WAIT`]), stop the watch and the pool, and wait for Core's threads. Each of those
//! waits gets at most what is left of the deadline, and the save is tried even when none is left. So
//! it returns by the deadline whatever hangs. What it takes is a lock that no hung thing holds for
//! long: the fleet's, the call pool's, the watch's and the `serve` pool's hold the thing they guard
//! for the moment it takes to change it, and a start that hangs where a process is made holds none
//! of them (see [`Fleet`](crate::process::Fleet) and the `serve` module).
//!
//! The lines `begin_quit`, `quit_now` and `shutdown` write on the caller's thread are dropped when
//! another thread is inside the log ([`log_if_free`](crate::log::LogWriter::log_if_free)): a
//! caller that must come back at a set time does not wait for the log. The quit's own thread
//! writes its lines with the plain `log`, after the kill they describe, and the asking thread
//! before its steps: either may wait for the log, and nothing else waits for it.
//!
//! # `quit_now`
//!
//! `quit_now` runs on the UI thread, with a few moments left, and anything may be stuck: the hub's
//! lock (a reconcile of a library holds it while another program writes the library), the
//! runner's gate, the library's database, a watch that never starts, the app's sink, the login
//! shell that is asked for the `PATH`, a job writing a great many lines, a child that ignores
//! SIGTERM. So it takes none of the locks any of those hold, calls no sink, waits for no thread and
//! no job, and sends its signals itself. Its steps, each lock-free or bounded by what is written
//! beside it:
//!
//! 1. the same saves as `begin_quit`: each of the queue's lock and the file's waited for at most
//!    [`SAVE_WAIT`] (a change whose closure does not return, or a write that does not end, costs
//!    that and no more, and a line in the log), then one file write; and the chat answers' lines,
//!    written on a thread of their own that is waited for at most [`SAVE_WAIT`] in all;
//! 2. new work is refused (a flag), the runner starts no job and the bridge no call (flags);
//! 3. [`Fleet::close`]: the fleet's flag is set, and its lock, which is held only to enter or take
//!    out one child or to send the signals (never while a process is made), is waited for at most
//!    [`CLOSE_WAIT`] before the children that are not under a commit or sync get SIGKILL (a start
//!    that is still making its process holds nothing up, and ends its own child when it has it);
//! 4. one log line, if the log is free at that moment.
//!
//! So the longest path is `S + CLOSE_WAIT + K`: S three waits of [`SAVE_WAIT`] (the queue's lock,
//! the queue's file, the chat answers) and a file write, K the `killpg` calls, a few microseconds
//! each. A commit or sync under way is left running, as in a
//! normal quit; it ends by itself. Its output is read by nobody then, and a worker that finds its
//! output closed has made its commit or its push before it prints (`tests/quit_real.rs` runs the
//! real worker with no reader and finds the commit whole and the push done); it exits 120 and
//! skips what comes after the first line it could not print: for `commit-written` the search
//! index of what it committed and the sync it would have started.
//!
//! # Where the later saves hook in
//!
//! The grade queue (its lanes, retries and holds) changes the store through
//! [`Core::pending_writes`], so `save_first` already writes what it holds. The chat runner saves
//! each answering chat's text so far, with the cut-short note, in `save_first` too (the user's
//! folder name is found when an answer begins, so the save starts no `git`), and its save of an
//! answer that goes on is the end of step 2, while the fleet is still open and the worker is not
//! yet ended. A save that fails ends the answer with `ChatFailed` from the answer's own thread,
//! never from the thread that quits.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::guard;
use crate::log::Level;
use crate::python::STOP_WAIT;

use super::{lock, Core, Inner, THREAD_WAIT};

/// How long `quit_now` waits for the fleet's lock, which is held for an entry or a pass of signals,
/// a few microseconds, so that only a thread stalled in the middle of one makes it wait at all.
pub const CLOSE_WAIT: Duration = Duration::from_millis(300);

/// How long a quit's save of the grade queue waits for each of the queue's lock and the file's. A
/// change of the queue holds the first for as long as its closure runs, and a write of the file
/// holds the second: neither is waited for without limit (see [`PendingWrites::save_within`]).
///
/// [`PendingWrites::save_within`]: crate::pending_writes::PendingWrites::save_within
pub const SAVE_WAIT: Duration = Duration::from_millis(400);

/// How long the jobs get to write their end (their status, their rows, the notice they do not
/// send) once no commit or sync is under way, counted from the moment the last one ended, or from
/// the end of the grace when none was. The time up to the ceiling is only for a commit or sync that
/// is under way: a job whose end is stuck for another reason (a library's database that another
/// program holds) must not keep the quit waiting for it. A job that has not ended by then is
/// closed at the next start, as every job still marked running is.
pub const JOB_END_WAIT: Duration = Duration::from_secs(2);

/// How long before the ceiling the steps stop waiting for a commit or sync, so that what is left
/// is killed, and the bridge stopped, before `shutdown`'s own wait for the steps ends at the
/// ceiling.
const KILL_MARGIN: Duration = Duration::from_millis(300);

/// Something that happens once, and that a thread can wait for up to a time.
#[derive(Default)]
struct Latch {
    set: Mutex<bool>,
    rung: Condvar,
}

impl Latch {
    fn set(&self) {
        *self.set.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.rung.notify_all();
    }

    /// Waits until it is set or `until`. True when it is.
    fn wait(&self, until: Instant) -> bool {
        let mut set = self.set.lock().unwrap_or_else(|e| e.into_inner());
        while !*set {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return false;
            };
            set = self
                .rung
                .wait_timeout(set, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// Sets a latch when dropped, whichever way the thread that holds it ends.
struct SetOnDrop(Arc<Latch>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.set();
    }
}

/// The state of a quit.
pub(super) struct Quit {
    /// New work is refused from the moment the saves are made.
    refusing: AtomicBool,
    /// When `begin_quit` was first called.
    begun: Mutex<Option<Instant>>,
    /// Set once the steps after the saves have ended.
    done: Latch,
}

impl Quit {
    pub(super) fn new() -> Quit {
        Quit {
            refusing: AtomicBool::new(false),
            begun: Mutex::new(None),
            done: Latch::default(),
        }
    }

    /// Whether new work is refused.
    pub(super) fn refusing(&self) -> bool {
        self.refusing.load(Ordering::SeqCst)
    }

    fn begun_at(&self) -> Option<Instant> {
        *self.begun.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn finish(&self) {
        self.done.set();
    }

    /// Waits until the steps have ended or `until`. True when they have.
    fn wait_done(&self, until: Instant) -> bool {
        self.done.wait(until)
    }
}

impl Core {
    /// Starts the quit and returns at once, on the UI thread: the saves are made first, then new
    /// work is refused as `Busy` "Arbor is quitting.", and the rest (see the module's text) runs on
    /// a thread of Core's. A second call does nothing.
    pub fn begin_quit(&self) {
        let inner = &self.inner;
        {
            let mut begun = inner.quit.begun.lock().unwrap_or_else(|e| e.into_inner());
            if begun.is_some() {
                return;
            }
            *begun = Some(Instant::now());
        }
        inner.save_first();
        inner.quit.refusing.store(true, Ordering::SeqCst);
        inner.grades.quit_began();
        let steps = inner.clone();
        let started = std::thread::Builder::new()
            .name("arbor-quit".to_string())
            .spawn(move || steps.run_quit_steps());
        if let Err(error) = started {
            // Nothing can wait for the steps, so do what can be done with no wait. The caller
            // does not wait for the log either.
            inner.end_without_waiting(Instant::now() + STOP_WAIT);
            inner.quit.finish();
            inner.log.log_if_free(
                Level::Error,
                "quit",
                &format!("could not start the thread that ends Core: {error}; its children were ended at once"),
            );
        }
    }

    /// Ends the backend. Calls [`Core::begin_quit`] if nobody did, waits for the quit's steps up
    /// to the ceiling, saves the queue, stops the watch, and waits for Core's threads. Safe to call
    /// twice, from two threads, and right after `start`: a second call waits for the first, then
    /// returns. It returns by [`THREAD_WAIT`] past the ceiling (counted from the start of the quit),
    /// or past its own call when that comes later, whatever hangs: that is one deadline, and what
    /// is done after the ceiling waits for what is left of it. Never from the app's sink or from a
    /// thread of Core's: it would wait for itself until its deadline; there, `begin_quit`.
    pub fn shutdown(&self) {
        let inner = &self.inner;
        let mut done = lock(&inner.shut_down);
        if *done {
            return;
        }
        let called = Instant::now();
        self.begin_quit();
        let begun = inner.quit.begun_at().unwrap_or(called);
        let ceiling = begun + inner.quit_ceiling;
        let deadline = ceiling.max(called) + THREAD_WAIT;
        if !inner.quit.wait_done(ceiling) {
            // A step hangs. What it would have done is done here, so nothing outlives the ceiling.
            inner.end_without_waiting(deadline);
            inner.log.log_if_free(
                Level::Warn,
                "quit",
                "the quit's steps have not ended at the ceiling; ending what is left",
            );
        }
        // The queue is saved again: a write that failed is tried once more. Tried even when no
        // time is left, with no wait for a lock that is not free.
        if !inner.pending.save_by(SAVE_WAIT, deadline) {
            inner.log.log_if_free(
                Level::Warn,
                "quit",
                "the pending writes could not be saved at the end",
            );
        }
        inner.stop_background();
        inner.watch.close();
        inner.calls.close();
        // The handles stay where they are counted, so a thread that is still alive when the wait
        // is over is still in the counts.
        while Instant::now() < deadline && inner.threads_alive() {
            std::thread::sleep(Duration::from_millis(2));
        }
        *done = true;
    }

    /// For a logout or a shutdown of the machine: refuses new work, makes the same saves as
    /// [`Core::begin_quit`], kills every child except a commit or sync under way, and returns
    /// within two seconds (see the module's text for the sum), whatever Core is doing. Safe to call
    /// twice, after `begin_quit`, during `shutdown` and from two threads.
    pub fn quit_now(&self) {
        self.inner.quit_now();
    }
}

impl Inner {
    /// The saves that come first, before anything waits: the grade queue, which holds a write that
    /// failed to save too and is tried again, and the cut-short line of every chat answer that is
    /// going (see the module's text).
    fn save_first(&self) {
        if !self.pending.save_within(SAVE_WAIT) {
            self.log.log_if_free(
                Level::Warn,
                "quit",
                "the pending writes are not saved yet: the write is tried again at the end",
            );
        }
        self.save_chat_answers_cut_short();
    }

    /// What a quit does when nothing can be waited for: no new job or call, every child ended but
    /// a commit or sync under way. Takes no lock a stuck thread can hold.
    pub(super) fn quit_now(&self) {
        self.save_first();
        self.quit.refusing.store(true, Ordering::SeqCst);
        self.grades.quit_began();
        self.end_without_waiting_for_syncs();
        self.log
            .log_if_free(Level::Info, "quit", "quit_now: the children are ended");
    }

    /// The part of `quit_now` after the saves.
    fn end_without_waiting_for_syncs(&self) {
        self.runner.refuse_starts();
        self.bridge.stop_unspared();
        if !self.fleet.close(CLOSE_WAIT) {
            self.log.log_if_free(
                Level::Warn,
                "quit",
                "the fleet's lock was not free in time: the children are ended by the steps of a normal quit or by their own starts",
            );
        }
    }

    /// Ends every child, those under a commit or sync too, with no wait for one to end by itself:
    /// the last step of the quit, and the last resort. The bridge is told first: a commit that is
    /// killed here was cut short by the quit, and its job must not call it a commit that failed.
    /// The bridge's own wait for the children it told to stop ends by `until`.
    fn end_without_waiting(&self, until: Instant) {
        self.runner.refuse_starts();
        self.bridge.stop_all();
        self.fleet.kill_all();
        self.bridge.shutdown_by(until);
    }

    /// What the quit asks for before the grace: the background sign-in refresh stops, dictation
    /// ends and the running jobs are told to stop. On a thread of its own, since each of these can
    /// be stuck on a lock of a library or on the app's own code, and nothing that comes after waits
    /// for it longer than the grace.
    fn ask_to_stop(&self) {
        let log = &self.log;
        log.log(Level::Info, "quit", "ending: the jobs are told to stop");
        let step = |what: &str, f: &dyn Fn()| {
            guard::catch_event(log, what, f);
        };
        step("stopping the background work", &|| self.stop_background());
        step("ending dictation", &|| self.dictation.end_for_quit());
        step("telling the running jobs to stop", &|| {
            self.runner.stop_for_quit()
        });
    }

    /// The steps of a quit that come after the saves, on the quit thread.
    pub(super) fn run_quit_steps(self: &Arc<Self>) {
        let begun = self.quit.begun_at().unwrap_or_else(Instant::now);
        let ceiling = begun + self.quit_ceiling;
        let grace_end = (begun + self.quit_grace).min(ceiling);
        // The wait for a commit or sync ends a little before the ceiling, which `shutdown` waits for.
        let wait_end = match ceiling.checked_sub(KILL_MARGIN) {
            Some(end) if end > grace_end => end,
            _ => ceiling,
        };
        let log = &self.log;
        let step = |what: &str, f: &dyn Fn()| {
            guard::catch_event(log, what, f);
        };
        // A flag, so it holds whatever the asking is stuck on: a job that is released from now on
        // ends cancelled without starting.
        self.runner.refuse_starts();
        let asked = Arc::new(Latch::default());
        let asking = {
            let (inner, asked) = (self.clone(), asked.clone());
            self.try_spawn("arbor-quit-asks", move || {
                let _rings = SetOnDrop(asked);
                inner.ask_to_stop();
            })
        };
        match &asking {
            // The asking gets until the end of the grace, and the quit goes on whether it has ended.
            Ok(()) => {
                asked.wait(grace_end);
            }
            Err(error) => {
                log.log_if_free(
                    Level::Error,
                    "quit",
                    &format!("could not start the thread that asks the jobs to stop: {error}; they are asked after the children are ended"),
                );
            }
        }
        // The jobs, and the calls at work, get the grace.
        step("waiting for the jobs and calls", &|| {
            self.runner
                .wait_idle(grace_end.saturating_duration_since(Instant::now()));
            self.calls.wait_idle(grace_end);
            self.wait_for_chat_answers(grace_end);
            self.grades.wait_idle(grace_end);
        });
        // The fleet is still open: what an answer that goes on has by now is saved before its
        // worker is ended.
        step("saving the chat answers that are still going", &|| {
            self.save_late_chat_answers()
        });
        // The kill comes before anything is written, and whatever the asking is stuck on.
        step("ending the children", &|| {
            self.bridge.stop_unspared();
            self.fleet.close(CLOSE_WAIT);
        });
        log.log(
            Level::Info,
            "quit",
            "the grace is over: the children are ended, a commit or sync under way is left",
        );
        if asking.is_err() {
            self.ask_to_stop();
        }
        // Only a commit or a sync that is under way gets until the ceiling. When none is left (at
        // once, or when the last one ends) the jobs get `JOB_END_WAIT` to write their end, and no
        // more: one that is stuck on something else is closed at the next start.
        let jobs_late = Cell::new(false);
        step("waiting for a commit or sync", &|| {
            self.fleet.wait_spared_gone(wait_end);
            let jobs_end = (Instant::now() + JOB_END_WAIT).min(wait_end);
            jobs_late.set(
                !self
                    .runner
                    .wait_idle(jobs_end.saturating_duration_since(Instant::now())),
            );
        });
        let left = self.fleet.counts().0;
        step("ending what is left", &|| self.end_without_waiting(ceiling));
        if jobs_late.get() {
            log.log(
                Level::Warn,
                "quit",
                "a job has not written its end in time; it is closed at the next start",
            );
        }
        if left > 0 {
            log.log(
                Level::Warn,
                "quit",
                "the ceiling is reached: the children that are left are killed",
            );
        }
        log.log(Level::Info, "quit", "the quit's steps have ended");
        self.quit.finish();
    }
}
