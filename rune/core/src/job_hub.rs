//! The job hub: the scheduler, the `jobs-running` markers and the sync states Core has announced,
//! behind one lock, with the job rows and the events that go with each change.
//!
//! # The locks
//!
//! The hub has two locks: the hub's own, and the outbox's (see Events). The hub's lock is for
//! bookkeeping. It is never held across a commit, a sync, a process spawn or a database call,
//! with one exception: [`JobHub::reconcile_library`] holds it across its database work, so that
//! no job can be admitted, started or ended while it decides which rows are stale (see there).
//! While it runs, every other call that needs the hub's lock waits; [`JobHub::emit`] does not,
//! because it takes the outbox's lock only. The reconcile looks for stale rows first, on a read
//! that waits for no writer, and asks for the database's write lock only when a row is left to
//! end, once for all of them: when another connection holds that lock it waits at most
//! [`crate::db::BUSY_TIMEOUT`] and fails as `Io`, whatever the number of rows, and the hub is
//! free again then.
//!
//! The order of the two locks is the hub's before the outbox's, and nothing takes the hub's lock
//! while it holds the outbox's. The outbox's lock is held only to push an event, to take one out
//! or to say whether a thread is sending; never across the sink, a log line or a database call.
//!
//! # Events
//!
//! Every event about a job goes through the hub's outbox: the ones the hub's own changes make,
//! and the ones the launcher makes (`JobStarted`, the worker's `Progress` lines), which it gives
//! to [`JobHub::emit`]. An event handed to the sink any other way could overtake one still in the
//! outbox.
//!
//! The outbox is a queue and a flag, `sending`, behind a lock of its own. A change puts its events
//! in the outbox before it lets the hub go, so their order is the order of the changes. Then the
//! thread that finds the outbox idle sends them, one at a time, with neither lock held: it is the
//! one that took the flag, and it clears the flag in the same hold of the outbox's lock in which
//! it finds the queue empty, so an event is never left in the outbox with nobody sending. The sink
//! is therefore never called under a lock, and a sink that calls the hub back gets its answer:
//! the events its call makes are sent after the one it is handling, in order. Such a call waits
//! for the hub's lock like any other, up to a whole reconcile, and the thread that is sending
//! waits with it: a sink should hand the event on and leave the hub alone. A thread whose
//! change finds another thread sending returns before its events are sent; that thread sends
//! them, and every event of a call has arrived once the calls of all threads have returned.
//!
//! A slow sink makes the outbox grow and keeps the thread that is sending in the sink until the
//! outbox is empty. No other call waits for it: not a change, not [`JobHub::emit`], which only
//! pushes its event and returns when another thread is sending. [`EventSink::send`] may not
//! block: that is its contract in [`crate::events`], and a sink that blocks breaks it and holds up
//! the one thread that sends. A sink that panics loses the event it was sent and nothing else: the
//! panic is caught, the hub logs one line that says a sink panicked, with neither the event nor
//! the panic's text, and the next event is sent. The panic itself is reported by the process's
//! panic hook, as any other panic is, and that report carries its message. Every call therefore
//! gets its answer.
//!
//! # A job's end
//!
//! A running job ends once. [`JobHub::complete_job`] claims the end under the lock: the first
//! caller writes the row, sends the exit line, frees the slot and sends `JobFinished`; a second
//! `complete_job` for the same job, and a [`JobHub::cancel`] that comes after, find nothing to do.
//! The claim is what gives a job one end: the row takes any end written to it by id, as v0.6.3's
//! does, so that the job's own end replaces the one another Arbor on the same library wrote for a
//! row it took to be a closed app's.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::clock::Clock;
use crate::error::ApiError;
use crate::events::{
    CoreEvent, EventSink, JobId, JobStart, JobStatus, SyncState as ShownState, SyncStateRow,
    WorkerEvent,
};
use crate::job_rows::{JobRows, Spared};
use crate::job_scheduler::{
    Admit, JobKind, JobScheduler, JobTicket, LaunchSpec, Selection, SyncKind, SyncOutcome,
    SyncState,
};
use crate::log::{Level, LogWriter};
use crate::repo_locks::{sync_owed_marker_exists, JobMarkers};

/// Why a job is waiting, for the line its log shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueReason {
    /// The library is paused by a sync conflict.
    Conflict,
    /// The library is syncing.
    Syncing,
    /// Another job holds its class (or a library-wide job holds the library).
    Scope,
    /// Every job slot is taken.
    Capacity,
}

