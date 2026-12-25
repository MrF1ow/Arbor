//! Pure job scheduler: decides which Update and study jobs may run, and when a library
//! must sync or stay paused. No app handle, no processes, no files except the temp file
//! a `LaunchSpec` owns. The job hub creates rows, calls this under a mutex, and launches
//! whatever it releases; the mutex is never held across a commit, a sync or a spawn.
//!
//! Rules:
//! - Two scopes conflict when they share a root and either is a `Library` or the courses are equal.
//! - A ticket starts when fewer than `cap` jobs run, its library is not held, no running job
//!   conflicts with it, and no earlier-queued ticket that conflicts with it is still waiting
//!   (first in, first out per scope, ordered by `selected_at`; a later ticket that conflicts
//!   with nothing waiting may start first).
//! - A library owes a sync after a commit (`note_commit`) or on request (`mark_sync_owed`).
//!   When the last running job of a library finishes, `finish` holds the library in that same
//!   call and returns the sync to run; the library's tickets wait until `sync_done`.
//! - A sync with no job to wait for (Sync now on an idle library) starts with `begin_sync`,
//!   which holds the library too. Every sync runs with its library held.
//! - A sync owed in a library that has gone idle (its only queued job was cancelled, or
//!   Sync now was pressed during another sync) is begun by `release_ready`.
//! - A sync conflict keeps the library held until `conflict_resolved`.
//! - A library-wide worker command (`JobScope::Command`: Replace, New lecture, the auto-names)
//!   starts at once when nothing runs or waits in its library and the library is not held (a
//!   sync running, or a sync conflict), and is `Refused` otherwise: it never queues. While it
//!   runs, every job of its library waits behind it, so no job starts between the check and the
//!   command. It takes no slot of the jobs-at-once cap and writes no jobs-running marker (see
//!   `running_roots`).

use crate::clock::Clock;
use crate::job_trigger::JobTrigger;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One file the user picked for an Update, with the page ranges to digest (`None` = all).
/// The api takes it as input and the plan file carries it to the worker; it lives here so the
/// scheduler's launch specs do not depend on the api.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub path: String,
    pub ranges: Option<Vec<[u32; 2]>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobScope {
    /// One class of a library. Update and study jobs take this scope.
    Class { root: String, course: String },
    /// A whole library: it conflicts with every class of it. `JobScheduler::is_active_for` asks
    /// with it whether anything at all touches a library, and a ticket of this scope waits for
    /// every class of its library and holds the later ones back. No job of the local worker
    /// takes it.
    Library { root: String },
    /// One library-wide worker command that commits to the library: Replace, New lecture or
    /// the auto-names. It conflicts with everything in its library, like `Library`, but it is
    /// not a queued job: see `JobScheduler::submit`.
    Command { root: String },
}

impl JobScope {
    pub fn root(&self) -> &str {
        match self {
            JobScope::Class { root, .. }
            | JobScope::Library { root }
            | JobScope::Command { root } => root,
        }
    }

    /// True for a library-wide worker command (`JobScope::Command`), which has no job row.
    pub fn is_command(&self) -> bool {
        matches!(self, JobScope::Command { .. })
    }