pub fn queued_line(reason: QueueReason, label: &str) -> String {
    match reason {
        QueueReason::Conflict => {
            "Queued: waiting for the sync conflict in this library to be resolved.".to_string()
        }
        QueueReason::Syncing => "Queued: waiting for this library's sync to finish.".to_string(),
        QueueReason::Scope => format!("Queued: starts when {label} finishes."),
        QueueReason::Capacity => "Queued: starts when a running job finishes.".to_string(),
    }
}

pub fn queue_reason(sched: &JobScheduler, ticket: &JobTicket) -> QueueReason {
    let root = ticket.scope.root();
    if sched.is_conflicted(root) {
        QueueReason::Conflict
    } else if sched.is_held(root) {
        QueueReason::Syncing
    } else if sched.waits_for_scope(&ticket.id) {
        QueueReason::Scope
    } else {
        QueueReason::Capacity
    }
}

/// The `operation` the UI reads in `JobFinished`: Update jobs are `update`, study jobs `generate`.
pub fn operation_for(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Update => "update",
        JobKind::Study => "generate",
    }
}

/// The event that says `ticket` started, for the launcher to give to [`JobHub::emit`] once its
/// worker is running.
pub fn started_event(ticket: &JobTicket, course: Option<&str>) -> CoreEvent {
    CoreEvent::JobStarted(job_start(ticket, course))
}

fn job_start(ticket: &JobTicket, course: Option<&str>) -> JobStart {
    JobStart {
        job: JobId(ticket.id.clone()),
        root: PathBuf::from(ticket.scope.root()),
        course: course.map(str::to_string),
        kind: ticket.kind.as_str().to_string(),
        trigger: ticket.trigger.into(),
    }
}

fn shown_state(state: SyncState) -> ShownState {
    match state {
        SyncState::Idle => ShownState::Idle,
        SyncState::Queued => ShownState::Queued,
        SyncState::Syncing => ShownState::Syncing,
        SyncState::Conflict => ShownState::Conflict,
    }
}

/// Whether `root` has an open sync conflict session (`.arbor/sync-conflict.json`).
pub fn conflict_session_exists(root: &str) -> bool {
    Path::new(root)
        .join(".arbor")
        .join("sync-conflict.json")
        .is_file()
}

/// What a scheduler change lets the app do now: tickets to launch and syncs to run, both off the
/// hub's lock.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Next {
    pub launch: Vec<JobTicket>,
    pub syncs: Vec<(String, SyncKind)>,
}

impl Next {
    fn absorb(&mut self, other: Next) {
        self.launch.extend(other.launch);
        self.syncs.extend(other.syncs);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManualSync {
    /// The library is held and the sync may run now; end it with `sync_done`.
    Begun,
    /// Jobs run or wait in the library (or it is held): the sync runs when they end.
    Deferred { running: usize },
    /// The library is held for a sync conflict: Sync now would only be dropped when the conflict
    /// ends, so it is refused with a message that says what to do first.
    Refused(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The ticket was waiting: it is out of the queue and its launch payload is dropped.
    Dequeued(JobTicket),
    /// The ticket runs: the caller signals its worker, and the job ends through
    /// [`JobHub::complete_job`].
    Running(JobTicket),
    /// No such job waits or runs: it has ended, or is being ended, or never existed. Nothing
    /// was changed.
    Unknown,
}

struct HubInner {
    sched: JobScheduler,
    markers: JobMarkers,
    /// The last sync state sent per library.
    announced: HashMap<String, (SyncState, usize)>,
    /// Jobs whose end [`JobHub::complete_job`] has claimed and not finished: their row is being
    /// written, and their slot is still taken.
    ending: HashSet<String>,
    /// The class each job that has not ended works on, for the events about it.
    courses: HashMap<String, String>,
    /// The study jobs that have not ended (waiting or running), in the order they were submitted:
    /// what a follow-up looks at to start no second job of a class and skill.
    studies: Vec<StudyJob>,
}

/// A study job that has not ended.
struct StudyJob {
    id: String,
    root: String,
    course: String,
    skill: String,
}

/// The events not sent yet, and whether a thread is sending them.
#[derive(Default)]
struct Outbox {
    /// In the order of the changes that made them.
    queue: VecDeque<CoreEvent>,
    sending: bool,
}

pub struct JobHub {
    inner: Mutex<HubInner>,
    outbox: Mutex<Outbox>,
    sink: Arc<dyn EventSink>,
    log: Arc<LogWriter>,
    rows: JobRows,
}

impl JobHub {
    /// A hub that lets `cap` jobs run at once (the scheduler counts 0 as 1), sends its events to
    /// `sink`, logs to `log` and reads time from `clock`: the scheduler's idea of when this
    /// process started, and the times the rows carry.
    pub fn new(
        cap: usize,
        sink: Arc<dyn EventSink>,
        log: Arc<LogWriter>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let rows = JobRows::new(log.clone(), clock.clone());
        Self {
            inner: Mutex::new(HubInner {
                sched: JobScheduler::new(cap, clock.as_ref()),
                markers: JobMarkers::default(),
                announced: HashMap::new(),
                ending: HashSet::new(),
                courses: HashMap::new(),
                studies: Vec::new(),
            }),
            outbox: Mutex::new(Outbox::default()),
            sink,
            log,
            rows,
        }
    }

    /// The job rows of any library, with this hub's log and clock.
    pub fn rows(&self) -> &JobRows {
        &self.rows
    }

    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts an event in the outbox, behind every event queued before it. A change calls this
    /// while it holds the hub's lock, so the events of two changes stay in the order of the
    /// changes; [`JobHub::flush`] sends them once the hub is let go.
    fn queue(&self, event: CoreEvent) {
        self.lock_outbox().queue.push_back(event);
    }

    /// Sends an event about a job that the hub's own changes did not make: the launcher's
    /// `JobStarted` (see [`started_event`]) and the worker's `Progress` lines. It goes through the
    /// outbox like the hub's events, after every event queued before this call, so it can't
    /// overtake one that another thread has yet to send. It takes the outbox's lock and never the
    /// hub's, so a call that holds the hub for long does not hold up a worker's lines.
    pub fn emit(&self, event: CoreEvent) {
        let mut outbox = self.lock_outbox();
        outbox.queue.push_back(event);
        self.send(outbox);
    }

    /// Ends a change: lets the hub go, then sends what the change queued up, unless another
    /// thread is already sending.
    fn flush(&self, inner: MutexGuard<'_, HubInner>) {
        drop(inner);
        self.send(self.lock_outbox());
    }

    /// Sends the outbox, unless another thread is sending it: that thread finds the events
    /// queued and sends them. The thread that sends clears the flag in the same hold of the
    /// outbox's lock in which it finds the queue empty, so a thread that queues an event either
    /// sees the flag still set and leaves the event to the sender, which will find it, or sees it
    /// cleared and sends the event itself. A sink that panics loses its event, and the next one is
    /// sent.
    fn send<'a>(&'a self, mut outbox: MutexGuard<'a, Outbox>) {
        if outbox.sending {
            return;
        }
        outbox.sending = true;
        loop {
            let Some(event) = outbox.queue.pop_front() else {
                outbox.sending = false;
                return;
            };
            drop(outbox);
            if catch_unwind(AssertUnwindSafe(|| self.sink.send(event))).is_err() {
                self.log.log(
                    Level::Warn,
                    "jobs",
                    "an event sink panicked; the event it was sent is lost",
                );
            }
            outbox = self.lock_outbox();
        }
    }

    /// Read-only view of the scheduler, for queries. A closure that calls the hub back waits for
    /// ever on its own lock: copy what it needs out instead.
    ///
    /// A job whose end [`JobHub::complete_job`] is recording still shows as running here until
    /// the end is done, while [`JobHub::cancel`] already says `Unknown` for it. Whoever wants to
    /// cancel a job goes by `cancel`'s answer, not by what this shows.
    pub fn read<R>(&self, f: impl FnOnce(&JobScheduler) -> R) -> R {
        f(&self.lock().sched)
    }

    /// Keeps the jobs-running marker and the sync-state events in step with the scheduler. Runs
    /// after every change, under the lock, before anything is launched.
    fn settle(&self, inner: &mut HubInner) {
        let running_roots = inner.sched.running_roots();
        inner.markers.sync_to(&running_roots, &self.log);
        let mut roots = inner.sched.known_roots();
        roots.extend(inner.announced.keys().cloned());
        roots.sort();
        roots.dedup();
        for root in roots {
            let now = (
                inner.sched.sync_state(&root),
                inner.sched.running_in_library(&root),
            );
            let before = inner
                .announced
                .get(&root)
                .copied()
                .unwrap_or((SyncState::Idle, 0));
            if now == before {
                continue;
            }
            self.queue(CoreEvent::SyncState(SyncStateRow {
                root: PathBuf::from(&root),
                state: shown_state(now.0),
                running: now.1,
            }));
            if now == (SyncState::Idle, 0) {
                inner.announced.remove(&root);
            } else {
                inner.announced.insert(root, now);
            }
        }
    }

    /// The conflict session file is the hold signal. Holds every library that has one and is not
    /// held yet: the libraries the scheduler knows, and `also`. `skip` is a library whose own
    /// sync outcome or conflict resolution the caller is about to apply.
    ///
    /// A conflict that no scheduler sync reported (a grading or card commit synced and
    /// conflicted) is otherwise only noticed by a command that reads the file. This runs before
    /// anything that can start a waiting job, so a ticket is never released into a library with
    /// an open conflict. Returns whether a library was newly held.
    fn hold_open_conflicts(inner: &mut HubInner, also: Option<&str>, skip: Option<&str>) -> bool {
        let mut roots = inner.sched.known_roots();
        roots.extend(also.map(str::to_string));
        let mut held = false;
        for root in roots {
            if Some(root.as_str()) == skip
                || inner.sched.is_held(&root)
                || !conflict_session_exists(&root)
            {
                continue;
            }
            inner.sched.hold_for_conflict(&root);
            held = true;
        }
        held
    }

    /// The worker left a sync-owed marker while jobs ran. Once the library is idle that is a sync
    /// to run. Called after the jobs-running marker is gone: the worker writes sync-owed first
    /// and then looks at jobs-running, so one side always sees the other.
    fn read_sync_owed_marker(inner: &mut HubInner, root: &str) -> Next {
        if inner.sched.running_in_library(root) > 0
            || inner.sched.is_held(root)
            || !sync_owed_marker_exists(Path::new(root))
        {
            return Next::default();
        }
        inner.sched.mark_sync_owed(root, SyncKind::Commit);
        let ready = inner.sched.release_ready();
        Next {
            launch: ready.release,
            syncs: ready.syncs,
        }
    }

    /// Stores the launch payload and asks the scheduler to start or queue the job. A queued job
    /// announces itself with `JobQueued`.
    pub fn submit(&self, ticket: JobTicket, spec: LaunchSpec) -> Admit {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, Some(ticket.scope.root()), None);
        let course = spec.course().map(str::to_string);
        if let Some(course) = &course {
            inner.courses.insert(ticket.id.clone(), course.clone());
        }
        if let LaunchSpec::Study {
            root,
            course,
            skill,
            ..
        } = &spec
        {
            inner.studies.push(StudyJob {
                id: ticket.id.clone(),
                root: root.clone(),
                course: course.clone(),
                skill: skill.clone(),
            });
        }
        inner.sched.put_spec(&ticket.id, spec);
        let admit = inner.sched.submit(ticket.clone());
        if admit == Admit::Refused {
            inner.courses.remove(&ticket.id);
            inner.studies.retain(|study| study.id != ticket.id);
        }
        self.settle(&mut inner);
        if matches!(admit, Admit::Queued { .. }) {
            self.queue(CoreEvent::JobQueued(job_start(&ticket, course.as_deref())));
        }
        self.flush(inner);
        admit
    }

    /// The id of a study job of `skill` for the class `course` of `root` that waits or runs, a
    /// running one before a waiting one; `None` when there is none. A job whose end the hub has
    /// recorded is not one.
    pub fn live_study_job(&self, root: &str, course: &str, skill: &str) -> Option<String> {
        let inner = self.lock();
        let mine: Vec<&StudyJob> = inner
            .studies
            .iter()
            .filter(|study| {
                Path::new(&study.root) == Path::new(root)
                    && study.course == course
                    && study.skill == skill
            })
            .collect();
        mine.iter()
            .find(|study| inner.sched.running_ticket(&study.id).is_some())
            .or(mine.first())
            .map(|study| study.id.clone())
    }

    /// A folder-watch trigger for one class: adds its new files to the class's waiting watch job
    /// and returns true, or false when none waits (the caller queues a new one). See
    /// [`JobScheduler::merge_into_queued_watch_job`].
    pub fn merge_into_queued_watch_job(
        &self,
        root: &str,
        course: &str,
        files: &[Selection],
    ) -> bool {
        self.lock()
            .sched
            .merge_into_queued_watch_job(root, course, files)
    }

    pub fn take_spec(&self, id: &str) -> Option<LaunchSpec> {
        self.lock().sched.take_spec(id)
    }

    /// A running job (or a library-wide command) ended, whatever its status. Frees its slot,
    /// holds the library for its owed sync, and says what may start or sync now. An id that is
    /// not running ends no job and frees no slot; like every call that could start a job, this
    /// one still holds each library whose open sync conflict it is the first to see.
    pub fn finish(&self, id: &str) -> Next {
        let mut inner = self.lock();
        let next = self.finish_locked(&mut inner, id);
        self.flush(inner);
        next
    }

    fn finish_locked(&self, inner: &mut HubInner, id: &str) -> Next {
        Self::hold_open_conflicts(inner, None, None);
        let root = inner
            .sched
            .running_ticket(id)
            .map(|t| t.scope.root().to_string());
        let outcome = inner.sched.finish(id);
        if root.is_some() {
            inner.courses.remove(id);
            inner.studies.retain(|study| study.id != id);
        }
        let mut next = Next {
            launch: outcome.release,
            syncs: outcome.sync_now.into_iter().collect(),
        };
        let running_roots = inner.sched.running_roots();
        inner.markers.sync_to(&running_roots, &self.log);
        if let Some(root) = root {
            next.absorb(Self::read_sync_owed_marker(inner, &root));
        }
        self.settle(inner);
        next
    }

    /// The one place a started job ends, whatever way: its row, the exit line, the scheduler slot
    /// and `JobFinished`, in that order. `Some` says that this call ended the job, with what to
    /// launch or sync next; the caller starts it.
    ///
    /// The first call for a job does all of it. A second call for the same job, at the same time
    /// or later, writes nothing, sends nothing, frees no slot and returns `None`. A job that is
    /// not running (a queued one, one that ended, an unknown id) is the same. What belongs to a
    /// job's end and is the caller's to do (a notification, the job's temporary files) is done on
    /// `Some` only, so it happens once.
    ///
    /// `summary` is the error the row shows; the event carries it as text, and no summary is the
    /// empty text. The row takes this end whatever another Arbor wrote to it before. When the
    /// database is locked past its timeout the row is not written; that is logged and the end
    /// goes on, so the slot is never lost to a database error.
    pub fn complete_job(
        &self,
        ticket: &JobTicket,
        status: JobStatus,
        exit_code: i32,
        summary: Option<&str>,
        exit_line: Option<WorkerEvent>,
    ) -> Option<Next> {
        let root = ticket.scope.root();
        let course = {
            let mut inner = self.lock();
            if inner.sched.running_ticket(&ticket.id).is_none()
                || !inner.ending.insert(ticket.id.clone())
            {
                return None;
            }
            inner.courses.get(&ticket.id).cloned()
        };
        if let Err(error) =
            self.rows
                .finish(Path::new(root), &ticket.id, status, exit_code, summary)
        {
            self.log.log(
                Level::Warn,
                "jobs",
                &format!("could not record the end of job {}: {error}", ticket.id),
            );
        }
        let mut inner = self.lock();
        if let Some(line) = exit_line {
            self.queue(CoreEvent::Progress {
                job: Some(JobId(ticket.id.clone())),
                root: PathBuf::from(root),
                line,
            });
        }
        let next = self.finish_locked(&mut inner, &ticket.id);
        inner.ending.remove(&ticket.id);
        self.queue(finished_event(ticket, status, summary, course));
        self.flush(inner);
        Some(next)
    }

    /// A job of `root` committed: the library owes a sync when its last job ends.
    pub fn note_commit(&self, root: &str) {
        self.lock().sched.note_commit(root);
    }

    /// The sync `finish`, `release_ready` or a manual Sync now began has ended.
    pub fn sync_done(&self, root: &str, outcome: SyncOutcome) -> Next {
        let mut inner = self.lock();
        // The sync's own outcome decides its library; every other library is checked.
        Self::hold_open_conflicts(&mut inner, None, Some(root));
        let mut next = Next {
            launch: inner.sched.sync_done(root, outcome),
            syncs: Vec::new(),
        };
        let ready = inner.sched.release_ready();
        next.launch.extend(ready.release);
        next.syncs.extend(ready.syncs);
        self.settle(&mut inner);
        self.flush(inner);
        next
    }

    /// Sync now: holds an idle library for the sync, or defers it until the library's jobs end.
    /// A library with an open sync conflict refuses it (a conflict nobody has seen yet is read
    /// from its session file first).
    pub fn begin_manual_sync(&self, root: &str) -> ManualSync {
        let mut inner = self.lock();
        if Self::hold_open_conflicts(&mut inner, Some(root), None) {
            self.settle(&mut inner);
        }
        if inner.sched.is_conflicted(root) {
            self.flush(inner);
            return ManualSync::Refused(
                "This library has a sync conflict. Continue or Abort the sync first, then Sync now."
                    .to_string(),
            );
        }
        let begun = inner.sched.begin_sync(root, SyncKind::Manual);
        let running = inner.sched.running_in_library(root);
        self.settle(&mut inner);
        self.flush(inner);
        if begun {
            ManualSync::Begun
        } else {
            ManualSync::Deferred { running }
        }
    }

    /// Continue or Abort ended the conflict: releases the library.
    pub fn conflict_resolved(&self, root: &str) -> Next {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, None, Some(root));
        let mut next = Next {
            launch: inner.sched.conflict_resolved(root),
            syncs: Vec::new(),
        };
        let ready = inner.sched.release_ready();
        next.launch.extend(ready.release);
        next.syncs.extend(ready.syncs);
        self.settle(&mut inner);
        self.flush(inner);
        next
    }