    /// Two scopes conflict when they share a root and either covers the whole library
    /// or both name the same class.
    pub fn conflicts_with(&self, other: &JobScope) -> bool {
        if self.root() != other.root() {
            return false;
        }
        match (self, other) {
            (JobScope::Class { course: a, .. }, JobScope::Class { course: b, .. }) => a == b,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Update,
    Study,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobTicket {
    pub id: String,
    pub scope: JobScope,
    /// When the user selected the work, in the same unit for every ticket; orders the queue.
    pub selected_at: u128,
    pub kind: JobKind,
    pub trigger: JobTrigger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Started,
    /// Waiting. `ahead` is its position in the queue: 0 is first in line.
    Queued {
        ahead: usize,
    },
    /// A library-wide command found its library busy: a job runs or waits in it, another command
    /// runs, or it is held (a sync running, or a sync conflict). It is not in the queue and has
    /// nothing to finish.
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncKind {
    /// The user pressed Sync now while jobs ran: runs the unconditional `sync`.
    Manual,
    /// A job committed, or a deferred commit left the sync-owed marker: `sync --if-enabled`.
    Commit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Ok,
    /// The sync failed but is only a warning; the library is released.
    Failed,
    /// The sync stopped on a conflict; the library stays held.
    Conflict,
}

/// What the UI shows for a library's sync (`arbor://sync-state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncState {
    Idle,
    /// The user pressed Sync now while jobs ran or waited: it starts when they end.
    Queued,
    Syncing,
    /// A sync stopped on a conflict: the library's jobs are paused.
    Conflict,
}

impl SyncState {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncState::Idle => "idle",
            SyncState::Queued => "queued",
            SyncState::Syncing => "syncing",
            SyncState::Conflict => "conflict",
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FinishOutcome {
    /// Tickets that may start now, in start order.
    pub release: Vec<JobTicket>,
    /// A library that is now held and must sync before its tickets run.
    pub sync_now: Option<(String, SyncKind)>,
}

/// What `release_ready` found: unlike `finish`, it can begin the owed sync of several
/// libraries at once.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReleaseOutcome {
    /// Tickets that may start now, in start order.
    pub release: Vec<JobTicket>,
    /// Libraries that are now held and must sync before their tickets run, in root order.
    pub syncs: Vec<(String, SyncKind)>,
}

/// Deletes its file when dropped. A queued study job's from-text temp file is owned by
/// its `LaunchSpec`, so cancelling the job or finishing it removes the file.
pub struct RemoveOnDrop(pub PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Everything needed to start a job after it waited in the queue. Lives in the scheduler
/// beside the ticket; not persisted (a queue left behind by a closed app is cancelled).
pub enum LaunchSpec {
    Update {
        root: String,
        model: String,
        provider: String,
        selections: Vec<Selection>,
        courses: Vec<String>,
        trigger: JobTrigger,
    },
    Study {
        root: String,
        course: String,
        skill: String,
        force: bool,
        /// The whole-class deck or quiz that covers every topic (`--thorough`).
        thorough: bool,
        digests: Vec<String>,
        /// Empty means the offline fake provider.
        model: String,
        provider: String,
        from_text_file: Option<RemoveOnDrop>,
    },
}

impl LaunchSpec {
    /// The class the job works on, for events and rows; `None` when it names none.
    pub fn course(&self) -> Option<&str> {
        match self {
            LaunchSpec::Update { courses, .. } => courses.first().map(String::as_str),
            LaunchSpec::Study { course, .. } => Some(course.as_str()),
        }
    }
}

/// The ticket and launch payload of a library-wide worker command (`JobScope::Command`), in the
/// form `JobHub::submit` takes. The payload is a placeholder the scheduler drops at once: the
/// caller runs the command itself and ends it with `JobHub::finish`. The ticket's `kind` and
/// `trigger` are the ones every ticket needs; nothing reads them for a command.
pub fn library_command(id: String, root: &str, selected_at: u128) -> (JobTicket, LaunchSpec) {
    let ticket = JobTicket {
        id,
        scope: JobScope::Command {
            root: root.to_string(),
        },
        selected_at,
        kind: JobKind::Update,
        trigger: JobTrigger::Manual,
    };
    let placeholder = LaunchSpec::Update {
        root: root.to_string(),
        model: String::new(),
        provider: String::new(),
        selections: Vec::new(),
        courses: Vec::new(),
        trigger: JobTrigger::Manual,
    };
    (ticket, placeholder)
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Update => "update",
            JobKind::Study => "study",
        }
    }
}

pub struct JobScheduler {
    cap: usize,
    running: Vec<JobTicket>,
    /// Sorted by `selected_at`, equal times in arrival order.
    queue: Vec<JobTicket>,
    /// Roots whose sync is in flight.
    syncing: HashSet<String>,
    /// Roots paused by a sync conflict.
    conflicted: HashSet<String>,
    sync_owed: HashMap<String, SyncKind>,
    specs: HashMap<String, LaunchSpec>,
    app_started_at: i64,
}

impl JobScheduler {
    /// `cap` is the number of jobs that may run at once. The clamp of the setting to 1 to 6 is
    /// the settings' (`normalize_settings`); this only keeps a cap of 0, which would stall every
    /// job, from being used, so it counts as 1. `clock` says when this process started.
    pub fn new(cap: usize, clock: &dyn Clock) -> Self {
        Self {
            cap: cap.max(1),
            running: Vec::new(),
            queue: Vec::new(),
            syncing: HashSet::new(),
            conflicted: HashSet::new(),
            sync_owed: HashMap::new(),
            specs: HashMap::new(),
            app_started_at: clock.now().timestamp(),
        }
    }

    /// Start the ticket now if the rules allow it, else queue it by `selected_at`.
    /// It never starts ahead of an earlier ticket that could start itself (a cancel freed
    /// it and `release_ready` has not run yet): it queues behind it, so first in, first
    /// out holds even when the caller forgets `release_ready`.
    ///
    /// A `JobScope::Command` ticket never queues: it starts when no job runs or waits in its
    /// library and the library is not held (`is_held`: a sync running, or a sync conflict), and
    /// is `Refused` otherwise. A hold is busy like a job is. A sync conflict: Replace and the
    /// auto-names rewrite `arbor-course.json`, the file a conflict usually names, and Continue
    /// would write back the bytes it captured before the command ran. A sync that is only
    /// running: it holds no repo lock until its worker reaches it, so a command admitted in
    /// that window finds the lock free, runs and commits first, and the sync's conflict then
    /// holds a library the command already changed. It has no launch payload, so the one the
    /// caller stored for it is dropped either way. End it with `finish`.
    pub fn submit(&mut self, t: JobTicket) -> Admit {
        if t.scope.is_command() {
            self.specs.remove(&t.id);
            if self.is_active_for(t.scope.root(), None) || self.is_held(t.scope.root()) {
                return Admit::Refused;
            }
            self.running.push(t);
            return Admit::Started;
        }
        let position = self
            .queue
            .partition_point(|q| q.selected_at <= t.selected_at);
        let ahead = &self.queue[..position];
        let overtakes = ahead
            .iter()
            .enumerate()
            .any(|(i, earlier)| self.can_start(earlier, &ahead[..i]));
        if !overtakes && self.can_start(&t, ahead) {
            self.running.push(t);
            return Admit::Started;
        }
        self.queue.insert(position, t);
        Admit::Queued { ahead: position }
    }

    /// A job in `root` committed: the library owes a sync when its last job ends.
    pub fn note_commit(&mut self, root: &str) {
        self.owe(root, SyncKind::Commit);
    }

    /// The library owes a sync for another reason: the user pressed Sync now while its
    /// jobs ran (`Manual`), or a deferred commit left the sync-owed marker (`Commit`).
    /// `Manual` wins when both are owed.
    ///
    /// This only records the debt: it holds nothing and starts nothing. On a library with
    /// running jobs the sync begins at its last `finish`. On an idle library nothing begins
    /// it until `release_ready` runs, so a caller that marks a sync owed after the
    /// library's last `finish` (e.g. on reading the sync-owed marker) must call
    /// `release_ready` next, or use `begin_sync` for an immediate sync instead.
    pub fn mark_sync_owed(&mut self, root: &str, kind: SyncKind) {
        self.owe(root, kind);
    }

    /// A running job ended. Frees its slot, holds the library and returns its owed sync
    /// when it was the library's last running job (the hold is decided here, in the same
    /// call, so no ticket in that library starts before `sync_done`), and releases every
    /// ticket that can now start. A ticket that is not running changes nothing.
    pub fn finish(&mut self, id: &str) -> FinishOutcome {
        let Some(index) = self.running.iter().position(|t| t.id == id) else {
            return FinishOutcome::default();
        };
        self.specs.remove(id);
        let done = self.running.remove(index);
        let sync_now = self.begin_owed_sync(done.scope.root());
        FinishOutcome {
            release: self.promote(),
            sync_now,
        }
    }

    /// The sync `finish` returned has ended. `Ok` and `Failed` clear the hold (a failure is
    /// a warning, never a reason to hold jobs); `Conflict` keeps the library held until
    /// `conflict_resolved`. Returns the tickets that may start now.
    ///
    /// The owed sync was taken when the sync began, so only a sync marked owed while it ran
    /// (a Sync now pressed during it) is left, and it still runs. When no ticket starts for
    /// it, the library is idle: `release_ready` begins that sync.
    pub fn sync_done(&mut self, root: &str, outcome: SyncOutcome) -> Vec<JobTicket> {
        self.syncing.remove(root);
        if outcome == SyncOutcome::Conflict {
            self.conflicted.insert(root.to_string());
        }
        self.promote()
    }

    /// The conflict ended (Continue succeeded, or the user aborted): release the library.
    /// Continue pushes everything and Abort keeps local commits for the next sync, so no
    /// sync stays owed.
    pub fn conflict_resolved(&mut self, root: &str) -> Vec<JobTicket> {
        self.conflicted.remove(root);
        self.sync_owed.remove(root);
        self.promote()
    }

    /// Pause the library for a sync conflict: at app start for a library that has a
    /// conflict session, and whenever any sync reports one.
    pub fn hold_for_conflict(&mut self, root: &str) {
        self.conflicted.insert(root.to_string());
    }

    /// True while no ticket of the library may start: its sync is running or it has a conflict.
    pub fn is_held(&self, root: &str) -> bool {
        self.syncing.contains(root) || self.conflicted.contains(root)
    }

    /// True while the library is paused by a sync conflict (not by a sync that is running).
    pub fn is_conflicted(&self, root: &str) -> bool {
        self.conflicted.contains(root)
    }

    /// The sync state the UI shows. Only a sync the user asked for reads `Queued`: a job's
    /// own commit owes a sync that may turn out to be a no-op (sync after commit is off).
    pub fn sync_state(&self, root: &str) -> SyncState {
        if self.conflicted.contains(root) {
            SyncState::Conflict
        } else if self.syncing.contains(root) {
            SyncState::Syncing
        } else if self.sync_owed.get(root) == Some(&SyncKind::Manual) {
            SyncState::Queued
        } else {
            SyncState::Idle
        }
    }

    /// Take a waiting ticket out of the queue and drop its launch spec (deleting a study
    /// job's from-text file). Running tickets and unknown ids return `None`. Dropping a
    /// queued `Library` ticket can free tickets queued behind it: call `release_ready`.
    pub fn cancel_queued(&mut self, id: &str) -> Option<JobTicket> {
        let index = self.queue.iter().position(|t| t.id == id)?;
        self.specs.remove(id);
        Some(self.queue.remove(index))
    }

    /// Catch up after `cancel_queued` (or any other call that frees a slot or a library
    /// without returning tickets): begin the owed sync of every library that is idle and
    /// not held, then start whatever can start. The held libraries start nothing until
    /// their `sync_done`. Also begins a sync marked owed while another sync ran, once that
    /// sync's `sync_done` left the library idle. Each sync is handed out once.
    pub fn release_ready(&mut self) -> ReleaseOutcome {
        let mut roots: Vec<String> = self.sync_owed.keys().cloned().collect();
        roots.sort();
        let syncs = roots
            .iter()
            .filter_map(|root| self.begin_owed_sync(root))
            .collect();
        ReleaseOutcome {
            release: self.promote(),
            syncs,
        }
    }

    /// Sync now: hold `root` for a sync that starts at once and return true, when it has no
    /// running or queued job and is not already held. Otherwise there is nothing to start
    /// yet: the sync is marked owed and false is returned (it runs from `finish` when the
    /// last job ends, or from `release_ready`). End the sync with `sync_done`.
    ///
    /// The sync that begins also takes the owed sync it covers: a `Manual` sync covers
    /// any owed sync, a `Commit` sync only an owed `Commit` one.
    pub fn begin_sync(&mut self, root: &str, kind: SyncKind) -> bool {
        if self.is_active_for(root, None) || self.is_held(root) {
            self.owe(root, kind);
            return false;
        }
        let covered = self
            .sync_owed
            .get(root)
            .is_some_and(|owed| kind == SyncKind::Manual || *owed == SyncKind::Commit);
        if covered {
            self.sync_owed.remove(root);
        }
        self.syncing.insert(root.to_string());
        true
    }

    /// Change the cap for jobs started from now on; running jobs are never stopped.
    /// Raising it returns the tickets that may start. A cap below 1 counts as 1.
    pub fn set_cap(&mut self, cap: usize) -> Vec<JobTicket> {
        self.cap = cap.max(1);
        self.promote()
    }

    /// Keep the payload for `id` until the launcher takes it. Put it before `submit`.
    pub fn put_spec(&mut self, id: &str, spec: LaunchSpec) {
        self.specs.insert(id.to_string(), spec);
    }

    /// Hand the launch payload to the launcher; it can only be taken once.
    pub fn take_spec(&mut self, id: &str) -> Option<LaunchSpec> {
        self.specs.remove(id)
    }

    pub fn running_in_library(&self, root: &str) -> usize {
        self.running
            .iter()
            .filter(|t| t.scope.root() == root)
            .count()
    }

    /// True when a running or queued job covers this class (`course: Some`) or touches
    /// the library at all (`None`).
    pub fn is_active_for(&self, root: &str, course: Option<&str>) -> bool {
        let probe = match course {
            Some(course) => JobScope::Class {
                root: root.to_string(),
                course: course.to_string(),
            },
            None => JobScope::Library {
                root: root.to_string(),
            },
        };
        self.running
            .iter()
            .chain(self.queue.iter())
            .any(|t| t.scope.conflicts_with(&probe))
    }

    /// How many library-wide commands run now, in any library. They are not jobs, so
    /// `running_ids` leaves them out; whatever must not interrupt one (the in-app updater's
    /// restart) asks this.
    pub fn commands_running(&self) -> usize {
        self.running.iter().filter(|t| t.scope.is_command()).count()
    }

    /// True when a library-wide command (Replace, New lecture, the auto-names) runs in `root`.
    /// Every job of that library waits for it, whatever its class.
    pub fn command_running_in(&self, root: &str) -> bool {
        self.running
            .iter()
            .any(|t| t.scope.is_command() && t.scope.root() == root)
    }

    /// Ids of running jobs, in the order they started. A library-wide command is not a job:
    /// it has no row to reconcile and nothing to cancel.
    pub fn running_ids(&self) -> Vec<String> {
        self.running
            .iter()
            .filter(|t| !t.scope.is_command())
            .map(|t| t.id.clone())
            .collect()
    }

    /// Every library the scheduler has something to say about: a job running or waiting, a
    /// sync owed, running or conflicted. In root order.
    pub fn known_roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = self
            .running
            .iter()
            .chain(self.queue.iter())
            .map(|t| t.scope.root().to_string())
            .chain(self.syncing.iter().cloned())
            .chain(self.conflicted.iter().cloned())
            .chain(self.sync_owed.keys().cloned())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    /// Libraries that have at least one running job, each once, in root order. A library-wide
    /// command is not a job here: this list decides where the jobs-running marker is written,
    /// and the worker's own `apply-auto-names` and `rename-lecture` read that marker as "a job
    /// runs" and do nothing. The command serialises with a sync by the repo lock instead.
    pub fn running_roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = self
            .running
            .iter()
            .filter(|t| !t.scope.is_command())
            .map(|t| t.scope.root().to_string())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    /// The running ticket with this id, if it runs.
    pub fn running_ticket(&self, id: &str) -> Option<JobTicket> {
        self.running.iter().find(|t| t.id == id).cloned()
    }

    /// True when a waiting ticket is held back by another job in its scope: a running job
    /// that conflicts with it, or an earlier waiting one. False when only the cap, a sync or
    /// a conflict holds it.
    pub fn waits_for_scope(&self, id: &str) -> bool {
        let Some(index) = self.queue.iter().position(|t| t.id == id) else {
            return false;
        };
        let ticket = &self.queue[index];
        self.running
            .iter()
            .chain(self.queue[..index].iter())
            .any(|other| other.scope.conflicts_with(&ticket.scope))
    }

    /// Waiting tickets, first in line first.
    pub fn queued(&self) -> Vec<JobTicket> {
        self.queue.clone()
    }

    /// The class a waiting ticket works on: the class its launch spec names (a ticket of
    /// whole-library scope still digests one class), else its own class scope. A ticket that
    /// names none returns `None`.
    fn class_of<'a>(&'a self, t: &'a JobTicket) -> Option<&'a str> {
        match self.specs.get(&t.id).and_then(LaunchSpec::course) {
            Some(course) => Some(course),
            None => match &t.scope {
                JobScope::Class { course, .. } => Some(course.as_str()),
                JobScope::Library { .. } | JobScope::Command { .. } => None,
            },
        }
    }

    /// The waiting watch job that works on this class, if any.
    fn queued_watch_job_of(&self, root: &str, course: &str) -> Option<usize> {
        self.queue.iter().position(|t| {
            t.trigger == JobTrigger::Watch
                && t.scope.root() == root
                && self.class_of(t) == Some(course)
        })
    }

    /// Folder-watch dedupe: add the new files of a class to its waiting watch job and return
    /// true, or return false when none waits, so the caller makes one. Files already in the job
    /// are not added twice. A manual job's files never change.
    pub fn merge_into_queued_watch_job(
        &mut self,
        root: &str,
        course: &str,
        files: &[Selection],
    ) -> bool {
        let Some(index) = self.queued_watch_job_of(root, course) else {
            return false;
        };
        let id = self.queue[index].id.clone();
        if let Some(LaunchSpec::Update { selections, .. }) = self.specs.get_mut(&id) {
            for file in files {
                if !selections.iter().any(|held| held.path == file.path) {
                    selections.push(file.clone());
                }
            }
        }
        true
    }

    /// When this app process started, in epoch seconds by the clock the scheduler was made
    /// with. Rows `running` or `queued` from before it belong to a process that is gone.
    pub fn app_started_at(&self) -> i64 {
        self.app_started_at
    }

    fn owe(&mut self, root: &str, kind: SyncKind) {
        let owed = self.sync_owed.entry(root.to_string()).or_insert(kind);
        if kind == SyncKind::Manual {
            *owed = SyncKind::Manual;
        }
    }

    /// Hold `root` for its owed sync when no job runs there and nothing else holds it.
    fn begin_owed_sync(&mut self, root: &str) -> Option<(String, SyncKind)> {
        if self.running_in_library(root) > 0 || self.is_held(root) {
            return None;
        }
        let kind = self.sync_owed.remove(root)?;
        self.syncing.insert(root.to_string());
        Some((root.to_string(), kind))
    }

    /// `earlier_waiting` are the queued tickets ahead of `t`.
    fn can_start(&self, t: &JobTicket, earlier_waiting: &[JobTicket]) -> bool {
        // A running library-wide command takes no slot: it is not one of the jobs the cap limits.
        self.running
            .iter()
            .filter(|r| !r.scope.is_command())
            .count()
            < self.cap
            && !self.is_held(t.scope.root())
            && !self
                .running
                .iter()
                .any(|r| r.scope.conflicts_with(&t.scope))
            && !earlier_waiting
                .iter()
                .any(|w| w.scope.conflicts_with(&t.scope))
    }

    /// Move every queued ticket that can start into `running`, in queue order, and return them.
    fn promote(&mut self) -> Vec<JobTicket> {
        let queue = std::mem::take(&mut self.queue);
        let mut waiting = Vec::with_capacity(queue.len());
        let mut started = Vec::new();
        for t in queue {
            if self.can_start(&t, &waiting) {
                self.running.push(t.clone());
                started.push(t);
            } else {
                waiting.push(t);
            }
        }
        self.queue = waiting;
        started
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{FixedClock, SystemClock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn cls(root: &str, course: &str) -> JobScope {
        JobScope::Class {
            root: root.into(),
            course: course.into(),
        }
    }

    fn lib(root: &str) -> JobScope {
        JobScope::Library { root: root.into() }
    }

    fn tk(id: &str, scope: JobScope, selected_at: u128) -> JobTicket {
        JobTicket {
            id: id.into(),
            scope,
            selected_at,
            kind: JobKind::Update,
            trigger: JobTrigger::Manual,
        }
    }

    fn watch(id: &str, scope: JobScope, selected_at: u128) -> JobTicket {
        JobTicket {
            trigger: JobTrigger::Watch,
            ..tk(id, scope, selected_at)
        }
    }

    fn ids(tickets: &[JobTicket]) -> Vec<&str> {
        tickets.iter().map(|t| t.id.as_str()).collect()
    }

    fn queued_ids(s: &JobScheduler) -> Vec<String> {
        s.queued().into_iter().map(|t| t.id).collect()
    }

    /// A from-text file in a folder of its own; the folder goes with the returned guard.
    fn temp_file(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{name}.txt"));
        std::fs::write(&path, "from text").unwrap();
        (dir, path)
    }

    fn study_spec(root: &str, course: &str, from_text: Option<PathBuf>) -> LaunchSpec {
        LaunchSpec::Study {
            root: root.into(),
            course: course.into(),
            skill: "flashcards".into(),
            force: false,
            thorough: false,
            digests: vec![],
            model: "m".into(),
            provider: "claude".into(),
            from_text_file: from_text.map(RemoveOnDrop),
        }
    }

    #[test]
    fn job_scheduler_different_classes_in_one_library_start_together() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("a", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(s.submit(tk("b", cls("/k", "B"), 2)), Admit::Started);
        assert_eq!(s.running_ids(), vec!["a", "b"]);
        assert_eq!(s.running_in_library("/k"), 2);
        assert!(s.queued().is_empty());
    }

    #[test]
    fn job_scheduler_different_libraries_start_together_even_with_the_same_class_name() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("a", cls("/k", "Bio"), 1)), Admit::Started);
        assert_eq!(s.submit(tk("b", cls("/other", "Bio"), 2)), Admit::Started);
        assert_eq!(s.running_in_library("/k"), 1);
        assert_eq!(s.running_in_library("/other"), 1);
    }

    #[test]
    fn job_scheduler_same_class_queues_behind_the_running_job_and_starts_on_finish() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("a1", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(
            s.submit(tk("a2", cls("/k", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(
            s.submit(tk("a3", cls("/k", "A"), 3)),
            Admit::Queued { ahead: 1 }
        );

        let out = s.finish("a1");
        assert_eq!(ids(&out.release), vec!["a2"]);
        assert_eq!(out.sync_now, None);
        assert_eq!(s.running_ids(), vec!["a2"]);
        assert_eq!(queued_ids(&s), vec!["a3"]);

        assert_eq!(ids(&s.finish("a2").release), vec!["a3"]);
        assert_eq!(ids(&s.finish("a3").release), Vec::<&str>::new());
        assert!(s.running_ids().is_empty() && s.queued().is_empty());
    }

    #[test]
    fn job_scheduler_same_class_waits_in_selected_at_order_not_submit_order() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("a0", cls("/k", "A"), 10)), Admit::Started);
        assert_eq!(
            s.submit(tk("late", cls("/k", "A"), 30)),
            Admit::Queued { ahead: 0 }
        );
        // Selected earlier than "late", submitted after it: goes in front.
        assert_eq!(
            s.submit(tk("early", cls("/k", "A"), 20)),
            Admit::Queued { ahead: 0 }
        );
        // Same selection time as "early": arrival order breaks the tie.
        assert_eq!(
            s.submit(tk("tie", cls("/k", "A"), 20)),
            Admit::Queued { ahead: 1 }
        );
        assert_eq!(queued_ids(&s), vec!["early", "tie", "late"]);

        assert_eq!(ids(&s.finish("a0").release), vec!["early"]);
        assert_eq!(ids(&s.finish("early").release), vec!["tie"]);
        assert_eq!(ids(&s.finish("tie").release), vec!["late"]);
    }

    #[test]
    fn job_scheduler_cap_holds_and_finish_releases_in_selection_order() {
        let mut s = JobScheduler::new(2, &SystemClock);
        assert_eq!(s.submit(tk("a", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(s.submit(tk("b", cls("/k", "B"), 2)), Admit::Started);
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(
            s.submit(tk("d", cls("/other", "D"), 4)),
            Admit::Queued { ahead: 1 }
        );
        assert_eq!(s.running_ids().len(), 2);

        // One slot frees: only the first waiting ticket takes it.
        assert_eq!(ids(&s.finish("b").release), vec!["c"]);
        assert_eq!(s.running_ids().len(), 2);
        assert_eq!(ids(&s.finish("a").release), vec!["d"]);
    }

    #[test]
    fn job_scheduler_a_ticket_waiting_on_the_cap_keeps_its_place_in_its_class_line() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "B"), 2));
        assert_eq!(
            s.submit(tk("c1", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(
            s.submit(tk("c2", cls("/k", "C"), 4)),
            Admit::Queued { ahead: 1 }
        );

        assert_eq!(ids(&s.finish("a").release), vec!["c1"]);
        // c2 conflicts with the now running c1, so it waits even with a slot free.
        assert_eq!(ids(&s.finish("b").release), Vec::<&str>::new());
        assert_eq!(queued_ids(&s), vec!["c2"]);
        assert_eq!(ids(&s.finish("c1").release), vec!["c2"]);
    }

    #[test]
    fn job_scheduler_a_later_ticket_that_conflicts_with_nothing_waiting_starts_first() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("a1", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(
            s.submit(tk("a2", cls("/k", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(s.submit(tk("b", cls("/k", "B"), 3)), Admit::Started);
        assert_eq!(s.running_ids(), vec!["a1", "b"]);
        assert_eq!(queued_ids(&s), vec!["a2"]);
    }

    #[test]
    fn job_scheduler_library_scope_waits_for_the_running_classes_and_holds_back_later_ones() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "B"), 2));
        assert_eq!(
            s.submit(tk("all", lib("/k"), 3)),
            Admit::Queued { ahead: 0 }
        );
        // Selected after the library job, so it waits its turn behind it.
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 4)),
            Admit::Queued { ahead: 1 }
        );
        // Another library is not affected.
        assert_eq!(s.submit(tk("y", cls("/y", "A"), 5)), Admit::Started);

        assert_eq!(ids(&s.finish("a").release), Vec::<&str>::new());
        assert_eq!(ids(&s.finish("b").release), vec!["all"]);
        assert_eq!(queued_ids(&s), vec!["c"]);
        assert_eq!(ids(&s.finish("all").release), vec!["c"]);
    }

    #[test]
    fn job_scheduler_a_running_library_ticket_blocks_every_class_in_its_library() {
        let mut s = JobScheduler::new(5, &SystemClock);
        assert_eq!(s.submit(tk("all", lib("/k"), 1)), Admit::Started);
        assert_eq!(
            s.submit(tk("a", cls("/k", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(s.submit(tk("other-lib", lib("/y"), 3)), Admit::Started);
        assert_eq!(
            s.submit(tk("all2", lib("/k"), 4)),
            Admit::Queued { ahead: 1 }
        );
        assert_eq!(ids(&s.finish("all").release), vec!["a"]);
        assert_eq!(queued_ids(&s), vec!["all2"]);
    }

    #[test]
    fn job_scheduler_cancelling_a_queued_library_ticket_frees_the_class_ticket_behind_it() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("all", lib("/k"), 2));
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 1 }
        );

        assert_eq!(
            s.cancel_queued("all").map(|t| t.id),
            Some("all".to_string())
        );
        assert_eq!(ids(&s.release_ready().release), vec!["c"]);
        assert_eq!(s.running_ids(), vec!["a", "c"]);
        assert_eq!(s.release_ready(), ReleaseOutcome::default());
    }

    #[test]
    fn job_scheduler_note_commit_then_the_last_finish_returns_sync_now_and_holds_the_library() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("y", cls("/y", "Y"), 2));
        // Waiting for the cap (z) and for the held library (a2).
        s.submit(tk("z", cls("/y", "Z"), 3));
        s.submit(tk("a2", cls("/k", "A"), 4));
        s.note_commit("/k");