    /// Any sync reported a conflict: pauses the library.
    pub fn hold_for_conflict(&self, root: &str) {
        let mut inner = self.lock();
        inner.sched.hold_for_conflict(root);
        self.settle(&mut inner);
        self.flush(inner);
    }

    /// The conflict session file is the hold signal: holds a library that has one and is not held
    /// already. A sync in flight is left to report its own outcome.
    pub fn refresh_conflict_hold(&self, root: &str) {
        if !conflict_session_exists(root) {
            return;
        }
        let mut inner = self.lock();
        if Self::hold_open_conflicts(&mut inner, Some(root), None) {
            self.settle(&mut inner);
        }
        self.flush(inner);
    }

    /// A worker call that runs in `root` returned. A grading or card commit syncs after it
    /// commits, and a conflict there reports on the worker's stderr, not in its result, so
    /// besides a result that carries the conflict (`reported_conflict`), the session file is
    /// read: the library is held either way, before the next job could start in it.
    pub fn note_worker_result(&self, root: &str, reported_conflict: bool) {
        if reported_conflict {
            self.hold_for_conflict(root);
        } else {
            self.refresh_conflict_hold(root);
        }
    }

    /// The sync state of every library in `roots`, plus any other library whose state is not idle
    /// or that has a job running (a library whose jobs only wait reads as idle and is left out;
    /// the UI treats a missing row as idle): what `SyncState` last said, asked for. The UI
    /// subscribes after app setup, so the event that held a library with an open conflict at
    /// startup is lost; this is how it learns the current state. A conflict session nobody has
    /// looked at yet is read first.
    pub fn sync_states(&self, roots: &[String]) -> Vec<SyncStateRow> {
        let mut inner = self.lock();
        let mut changed = false;
        for root in roots {
            changed |= Self::hold_open_conflicts(&mut inner, Some(root), None);
        }
        if changed {
            self.settle(&mut inner);
        }
        let row = |inner: &HubInner, root: &str| SyncStateRow {
            root: PathBuf::from(root),
            state: shown_state(inner.sched.sync_state(root)),
            running: inner.sched.running_in_library(root),
        };
        let mut rows: Vec<SyncStateRow> = Vec::new();
        for root in roots {
            if !rows.iter().any(|r| r.root == Path::new(root)) {
                rows.push(row(&inner, root));
            }
        }
        for root in inner.sched.known_roots() {
            if rows.iter().any(|r| r.root == Path::new(&root)) {
                continue;
            }
            let extra = row(&inner, &root);
            if extra.state != ShownState::Idle || extra.running > 0 {
                rows.push(extra);
            }
        }
        self.flush(inner);
        rows
    }

    /// Continue and Abort run only while the library is held for a conflict and none of its jobs
    /// still run.
    pub fn check_conflict_action(&self, root: &str) -> Result<(), ApiError> {
        let inner = self.lock();
        if !inner.sched.is_conflicted(root) {
            return Err(ApiError::busy(
                "This library has no sync conflict to resolve.",
            ));
        }
        let running = inner.sched.running_in_library(root);
        if running > 0 {
            return Err(ApiError::busy(format!(
                "{running} job(s) are still running in this library. Resolve the conflict when they finish."
            )));
        }
        Ok(())
    }

    /// Cancels a job by id: a waiting one leaves the queue, a running one is for the caller to
    /// signal. After a dequeue the scheduler catches up (`Next` of the same call). A job that has
    /// ended, or whose end another thread has claimed, is `Unknown` and nothing changes.
    ///
    /// While [`JobHub::complete_job`] writes a job's row the job is already `Unknown` here, though
    /// [`JobHub::read`] still shows it as running. Whoever wants to cancel goes by this answer:
    /// signal the worker on `Running` only, and do nothing on `Unknown`.
    pub fn cancel(&self, id: &str) -> (CancelOutcome, Next) {
        let mut inner = self.lock();
        if let Some(ticket) = inner.sched.cancel_queued(id) {
            Self::hold_open_conflicts(&mut inner, None, None);
            let ready = inner.sched.release_ready();
            self.settle(&mut inner);
            self.flush(inner);
            let next = Next {
                launch: ready.release,
                syncs: ready.syncs,
            };
            return (CancelOutcome::Dequeued(ticket), next);
        }
        let outcome = match inner.sched.running_ticket(id) {
            Some(ticket) if !inner.ending.contains(id) => CancelOutcome::Running(ticket),
            _ => CancelOutcome::Unknown,
        };
        (outcome, Next::default())
    }