        let out = s.finish("a");

        assert_eq!(out.sync_now, Some(("/k".to_string(), SyncKind::Commit)));
        assert!(s.is_held("/k"));
        // The other library still gets the free slot; the held one gets nothing.
        assert_eq!(ids(&out.release), vec!["z"]);
        assert_eq!(queued_ids(&s), vec!["a2"]);
    }

    #[test]
    fn job_scheduler_the_sync_waits_until_every_running_job_of_the_library_finished() {
        let mut s = JobScheduler::new(3, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "B"), 2));
        s.submit(tk("a2", cls("/k", "A"), 3));
        s.note_commit("/k");

        let first = s.finish("a");
        assert_eq!(first.sync_now, None);
        assert!(!s.is_held("/k"));
        assert_eq!(ids(&first.release), vec!["a2"]);

        assert_eq!(s.finish("b").sync_now, None, "a2 still runs");
        let last = s.finish("a2");
        assert_eq!(last.sync_now, Some(("/k".to_string(), SyncKind::Commit)));
    }

    #[test]
    fn job_scheduler_no_owed_sync_means_no_hold_and_no_sync() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("a2", cls("/k", "A"), 2));
        let out = s.finish("a");
        assert_eq!(out.sync_now, None);
        assert!(!s.is_held("/k"));
        assert_eq!(ids(&out.release), vec!["a2"]);
    }

    #[test]
    fn job_scheduler_a_sync_owed_only_in_another_library_does_not_hold_this_one() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/y");
        assert_eq!(s.finish("a").sync_now, None);
        assert!(!s.is_held("/k") && !s.is_held("/y"));
    }

    #[test]
    fn job_scheduler_the_sync_owed_marker_alone_makes_the_last_finish_sync_with_the_commit_kind() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.mark_sync_owed("/k", SyncKind::Commit);
        assert_eq!(
            s.finish("a").sync_now,
            Some(("/k".to_string(), SyncKind::Commit))
        );
    }

    #[test]
    fn job_scheduler_manual_wins_over_commit_whichever_is_owed_first() {
        for manual_first in [true, false] {
            let mut s = JobScheduler::new(2, &SystemClock);
            s.submit(tk("a", cls("/k", "A"), 1));
            if manual_first {
                s.mark_sync_owed("/k", SyncKind::Manual);
                s.note_commit("/k");
                s.mark_sync_owed("/k", SyncKind::Commit);
            } else {
                s.note_commit("/k");
                s.mark_sync_owed("/k", SyncKind::Commit);
                s.mark_sync_owed("/k", SyncKind::Manual);
            }
            assert_eq!(
                s.finish("a").sync_now,
                Some(("/k".to_string(), SyncKind::Manual)),
                "manual_first={manual_first}"
            );
        }
    }

    #[test]
    fn job_scheduler_submit_while_held_queues_but_other_libraries_start() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/k");
        assert!(s.finish("a").sync_now.is_some());

        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 1 }
        );
        assert_eq!(s.submit(tk("y", cls("/y", "A"), 4)), Admit::Started);
        assert_eq!(queued_ids(&s), vec!["b", "c"]);
    }

    #[test]
    fn job_scheduler_sync_done_ok_releases_the_library_in_selection_order() {
        for outcome in [SyncOutcome::Ok, SyncOutcome::Failed] {
            let mut s = JobScheduler::new(5, &SystemClock);
            s.submit(tk("a", cls("/k", "A"), 1));
            s.note_commit("/k");
            s.finish("a");
            s.submit(tk("c", cls("/k", "C"), 3));
            s.submit(tk("b", cls("/k", "B"), 2));
            assert!(s.running_ids().is_empty());

            let released = s.sync_done("/k", outcome);

            assert_eq!(ids(&released), vec!["b", "c"], "{outcome:?}");
            assert!(!s.is_held("/k"));
            // The owed sync was cleared: finishing again does not sync.
            s.finish("b");
            assert_eq!(s.finish("c").sync_now, None, "{outcome:?}");
        }
    }

    #[test]
    fn job_scheduler_sync_done_conflict_keeps_the_library_held_until_conflict_resolved() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/k");
        s.finish("a");
        s.submit(tk("b", cls("/k", "B"), 2));

        assert!(s.sync_done("/k", SyncOutcome::Conflict).is_empty());
        assert!(s.is_held("/k"));
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 1 }
        );
        assert_eq!(s.submit(tk("y", cls("/y", "A"), 4)), Admit::Started);

        let released = s.conflict_resolved("/k");

        assert_eq!(ids(&released), vec!["b", "c"]);
        assert!(!s.is_held("/k"));
        // Continue pushed everything that was owed.
        s.finish("b");
        assert_eq!(s.finish("c").sync_now, None);
    }

    #[test]
    fn job_scheduler_hold_for_conflict_pauses_the_library_until_resolved() {
        let mut s = JobScheduler::new(5, &SystemClock);
        // A library found mid-conflict at app start, before any job.
        s.hold_for_conflict("/k");
        assert!(s.is_held("/k"));
        assert!(!s.is_held("/y"));

        assert_eq!(
            s.submit(tk("a", cls("/k", "A"), 1)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(s.submit(tk("y", cls("/y", "A"), 2)), Admit::Started);

        assert_eq!(ids(&s.conflict_resolved("/k")), vec!["a"]);
        assert!(!s.is_held("/k"));
        assert_eq!(s.running_ids(), vec!["y", "a"]);
    }

    #[test]
    fn job_scheduler_a_conflict_while_a_job_runs_pauses_new_starts_and_skips_the_owed_sync() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/k");
        s.hold_for_conflict("/k");
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );

        let out = s.finish("a");

        assert_eq!(
            out.sync_now, None,
            "a conflicted library is not synced again"
        );
        assert!(out.release.is_empty());
        assert!(s.is_held("/k"));
        assert_eq!(ids(&s.conflict_resolved("/k")), vec!["b"]);
        s.note_commit("/k");
        assert_eq!(
            s.finish("b").sync_now,
            Some(("/k".to_string(), SyncKind::Commit)),
            "a commit after the conflict is owed again"
        );
    }

    #[test]
    fn job_scheduler_cancel_queued_removes_the_ticket_and_drops_its_launch_spec() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        let (_dir, path) = temp_file("cancel-queued");
        s.put_spec("b", study_spec("/k", "B", Some(path.clone())));
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert!(path.exists(), "the file lives while the job waits");

        let cancelled = s.cancel_queued("b");

        assert_eq!(cancelled.map(|t| t.id), Some("b".to_string()));
        assert!(
            !path.exists(),
            "dropping the spec deletes the from-text file"
        );
        assert!(s.take_spec("b").is_none());
        assert!(s.queued().is_empty());
        // A cancelled ticket never starts.
        assert!(s.finish("a").release.is_empty());
        // Only queued tickets can be cancelled this way.
        assert!(s.cancel_queued("a").is_none());
        assert!(s.cancel_queued("nope").is_none());
    }

    #[test]
    fn job_scheduler_a_started_ticket_hands_its_spec_to_the_launcher_once() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.put_spec(
            "a",
            LaunchSpec::Update {
                root: "/k".into(),
                model: "m".into(),
                provider: "claude".into(),
                selections: vec![],
                courses: vec!["A".into()],
                trigger: JobTrigger::Manual,
            },
        );
        assert_eq!(s.submit(tk("a", cls("/k", "A"), 1)), Admit::Started);

        match s.take_spec("a") {
            Some(LaunchSpec::Update { courses, root, .. }) => {
                assert_eq!(courses, vec!["A".to_string()]);
                assert_eq!(root, "/k");
            }
            _ => panic!("expected the update spec"),
        }
        assert!(s.take_spec("a").is_none());
    }

    #[test]
    fn job_scheduler_finish_drops_a_spec_nobody_launched() {
        let mut s = JobScheduler::new(2, &SystemClock);
        let (_dir, path) = temp_file("finish-drops");
        s.put_spec("a", study_spec("/k", "A", Some(path.clone())));
        s.submit(tk("a", cls("/k", "A"), 1));
        assert!(path.exists());

        s.finish("a");

        assert!(!path.exists());
        assert!(s.take_spec("a").is_none());
    }

    #[test]
    fn job_scheduler_set_cap_up_releases_waiting_tickets_in_order() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("c", cls("/k", "C"), 3));
        s.submit(tk("b", cls("/k", "B"), 2));
        s.submit(tk("a2", cls("/k", "A"), 4));

        let released = s.set_cap(3);

        // a2 conflicts with the running a, so only b and c start.
        assert_eq!(ids(&released), vec!["b", "c"]);
        assert_eq!(s.running_ids(), vec!["a", "b", "c"]);
        assert_eq!(queued_ids(&s), vec!["a2"]);
    }

    #[test]
    fn job_scheduler_set_cap_down_lets_running_jobs_finish_and_starts_nothing_new_until_below_it() {
        let mut s = JobScheduler::new(3, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "B"), 2));
        s.submit(tk("c", cls("/k", "C"), 3));
        assert!(s.set_cap(1).is_empty());
        assert_eq!(s.running_ids().len(), 3, "running jobs are not stopped");
        assert_eq!(
            s.submit(tk("d", cls("/k", "D"), 4)),
            Admit::Queued { ahead: 0 }
        );

        assert!(s.finish("a").release.is_empty());
        assert!(s.finish("b").release.is_empty());
        assert_eq!(ids(&s.finish("c").release), vec!["d"]);
    }

    #[test]
    fn job_scheduler_a_cap_of_zero_still_runs_one_job() {
        let mut s = JobScheduler::new(0, &SystemClock);
        assert_eq!(s.submit(tk("a", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert!(s.set_cap(0).is_empty());
        assert_eq!(ids(&s.finish("a").release), vec!["b"]);
    }

    #[test]
    fn job_scheduler_a_waiting_watch_job_covers_only_its_own_class_and_only_while_it_waits() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(watch("w-running", cls("/k", "A"), 1));
        assert!(
            !covers(&mut s, "/k", "A"),
            "a running watch job does not count"
        );

        s.submit(tk("manual", cls("/k", "A"), 2));
        assert!(
            !covers(&mut s, "/k", "A"),
            "a queued manual job does not count"
        );

        s.submit(watch("w-queued", cls("/k", "A"), 3));
        assert!(covers(&mut s, "/k", "A"));
        assert!(!covers(&mut s, "/k", "B"));
        assert!(!covers(&mut s, "/other", "A"));

        // A ticket of whole-library scope still works on one class (its launch spec): it covers
        // that class, not every class.
        s.submit(watch("w-lib", lib("/y"), 4));
        s.put_spec("w-lib", update_spec_for("/y", "Bio", &[]));
        assert!(covers(&mut s, "/y", "Bio"));
        assert!(
            !covers(&mut s, "/y", "Anything"),
            "a library watch job covers its own class only"
        );
        s.submit(watch("w-nospec", lib("/z"), 5));
        assert!(
            !covers(&mut s, "/z", "Bio"),
            "a job that names no class covers none: never drop files"
        );

        s.cancel_queued("w-queued");
        assert!(!covers(&mut s, "/k", "A"));
    }

    fn update_spec_for(root: &str, course: &str, files: &[&str]) -> LaunchSpec {
        LaunchSpec::Update {
            root: root.into(),
            model: "m".into(),
            provider: "claude".into(),
            selections: files
                .iter()
                .map(|path| Selection {
                    path: (*path).into(),
                    ranges: None,
                })
                .collect(),
            courses: vec![course.into()],
            trigger: JobTrigger::Watch,
        }
    }

    fn queued_files(s: &mut JobScheduler, id: &str) -> Vec<String> {
        match s.take_spec(id) {
            Some(LaunchSpec::Update { selections, .. }) => {
                selections.into_iter().map(|f| f.path).collect()
            }
            _ => panic!("{id} has no update spec"),
        }
    }

    /// Whether a waiting watch job works on this class (a merge of no files changes nothing).
    fn covers(s: &mut JobScheduler, root: &str, course: &str) -> bool {
        s.merge_into_queued_watch_job(root, course, &[])
    }

    fn files(paths: &[&str]) -> Vec<Selection> {
        paths
            .iter()
            .map(|path| Selection {
                path: (*path).into(),
                ranges: None,
            })
            .collect()
    }

    #[test]
    fn job_scheduler_merge_into_queued_watch_job_adds_new_files_to_the_waiting_job_of_that_class() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("running", lib("/r"), 1));
        s.submit(watch("wa", lib("/r"), 2));
        s.put_spec("wa", update_spec_for("/r", "A", &["A/old.pdf"]));

        // New files of the class join the waiting job, once each, in order.
        assert!(s.merge_into_queued_watch_job(
            "/r",
            "A",
            &files(&["A/new.pdf", "A/old.pdf", "A/new2.pdf"])
        ));
        assert!(s.merge_into_queued_watch_job("/r", "A", &files(&["A/new.pdf"])));
        // Another class has no waiting watch job: nothing merges, the caller makes one.
        assert!(!s.merge_into_queued_watch_job("/r", "B", &files(&["B/new.pdf"])));
        // Another library neither.
        assert!(!s.merge_into_queued_watch_job("/other", "A", &files(&["A/x.pdf"])));
        assert_eq!(
            queued_files(&mut s, "wa"),
            vec!["A/old.pdf", "A/new.pdf", "A/new2.pdf"]
        );
    }

    #[test]
    fn job_scheduler_merge_into_queued_watch_job_skips_a_manual_job_and_a_running_one() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(watch("running", cls("/k", "A"), 1));
        s.put_spec("running", update_spec_for("/k", "A", &["A/run.pdf"]));
        s.submit(tk("manual", cls("/k", "A"), 2));
        s.put_spec("manual", update_spec_for("/k", "A", &["A/picked.pdf"]));

        assert!(!s.merge_into_queued_watch_job("/k", "A", &files(&["A/new.pdf"])));
        assert_eq!(
            queued_files(&mut s, "manual"),
            vec!["A/picked.pdf"],
            "the user's files never change"
        );
        assert_eq!(queued_files(&mut s, "running"), vec!["A/run.pdf"]);
    }

    #[test]
    fn job_scheduler_is_active_for_covers_running_and_queued_jobs_of_a_class_or_library() {
        let mut s = JobScheduler::new(1, &SystemClock);
        assert!(!s.is_active_for("/k", None));

        s.submit(tk("x", cls("/y", "X"), 1));
        s.submit(tk("a", cls("/k", "A"), 2));
        // x runs, a only waits for the cap: both count as active.
        assert!(s.is_active_for("/y", Some("X")));
        assert!(s.is_active_for("/k", Some("A")));
        assert!(s.is_active_for("/k", None));
        assert!(!s.is_active_for("/k", Some("B")));
        assert!(!s.is_active_for("/z", None));

        s.finish("x");
        s.finish("a");
        assert!(!s.is_active_for("/k", None) && !s.is_active_for("/y", None));

        s.submit(tk("all", lib("/k"), 3));
        assert!(s.is_active_for("/k", Some("AnyClass")));
    }

    #[test]
    fn job_scheduler_finish_of_an_unknown_or_still_queued_id_changes_nothing() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "A"), 2));
        s.note_commit("/k");

        assert_eq!(s.finish("nope"), FinishOutcome::default());
        assert_eq!(s.finish("b"), FinishOutcome::default());
        assert_eq!(s.running_ids(), vec!["a"]);
        assert_eq!(queued_ids(&s), vec!["b"]);
        assert!(!s.is_held("/k"));
    }

    #[test]
    fn job_scheduler_remembers_when_the_app_started() {
        let s = JobScheduler::new(3, &SystemClock);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(s.app_started_at() <= now && s.app_started_at() > now - 60);
        // The start is the clock's reading, so a fixed clock gives a fixed start.
        let fixed = FixedClock(chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap());
        assert_eq!(JobScheduler::new(3, &fixed).app_started_at(), 1_700_000_000);
    }

    #[test]
    fn job_scheduler_threads_never_exceed_the_cap_or_overlap_a_class() {
        const CAP: usize = 3;
        const THREADS: usize = 4;
        const JOBS: usize = 48;

        let sched = Arc::new(Mutex::new(JobScheduler::new(CAP, &SystemClock)));
        let ready: Arc<Mutex<Vec<JobTicket>>> = Arc::new(Mutex::new(Vec::new()));
        let active: Arc<Mutex<Vec<JobScope>>> = Arc::new(Mutex::new(Vec::new()));
        let finished = Arc::new(AtomicUsize::new(0));
        let violations: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        // Three libraries, three classes each, a few jobs per class; some Library scope.
        let tickets: Vec<JobTicket> = (0..JOBS)
            .map(|n| {
                let root = format!("/lib{}", n % 3);
                let scope = if n % 16 == 15 {
                    lib(&root)
                } else {
                    cls(&root, &format!("c{}", (n / 3) % 3))
                };
                tk(&format!("j{n}"), scope, n as u128)
            })
            .collect();

        let deadline = Instant::now() + Duration::from_secs(60);
        let handles: Vec<_> = (0..THREADS)
            .map(|thread_index| {
                let mine: Vec<JobTicket> = tickets
                    .iter()
                    .enumerate()
                    .filter(|(n, _)| n % THREADS == thread_index)
                    .map(|(_, t)| t.clone())
                    .collect();
                let (sched, ready, active, finished, violations) = (
                    sched.clone(),
                    ready.clone(),
                    active.clone(),
                    finished.clone(),
                    violations.clone(),
                );
                std::thread::spawn(move || {
                    for t in mine {
                        let admit = sched.lock().unwrap().submit(t.clone());
                        if admit == Admit::Started {
                            ready.lock().unwrap().push(t);
                        }
                    }
                    while finished.load(Ordering::SeqCst) < JOBS {
                        if Instant::now() > deadline {
                            violations.lock().unwrap().push("timed out".into());
                            return;
                        }
                        let next = ready.lock().unwrap().pop();
                        let Some(t) = next else {
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        };
                        {
                            let mut now = active.lock().unwrap();
                            if now.len() >= CAP {
                                violations
                                    .lock()
                                    .unwrap()
                                    .push(format!("{} over the cap", t.id));
                            }
                            if now.iter().any(|other| other.conflicts_with(&t.scope)) {
                                violations
                                    .lock()
                                    .unwrap()
                                    .push(format!("{} overlaps a conflicting job", t.id));
                            }
                            now.push(t.scope.clone());
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        {
                            let mut now = active.lock().unwrap();
                            let at = now.iter().position(|scope| *scope == t.scope).unwrap();
                            now.remove(at);
                        }
                        let out = sched.lock().unwrap().finish(&t.id);
                        ready.lock().unwrap().extend(out.release);
                        finished.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(*violations.lock().unwrap(), Vec::<String>::new());
        assert_eq!(finished.load(Ordering::SeqCst), JOBS);
        let s = sched.lock().unwrap();
        assert!(s.running_ids().is_empty() && s.queued().is_empty());
    }

    #[test]
    fn job_scheduler_a_manual_sync_owed_during_a_commit_sync_survives_sync_done() {
        let mut s = JobScheduler::new(3, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/k");
        assert_eq!(
            s.finish("a").sync_now,
            Some(("/k".to_string(), SyncKind::Commit))
        );
        // While `sync --if-enabled` runs the library is held. The user queues work and
        // presses Sync now: the library has a queued job, so it is deferred as owed.
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );
        s.mark_sync_owed("/k", SyncKind::Manual);

        assert_eq!(ids(&s.sync_done("/k", SyncOutcome::Ok)), vec!["b"]);

        assert_eq!(
            s.finish("b").sync_now,
            Some(("/k".to_string(), SyncKind::Manual)),
            "the Manual sync owed during the Commit sync must still run"
        );
    }

    #[test]
    fn job_scheduler_finish_of_a_queued_id_keeps_its_launch_spec() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.put_spec("b", study_spec("/k", "A", None));
        assert_eq!(
            s.submit(tk("b", cls("/k", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );

        assert_eq!(s.finish("b"), FinishOutcome::default());

        assert_eq!(ids(&s.finish("a").release), vec!["b"]);
        assert!(
            s.take_spec("b").is_some(),
            "b was released with its launch spec gone"
        );
    }

    #[test]
    fn job_scheduler_submit_queues_behind_an_earlier_ticket_a_cancel_left_startable() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("all", lib("/k"), 2));
        assert_eq!(
            s.submit(tk("c", cls("/k", "C"), 3)),
            Admit::Queued { ahead: 1 }
        );
        s.cancel_queued("all");
        // c can start now, but nobody called release_ready. d must not take its slot.

        assert_eq!(
            s.submit(tk("d", cls("/k", "D"), 4)),
            Admit::Queued { ahead: 1 }
        );

        assert_eq!(s.running_ids(), vec!["a"]);
        assert_eq!(queued_ids(&s), vec!["c", "d"]);

        // The caller catches up: c takes the free slot first, d waits for the cap.
        assert_eq!(ids(&s.release_ready().release), vec!["c"]);
        assert_eq!(queued_ids(&s), vec!["d"]);
    }

    #[test]
    fn job_scheduler_submit_still_starts_a_ticket_selected_before_the_startable_one() {
        let mut s = JobScheduler::new(2, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("all", lib("/k"), 2));
        s.submit(tk("c", cls("/k", "C"), 5));
        s.cancel_queued("all");

        // Selected before c, so c is not ahead of it.
        assert_eq!(s.submit(tk("d", cls("/k", "D"), 3)), Admit::Started);
        assert_eq!(s.running_ids(), vec!["a", "d"]);
        assert_eq!(queued_ids(&s), vec!["c"]);
    }

    #[test]
    fn job_scheduler_begin_sync_holds_an_idle_library_until_sync_done() {
        let mut s = JobScheduler::new(3, &SystemClock);

        assert!(s.begin_sync("/k", SyncKind::Manual));

        assert!(s.is_held("/k"));
        assert!(!s.is_held("/y"));
        // Work submitted during the sync waits for it; other libraries are not held.
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 1)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(s.submit(tk("y", cls("/y", "Y"), 2)), Admit::Started);

        assert_eq!(ids(&s.sync_done("/k", SyncOutcome::Ok)), vec!["b"]);
        assert!(!s.is_held("/k"));
        // Nothing stays owed: the sync that just ran was the one asked for.
        s.finish("b");
        assert_eq!(s.release_ready(), ReleaseOutcome::default());
    }

    #[test]
    fn job_scheduler_begin_sync_with_running_or_queued_jobs_marks_the_sync_owed_instead() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        // /y only has a ticket waiting for the cap.
        assert_eq!(
            s.submit(tk("y", cls("/y", "Y"), 2)),
            Admit::Queued { ahead: 0 }
        );

        assert!(!s.begin_sync("/k", SyncKind::Manual), "a job runs in /k");
        assert!(!s.begin_sync("/y", SyncKind::Commit), "a job waits in /y");

        assert!(!s.is_held("/k") && !s.is_held("/y"));
        assert_eq!(
            s.finish("a").sync_now,
            Some(("/k".to_string(), SyncKind::Manual))
        );
        s.sync_done("/k", SyncOutcome::Ok);
        // y starts once a freed the slot, and its owed sync runs when it ends.
        assert_eq!(s.running_ids(), vec!["y"]);
        assert_eq!(
            s.finish("y").sync_now,
            Some(("/y".to_string(), SyncKind::Commit))
        );
    }

    #[test]
    fn job_scheduler_begin_sync_on_a_held_library_owes_the_sync_and_release_ready_runs_it() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert!(s.begin_sync("/k", SyncKind::Commit));

        // Sync now pressed while that sync runs, with no job anywhere in /k.
        assert!(!s.begin_sync("/k", SyncKind::Manual));
        assert!(s.sync_done("/k", SyncOutcome::Ok).is_empty());
        assert!(!s.is_held("/k"));

        let out = s.release_ready();
        assert_eq!(out.syncs, vec![("/k".to_string(), SyncKind::Manual)]);
        assert!(s.is_held("/k"));
        assert!(s.sync_done("/k", SyncOutcome::Ok).is_empty());
        assert_eq!(s.release_ready(), ReleaseOutcome::default());
    }

    #[test]
    fn job_scheduler_begin_sync_on_a_conflicted_library_does_not_sync_it_again() {
        let mut s = JobScheduler::new(3, &SystemClock);
        s.hold_for_conflict("/k");

        assert!(!s.begin_sync("/k", SyncKind::Manual));

        assert!(s.is_held("/k"));
        assert_eq!(s.release_ready(), ReleaseOutcome::default());
        // Continue pushed everything, so the deferred request is gone.
        assert!(s.conflict_resolved("/k").is_empty());
        assert_eq!(s.release_ready(), ReleaseOutcome::default());
    }

    #[test]
    fn job_scheduler_begin_sync_takes_the_owed_sync_it_covers_and_keeps_a_stronger_one() {
        // Manual covers an owed Commit sync.
        let mut s = JobScheduler::new(3, &SystemClock);
        s.mark_sync_owed("/k", SyncKind::Commit);
        assert!(s.begin_sync("/k", SyncKind::Manual));
        s.sync_done("/k", SyncOutcome::Ok);
        assert_eq!(s.release_ready(), ReleaseOutcome::default());

        // A Commit sync does not cover an owed Manual one.
        let mut s = JobScheduler::new(3, &SystemClock);
        s.mark_sync_owed("/k", SyncKind::Manual);
        assert!(s.begin_sync("/k", SyncKind::Commit));
        s.sync_done("/k", SyncOutcome::Ok);
        assert_eq!(
            s.release_ready().syncs,
            vec![("/k".to_string(), SyncKind::Manual)]
        );
    }

    #[test]
    fn job_scheduler_release_ready_returns_the_owed_sync_of_a_library_a_cancel_left_idle() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("y", cls("/y", "Y"), 1)); // takes the only slot
        assert_eq!(
            s.submit(tk("a", cls("/k", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );
        // Sync now while /k has a queued job: deferred.
        assert!(!s.begin_sync("/k", SyncKind::Manual));
        s.cancel_queued("a");

        let out = s.release_ready();

        assert!(out.release.is_empty());
        assert_eq!(out.syncs, vec![("/k".to_string(), SyncKind::Manual)]);
        assert!(
            s.is_held("/k"),
            "the library is held for the sync it returned"
        );
        assert_eq!(
            s.submit(tk("b", cls("/k", "B"), 3)),
            Admit::Queued { ahead: 0 }
        );
        // The sync was handed out once.
        assert_eq!(s.release_ready(), ReleaseOutcome::default());

        assert!(
            s.sync_done("/k", SyncOutcome::Ok).is_empty(),
            "y still holds the slot"
        );
        assert_eq!(ids(&s.finish("y").release), vec!["b"]);
    }

    #[test]
    fn job_scheduler_release_ready_begins_the_owed_sync_of_every_idle_library_in_root_order() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("r", cls("/r", "R"), 1));
        s.submit(tk("b", cls("/m", "B"), 2));
        s.submit(tk("a", cls("/k", "A"), 3));
        assert!(!s.begin_sync("/m", SyncKind::Commit));
        assert!(!s.begin_sync("/k", SyncKind::Manual));
        assert!(!s.begin_sync("/r", SyncKind::Manual), "r runs in /r");
        s.cancel_queued("a");
        s.cancel_queued("b");

        let out = s.release_ready();

        assert_eq!(
            out.syncs,
            vec![
                ("/k".to_string(), SyncKind::Manual),
                ("/m".to_string(), SyncKind::Commit)
            ]
        );
        assert!(s.is_held("/k") && s.is_held("/m"));
        assert!(!s.is_held("/r"), "a job still runs in /r");
        assert_eq!(
            s.finish("r").sync_now,
            Some(("/r".to_string(), SyncKind::Manual))
        );
    }

    #[test]
    fn job_scheduler_sync_state_reports_idle_queued_syncing_and_conflict() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.sync_state("/k"), SyncState::Idle);

        // A job runs and the user asked for a sync: it waits for the last job.
        s.submit(tk("a", cls("/k", "A"), 1));
        s.mark_sync_owed("/k", SyncKind::Manual);
        assert_eq!(s.sync_state("/k"), SyncState::Queued);

        // The last job ends: the library syncs.
        assert!(s.finish("a").sync_now.is_some());
        assert_eq!(s.sync_state("/k"), SyncState::Syncing);

        // The sync conflicts: the library stays held.
        s.sync_done("/k", SyncOutcome::Conflict);
        assert_eq!(s.sync_state("/k"), SyncState::Conflict);
        assert!(s.is_conflicted("/k"));

        s.conflict_resolved("/k");
        assert_eq!(s.sync_state("/k"), SyncState::Idle);
        assert!(!s.is_conflicted("/k"));
    }

    #[test]
    fn job_scheduler_a_commit_owed_sync_is_not_reported_as_a_queued_sync() {
        // Only a sync the user asked for reads "Sync queued"; a job's own commit owes a
        // sync that may be a no-op (sync after commit off).
        let mut s = JobScheduler::new(3, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.note_commit("/k");
        assert_eq!(s.sync_state("/k"), SyncState::Idle);
    }

    #[test]
    fn job_scheduler_running_roots_lists_each_busy_library_once_in_root_order() {
        let mut s = JobScheduler::new(5, &SystemClock);
        s.submit(tk("c", cls("/z", "C"), 1));
        s.submit(tk("a", cls("/k", "A"), 2));
        s.submit(tk("b", cls("/k", "B"), 3));
        s.submit(tk("q", cls("/k", "A"), 4));
        assert_eq!(s.running_roots(), vec!["/k".to_string(), "/z".to_string()]);
        s.finish("c");
        assert_eq!(s.running_roots(), vec!["/k".to_string()]);
    }

    #[test]
    fn job_scheduler_running_ticket_finds_only_running_ids() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a", cls("/k", "A"), 1));
        s.submit(tk("b", cls("/k", "B"), 2));
        assert_eq!(s.running_ticket("a").map(|t| t.id), Some("a".to_string()));
        assert_eq!(s.running_ticket("b"), None, "b waits for the cap");
        assert_eq!(s.running_ticket("nope"), None);
    }

    #[test]
    fn job_scheduler_waits_for_scope_tells_a_class_wait_from_a_cap_wait() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.submit(tk("a1", cls("/k", "A"), 1));
        s.submit(tk("a2", cls("/k", "A"), 2));
        s.submit(tk("b", cls("/k", "B"), 3));
        assert!(s.waits_for_scope("a2"), "a1 runs in class A");
        assert!(!s.waits_for_scope("b"), "b waits only for a free slot");
        assert!(!s.waits_for_scope("a1"), "a1 is running, not waiting");
        assert!(!s.waits_for_scope("nope"));
        s.set_cap(3);
        assert!(!s.waits_for_scope("b"));
    }

    #[test]
    fn job_scheduler_can_live_in_managed_state() {
        fn assert_send<T: Send + 'static>() {}
        assert_send::<JobScheduler>();
    }

    // ---- library-wide worker commands (Replace, New lecture, the auto-names) ----------------

    fn command(id: &str, root: &str) -> JobTicket {
        tk(id, JobScope::Command { root: root.into() }, 1)
    }

    #[test]
    fn job_scheduler_command_starts_in_an_idle_library_and_holds_it_until_it_finishes() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(command("lib-cmd", "/k")), Admit::Started);
        assert!(
            s.is_active_for("/k", None),
            "the library reads as busy while it runs"
        );
        assert_eq!(
            s.running_in_library("/k"),
            1,
            "the jobs-running marker follows this count"
        );
        assert!(!s.is_active_for("/other", None));

        // A digest job of any class waits behind it: none starts between the check and the command.
        assert_eq!(
            s.submit(tk("digest", cls("/k", "Bio"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(
            s.submit(tk("other", cls("/other", "Bio"), 3)),
            Admit::Started
        );

        let out = s.finish("lib-cmd");
        assert_eq!(
            ids(&out.release),
            vec!["digest"],
            "it starts the moment the command ends"
        );
        assert_eq!(s.running_in_library("/k"), 1);
    }

    #[test]
    fn job_scheduler_command_is_refused_while_a_job_runs_or_waits_and_never_queues() {
        let mut s = JobScheduler::new(1, &SystemClock);
        s.put_spec("lib-cmd", study_spec("/k", "A", None));
        assert_eq!(s.submit(tk("run", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(
            s.submit(tk("wait", cls("/k", "B"), 2)),
            Admit::Queued { ahead: 0 }
        );

        assert_eq!(
            s.submit(command("lib-cmd", "/k")),
            Admit::Refused,
            "a job runs in the library"
        );
        assert_eq!(
            queued_ids(&s),
            vec!["wait"],
            "the command is not in the queue"
        );
        assert_eq!(s.running_ids(), vec!["run"]);
        assert!(
            s.take_spec("lib-cmd").is_none(),
            "the payload stored for it is dropped"
        );

        // A queued job alone is enough to refuse it, in any class of the library.
        let out = s.finish("run");
        assert_eq!(ids(&out.release), vec!["wait"]);
        assert_eq!(s.submit(command("cmd2", "/k")), Admit::Refused);
        s.finish("wait");
        assert_eq!(s.submit(command("cmd3", "/k")), Admit::Started);
    }

    #[test]
    fn job_scheduler_command_is_refused_while_another_command_runs_in_the_library() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(command("a", "/k")), Admit::Started);
        assert_eq!(s.submit(command("b", "/k")), Admit::Refused);
        assert_eq!(
            s.submit(command("c", "/other")),
            Admit::Started,
            "another library is free"
        );
    }

    #[test]
    fn job_scheduler_command_takes_no_slot_of_the_cap_and_starts_with_the_cap_full() {
        let mut s = JobScheduler::new(1, &SystemClock);
        assert_eq!(
            s.submit(tk("run", cls("/other", "A"), 1)),
            Admit::Started,
            "the one slot is taken"
        );
        assert_eq!(
            s.submit(command("lib-cmd", "/k")),
            Admit::Started,
            "a command needs no slot"
        );

        // The command does not use up the cap: freeing the one real job lets a waiting one in.
        assert_eq!(
            s.submit(tk("next", cls("/third", "A"), 2)),
            Admit::Queued { ahead: 0 }
        );
        assert_eq!(ids(&s.finish("run").release), vec!["next"]);
        assert_eq!(
            s.running_in_library("/k"),
            1,
            "the command is still running"
        );
    }

    #[test]
    fn job_scheduler_command_is_not_a_job_to_cancel_or_reconcile() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("job", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(s.submit(command("lib-cmd", "/other")), Admit::Started);
        assert_eq!(
            s.running_ids(),
            vec!["job"],
            "no row, no cancel file for the command"
        );
        assert!(
            s.running_ticket("lib-cmd").is_some(),
            "but it can still be finished by id"
        );
        assert_eq!(
            s.running_roots(),
            vec!["/k".to_string()],
            "the jobs-running marker is for jobs: the worker reads it as 'a job runs' and does nothing"
        );
    }

    #[test]
    fn job_scheduler_command_is_refused_while_the_library_is_held_for_a_sync_conflict() {
        let mut s = JobScheduler::new(3, &SystemClock);
        s.hold_for_conflict("/k");

        assert_eq!(
            s.submit(command("lib-cmd", "/k")),
            Admit::Refused,
            "a held library is busy"
        );
        assert_eq!(s.running_in_library("/k"), 0, "nothing was registered");
        assert!(queued_ids(&s).is_empty(), "and nothing waits");
        assert_eq!(
            s.submit(command("other", "/other")),
            Admit::Started,
            "another library is free"
        );

        s.conflict_resolved("/k");
        assert_eq!(
            s.submit(command("again", "/k")),
            Admit::Started,
            "the hold is lifted"
        );
    }

    #[test]
    fn job_scheduler_command_is_refused_while_a_sync_is_running_in_the_library() {
        // A sync the scheduler began holds nothing until its worker reaches the repo lock, so a
        // command admitted beside it could run first and commit into the library the sync's
        // conflict then holds. Any hold refuses, a running sync as a conflict does.
        let mut s = JobScheduler::new(3, &SystemClock);
        assert!(s.begin_sync("/k", SyncKind::Manual));

        assert_eq!(
            s.submit(command("lib-cmd", "/k")),
            Admit::Refused,
            "a running sync holds the library"
        );
        assert_eq!(s.running_in_library("/k"), 0, "nothing was registered");
        assert!(queued_ids(&s).is_empty(), "and nothing waits");
        assert_eq!(
            s.submit(command("other", "/other")),
            Admit::Started,
            "another library is free"
        );

        s.sync_done("/k", SyncOutcome::Ok);
        assert_eq!(
            s.submit(command("again", "/k")),
            Admit::Started,
            "the sync ended: the library is free"
        );
    }

    #[test]
    fn job_scheduler_command_is_refused_while_an_owed_sync_has_begun_after_a_job_ended() {
        // The same hold by the other way in: the sync owed by a job's commit begins when the job's
        // last ticket ends, before its worker has the repo lock.
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(tk("job", cls("/k", "A"), 1)), Admit::Started);
        s.note_commit("/k");
        let out = s.finish("job");
        assert!(out.sync_now.is_some(), "the owed sync began at once");
        assert!(s.is_held("/k"));

        assert_eq!(s.submit(command("lib-cmd", "/k")), Admit::Refused);
    }

    #[test]
    fn job_scheduler_command_is_only_ever_started_or_refused_never_queued() {
        // Every state a library can be in when a command asks: the caller finishes a ticket it
        // started and has nothing to finish for a refused one, so a queued command would be an
        // orphan nobody ends.
        type Setup = fn(&mut JobScheduler);
        let states: Vec<(&str, Setup)> = vec![
            ("idle", |_| {}),
            ("a job runs in the library", |s| {
                s.submit(tk("run", cls("/k", "A"), 1));
            }),
            ("a job waits in the library", |s| {
                s.submit(tk("fill", cls("/other", "A"), 1));
                s.submit(tk("wait", cls("/k", "A"), 2));
            }),
            ("the cap is full elsewhere", |s| {
                s.submit(tk("fill", cls("/other", "A"), 1));
            }),
            ("a command runs", |s| {
                s.submit(command("first", "/k"));
            }),
            ("a sync runs", |s| {
                s.begin_sync("/k", SyncKind::Manual);
            }),
            ("a sync is owed", |s| {
                s.note_commit("/k");
            }),
            ("a conflict holds it", |s| s.hold_for_conflict("/k")),
        ];
        for (name, setup) in states {
            let mut s = JobScheduler::new(1, &SystemClock);
            setup(&mut s);
            let admit = s.submit(command("lib-cmd", "/k"));
            assert!(
                matches!(admit, Admit::Started | Admit::Refused),
                "{name}: a command was {admit:?}"
            );
            assert!(
                !queued_ids(&s).contains(&"lib-cmd".to_string()),
                "{name}: a command never sits in the queue"
            );
        }
    }

    #[test]
    fn job_scheduler_commands_running_counts_commands_but_not_jobs() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.commands_running(), 0);
        assert_eq!(s.submit(tk("job", cls("/k", "A"), 1)), Admit::Started);
        assert_eq!(s.commands_running(), 0, "a job is not a command");
        assert_eq!(s.submit(command("lib-cmd", "/other")), Admit::Started);
        assert_eq!(s.commands_running(), 1);
        assert_eq!(s.submit(command("refused", "/k")), Admit::Refused);
        assert_eq!(s.commands_running(), 1, "a refused command never ran");
        assert_eq!(
            s.running_ids(),
            vec!["job"],
            "running_ids still leaves the command out"
        );
        s.finish("lib-cmd");
        assert_eq!(s.commands_running(), 0);
    }

    #[test]
    fn job_scheduler_a_manual_sync_waits_for_a_running_command() {
        let mut s = JobScheduler::new(3, &SystemClock);
        assert_eq!(s.submit(command("lib-cmd", "/k")), Admit::Started);
        assert!(
            !s.begin_sync("/k", SyncKind::Manual),
            "the sync is owed, not started"
        );
        let out = s.finish("lib-cmd");
        assert_eq!(out.sync_now, Some(("/k".to_string(), SyncKind::Manual)));
    }
}