    /// Cancels a waiting job completely: out of the queue, row `cancelled`, `JobFinished` sent
    /// with the empty summary (a job that never ran has none). `None` when the job is not
    /// waiting (it may have started a moment ago, or ended).
    pub fn cancel_queued_job(&self, id: &str) -> Option<Next> {
        let (outcome, next) = self.cancel(id);
        let CancelOutcome::Dequeued(ticket) = outcome else {
            return None;
        };
        self.end_queued_job(&ticket);
        Some(next)
    }

    /// A waiting job was cancelled: its row ends `cancelled` and the UI hears `JobFinished`.
    fn end_queued_job(&self, ticket: &JobTicket) {
        let root = ticket.scope.root();
        if let Err(error) =
            self.rows
                .finish(Path::new(root), &ticket.id, JobStatus::Cancelled, 0, None)
        {
            self.log.log(
                Level::Warn,
                "jobs",
                &format!("could not end cancelled job {}: {error}", ticket.id),
            );
        }
        let mut inner = self.lock();
        let course = inner.courses.remove(&ticket.id);
        inner.studies.retain(|study| study.id != ticket.id);
        self.queue(finished_event(ticket, JobStatus::Cancelled, None, course));
        self.flush(inner);
    }

    /// Every waiting job, in queue order.
    pub fn queued_tickets(&self) -> Vec<JobTicket> {
        self.read(|s| s.queued())
    }

    /// The cap changed (Settings): raising it may start jobs.
    pub fn set_cap(&self, cap: usize) -> Next {
        self.set_cap_to(|| Some(cap))
    }

    /// As [`JobHub::set_cap`], with the cap asked for once the hub is held, so that a caller that
    /// waited for the hub sets what is true when it gets it, and not what was true when it began
    /// to wait. `None` leaves everything as it is. `cap` must not call the hub.
    pub fn set_cap_to(&self, cap: impl FnOnce() -> Option<usize>) -> Next {
        let mut inner = self.lock();
        let Some(cap) = cap() else {
            return Next::default();
        };
        Self::hold_open_conflicts(&mut inner, None, None);
        let mut next = Next {
            launch: inner.sched.set_cap(cap),
            syncs: Vec::new(),
        };
        let ready = inner.sched.release_ready();
        next.launch.extend(ready.release);
        next.syncs.extend(ready.syncs);
        self.settle(&mut inner);
        self.flush(inner);
        next
    }

    /// First look at a library this session: removes a marker a crash left behind, holds the
    /// library if it has an open sync conflict, and runs the sync a UI commit left owed when
    /// Arbor quit before it could. The caller advances the returned `Next`.
    pub fn startup_library(&self, root: &str) -> Next {
        {
            let mut inner = self.lock();
            let running = inner.sched.running_in_library(root);
            inner.markers.crash_cleanup(root, running);
        }
        self.refresh_conflict_hold(root);
        let mut inner = self.lock();
        let next = Self::read_sync_owed_marker(&mut inner, root);
        self.settle(&mut inner);
        self.flush(inner);
        next
    }

    /// Ends the stale `running` and `queued` rows of a library, sparing every job this process
    /// owns. The first call for a library also removes a jobs-running marker a crash left.
    /// Returns how many rows it ended.
    ///
    /// The rows are looked for without the database's write lock, which is asked for only when a
    /// row is left to end, once for all of them (see [`JobRows::reconcile`]). When another
    /// connection holds it for longer than the busy timeout the answer is `Io` "database is
    /// locked", with nothing ended, and the hub, held until then, is free again: one wait of the
    /// busy timeout at most, whatever the number of rows. `NotFound` when the library folder is
    /// gone.
    pub fn reconcile_library(&self, root: &Path) -> Result<usize, ApiError> {
        self.reconcile_library_with(root, |spared| self.rows.reconcile(root, spared))
    }

    /// [`JobHub::reconcile_library`] with the database work given as `end_stale`, which gets the
    /// job ids to spare. The hub's lock is held from before the ids are read until `end_stale`
    /// returns, so a job cannot be admitted, started or ended in between: a job this process is
    /// starting is never mistaken for a stale one. `end_stale` must not call the hub.
    pub fn reconcile_library_with(
        &self,
        root: &Path,
        end_stale: impl FnOnce(&Spared<'_>) -> Result<usize, ApiError>,
    ) -> Result<usize, ApiError> {
        let mut inner = self.lock();
        let root_str = root.to_string_lossy().into_owned();
        let running = inner.sched.running_in_library(&root_str);
        inner.markers.crash_cleanup(&root_str, running);
        let running_ids = inner.sched.running_ids();
        let queued_ids: Vec<String> = inner.sched.queued().into_iter().map(|t| t.id).collect();
        end_stale(&Spared {
            running: &running_ids,
            queued: &queued_ids,
            app_started_at: inner.sched.app_started_at(),
        })
    }
}

/// `JobFinished` for `ticket`: no summary is the empty text.
fn finished_event(
    ticket: &JobTicket,
    status: JobStatus,
    summary: Option<&str>,
    course: Option<String>,
) -> CoreEvent {
    CoreEvent::JobFinished {
        job: JobId(ticket.id.clone()),
        status,
        summary: summary.unwrap_or_default().to_string(),
        operation: operation_for(ticket.kind).to_string(),
        root: PathBuf::from(ticket.scope.root()),
        course,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use crate::job_scheduler::JobScope;
    use crate::job_trigger::JobTrigger;

    struct Nobody;
    impl EventSink for Nobody {
        fn send(&self, _: CoreEvent) {}
    }

    /// The class of a job is kept for its events. Nothing outside sees one that is kept too
    /// long, but the app runs for weeks: a job that ended, or left the queue, leaves none.
    #[test]
    fn a_job_that_ended_or_left_the_queue_leaves_no_class_behind() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library").to_string_lossy().into_owned();
        std::fs::create_dir_all(&root).unwrap();
        let clock = Arc::new(FixedClock(chrono::DateTime::UNIX_EPOCH));
        let log = LogWriter::with_output(
            Err(std::io::Error::other("no log in these tests")),
            "the test log",
            Level::Debug,
            clock.clone(),
            Box::new(|_| {}),
        );
        let hub = JobHub::new(1, Arc::new(Nobody), log, clock);
        for (id, selected_at) in [("runs", 1), ("waits", 2)] {
            hub.submit(
                JobTicket {
                    id: id.to_string(),
                    scope: JobScope::Class {
                        root: root.clone(),
                        course: "A".to_string(),
                    },
                    selected_at,
                    kind: JobKind::Update,
                    trigger: JobTrigger::Manual,
                },
                LaunchSpec::Update {
                    root: root.clone(),
                    model: "m".to_string(),
                    provider: "claude".to_string(),
                    selections: Vec::new(),
                    courses: vec!["A".to_string()],
                    trigger: JobTrigger::Manual,
                },
            );
        }
        assert_eq!(hub.lock().courses.len(), 2);

        assert!(hub.cancel_queued_job("waits").is_some());
        assert_eq!(hub.lock().courses.len(), 1, "the cancelled job's class");
        hub.finish("runs");
        assert_eq!(hub.lock().courses.len(), 0, "the ended job's class");
    }

    /// The name a study job goes by is the text it was started with; a trailing separator is not a
    /// different library.
    #[test]
    fn a_study_job_is_found_by_the_library_whatever_the_trailing_separator() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library").to_string_lossy().into_owned();
        let clock = Arc::new(FixedClock(chrono::DateTime::UNIX_EPOCH));
        let log = LogWriter::with_output(
            Err(std::io::Error::other("no log in these tests")),
            "the test log",
            Level::Debug,
            clock.clone(),
            Box::new(|_| {}),
        );
        let hub = JobHub::new(1, Arc::new(Nobody), log, clock);
        let slashed = format!("{root}/");
        hub.submit(
            JobTicket {
                id: "study".to_string(),
                scope: JobScope::Class {
                    root: slashed.clone(),
                    course: "A".to_string(),
                },
                selected_at: 1,
                kind: JobKind::Study,
                trigger: JobTrigger::Manual,
            },
            LaunchSpec::Study {
                root: slashed,
                course: "A".to_string(),
                skill: "flashcards".to_string(),
                force: false,
                thorough: false,
                digests: Vec::new(),
                model: "m".to_string(),
                provider: "claude".to_string(),
                from_text_file: None,
            },
        );
        assert_eq!(
            hub.live_study_job(&root, "A", "flashcards").as_deref(),
            Some("study")
        );
        assert_eq!(hub.live_study_job(&root, "B", "flashcards"), None);
    }
}
