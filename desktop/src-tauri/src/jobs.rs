use crate::db;
use crate::job_scheduler::{
    Admit, JobKind, JobScheduler, JobTicket, LaunchSpec, Selection, SyncKind, SyncOutcome,
    SyncState,
};
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    /// Waiting in the scheduler's queue; no worker process yet.
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobTrigger {
    Manual,
    Watch,
    Study,
}

impl JobTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            JobTrigger::Manual => "manual",
            JobTrigger::Watch => "watch",
            JobTrigger::Study => "study",
        }
    }

    pub fn from_arg(value: Option<&str>) -> Self {
        match value {
            Some("watch") => JobTrigger::Watch,
            Some("study") => JobTrigger::Study,
            _ => JobTrigger::Manual,
        }
    }
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct JobSummary {
    pub id: String,
    pub status: String,
    pub trigger_kind: String,
    pub skill: Option<String>,
    pub model_id: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub error_summary: Option<String>,
    pub exit_code: Option<i32>,
    /// The class a job covered, from `plan_json`; `None` for legacy rows and mixed-class updates.
    pub course: Option<String>,
    /// Digest paths (study jobs) or source paths (update jobs) the job covered; `None` when unknown or whole-class.
    pub digests: Option<Vec<String>>,
}

/// Class and lecture scope of a job, parsed from `plan_json` like `skill_from_plan`.
/// Study rows carry `{course, digests}`. Update rows carry `{selections: [{path}]}`: the
/// paths are the scope and the class is the first path component when all agree.
pub fn scope_from_plan(trigger_kind: &str, plan_json: &str) -> (Option<String>, Option<Vec<String>>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(plan_json) else {
        return (None, None);
    };
    if trigger_kind == "study" {
        let course = value
            .get("course")
            .and_then(|c| c.as_str())
            .map(str::to_string);
        let digests = value
            .get("digests")
            .and_then(|d| d.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|d| d.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .filter(|items| !items.is_empty());
        return (course, digests);
    }
    // A job for exactly one class says so (every Update job the scheduler starts does).
    let single_course = value
        .get("courses")
        .and_then(|c| c.as_array())
        .filter(|courses| courses.len() == 1)
        .and_then(|courses| courses[0].as_str())
        .map(str::to_string);
    let Some(selections) = value.get("selections").and_then(|s| s.as_array()) else {
        return (single_course, None);
    };
    let paths: Vec<String> = selections
        .iter()
        .filter_map(|s| s.get("path").and_then(|p| p.as_str()).map(str::to_string))
        .collect();
    if paths.is_empty() {
        return (single_course, None);
    }
    let mut classes = paths
        .iter()
        .map(|p| p.split('/').next().unwrap_or(p.as_str()));
    let first = classes.next();
    let course = match first {
        Some(first) if classes.all(|c| c == first) && paths.iter().any(|p| p.contains('/')) => {
            Some(first.to_string())
        }
        _ => single_course,
    };
    (course, Some(paths))
}

pub fn skill_from_plan(trigger_kind: &str, plan_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(plan_json).ok()?;
    if trigger_kind == "study" {
        return value
            .get("skill")
            .and_then(|skill| skill.as_str())
            .map(str::to_string);
    }
    if value.get("op").and_then(|op| op.as_str()) == Some("embed") {
        return Some("embed".to_string());
    }
    None
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct JobEventRow {
    pub line: String,
    pub created_at: String,
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn now_stamp() -> String {
    now_secs().to_string()
}

pub fn new_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("job-{nanos:x}")
}

// --- the jobs-running marker -------------------------------------------------------------
//
// The worker's committers skip their sync while `.git/arbor-locks/jobs-running` names a live
// process (they would rebase under a running job). Only the hub writes it, when a library's
// first job starts, and removes it when the last one ends (Q41).

const LOCKS_DIRNAME: &str = "arbor-locks";
const JOBS_RUNNING_MARKER: &str = "jobs-running";
const SYNC_OWED_MARKER: &str = "sync-owed";

/// The git directory of `root`: `.git` itself, or where a `.git` file points (a worktree or
/// submodule checkout), the same rule as the worker's `gitstate._git_dir`, so both sides use
/// one `arbor-locks` directory.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = std::fs::read_to_string(&git).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?.trim();
    let target = Path::new(target);
    Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        root.join(target)
    })
}

fn locks_dir(root: &Path) -> Option<PathBuf> {
    git_dir(root).map(|git| git.join(LOCKS_DIRNAME))
}

pub fn jobs_running_marker_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(JOBS_RUNNING_MARKER))
}

pub fn sync_owed_marker_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(SYNC_OWED_MARKER))
}

/// The worker deferred a sync while jobs ran and left this marker (Q33).
pub fn sync_owed_marker_exists(root: &Path) -> bool {
    sync_owed_marker_path(root).is_some_and(|path| path.is_file())
}

const REPO_LOCK_NAME: &str = "git.lock";

/// The file the worker's `repo_lock` flocks to serialise every commit and sync of a library.
pub fn repo_lock_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(REPO_LOCK_NAME))
}

/// Wait until nothing holds the library's repo lock, then let go of it at once.
///
/// A UI committer (grading, append-card, class settings) checks `jobs-running` and syncs
/// while holding that lock. The hub writes `jobs-running` first and then calls this before it
/// starts the worker, so either an in-flight sync finishes before the job starts, or the
/// committer sees the marker and defers its sync (council C1). The lock is never kept: the
/// job's own commits take it later, and a sync waits for them there.
#[cfg(test)]
pub fn wait_for_repo_lock(root: &Path) {
    wait_for_repo_lock_unless(root, || false);
}

/// `wait_for_repo_lock`, but polled (every 100 ms) so the wait can be given up: returns
/// `false` as soon as `stop()` says so (the job was cancelled while a sync held the lock),
/// `true` once the lock was free. A slow or hung fetch never pins a job that the user
/// cancelled (council r2).
pub fn wait_for_repo_lock_unless(root: &Path, stop: impl Fn() -> bool) -> bool {
    let Some(path) = repo_lock_path(root) else {
        return true;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!("could not open the repo lock {}: {error}", path.display());
            return true;
        }
    };
    // The same flock the worker's `repo_lock` takes; dropping the file frees it.
    loop {
        match file.try_lock() {
            Ok(()) => return true,
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                eprintln!("could not wait for the repo lock {}: {error}", path.display());
                return true;
            }
        }
        if stop() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn write_jobs_running_marker(root: &Path) {
    let Some(path) = jobs_running_marker_path(root) else {
        return;
    };
    let ours = format!("{}\n", std::process::id());
    if std::fs::read_to_string(&path).is_ok_and(|text| text == ours) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(&path, ours) {
        eprintln!("could not write the jobs-running marker: {error}");
    }
}

fn remove_jobs_running_marker(root: &Path) -> bool {
    jobs_running_marker_path(root)
        .is_some_and(|path| std::fs::remove_file(path).is_ok())
}

/// Which libraries carry the marker, and which this process has already checked for one a
/// crash left behind.
#[derive(Default)]
pub struct JobMarkers {
    written: HashSet<String>,
    cleaned: HashSet<String>,
}

impl JobMarkers {
    /// Make the markers match the libraries with a running job: write the missing ones,
    /// remove the ones whose library went idle.
    pub fn sync_to(&mut self, running_roots: &[String]) {
        for root in running_roots {
            write_jobs_running_marker(Path::new(root));
            self.written.insert(root.clone());
            self.cleaned.insert(root.clone());
        }
        let idle: Vec<String> = self
            .written
            .iter()
            .filter(|root| !running_roots.contains(root))
            .cloned()
            .collect();
        for root in idle {
            remove_jobs_running_marker(Path::new(&root));
            self.written.remove(&root);
        }
    }

    /// The first look at a library this process: a marker with no job behind it was left by
    /// an app that crashed, so remove it. Later calls, and any call while a job runs there,
    /// leave it alone. True when a marker was removed.
    pub fn crash_cleanup(&mut self, root: &str, running_in_library: usize) -> bool {
        if !self.cleaned.insert(root.to_string()) || running_in_library > 0 {
            return false;
        }
        remove_jobs_running_marker(Path::new(root))
    }
}

// --- events ------------------------------------------------------------------------------

/// Where the hub sends `arbor://...` events. The app's handle in production, a list in tests.
pub trait EventSink: Send + Sync {
    fn send(&self, event: &str, payload: serde_json::Value);
}

/// `arbor://progress`: one worker line, tagged with its job (None for a library-level line,
/// such as a sync) and its library.
pub fn progress_payload(line: &str, job_id: Option<&str>, root: &str) -> serde_json::Value {
    serde_json::json!({ "line": line, "job_id": job_id, "root": root })
}

/// `arbor://job-finished`.
pub fn job_finished_payload(
    job_id: &str,
    status: JobStatus,
    summary: Option<&str>,
    operation: &str,
    root: &str,
) -> serde_json::Value {
    serde_json::json!({
        "job_id": job_id,
        "status": status.as_str(),
        "summary": summary,
        "operation": operation,
        "root": root,
    })
}

fn job_event_fields(ticket: &JobTicket, course: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "job_id": ticket.id,
        "root": ticket.scope.root(),
        "course": course,
        "kind": ticket.kind.as_str(),
        "trigger": ticket.trigger.as_str(),
    })
}

/// `arbor://job-started`.
pub fn job_started_payload(ticket: &JobTicket, course: Option<&str>) -> serde_json::Value {
    let mut payload = job_event_fields(ticket, course);
    if let Some(map) = payload.as_object_mut() {
        map.remove("trigger");
    }
    payload
}

/// When the user selected the work, in nanoseconds: orders the queue.
pub fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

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

// --- the hub -----------------------------------------------------------------------------

/// Whether `root` has an open sync conflict session (`.arbor/sync-conflict.json`).
fn conflict_session_exists(root: &str) -> bool {
    Path::new(root).join(".arbor").join("sync-conflict.json").is_file()
}

/// What a scheduler change lets the app do now: tickets to launch and syncs to run, both off
/// the scheduler lock.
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
    /// The library is held for a sync conflict: Sync now would only be dropped when the
    /// conflict ends, so it is refused with a message that says what to do first.
    Refused(String),
}

/// One library's sync state, as `sync_states` answers it and `arbor://sync-state` announces it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SyncStateRow {
    pub root: String,
    /// `idle`, `queued`, `syncing` or `conflict`.
    pub state: String,
    /// Jobs running in the library.
    pub running: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The ticket was waiting: it is out of the queue and its launch payload is dropped.
    Dequeued(JobTicket),
    /// The ticket runs: the caller signals its worker.
    Running(JobTicket),
    Unknown,
}

struct HubInner {
    sched: JobScheduler,
    markers: JobMarkers,
    /// The last `arbor://sync-state` sent per library.
    announced: HashMap<String, (SyncState, usize)>,
}

/// The managed state behind every job command: the pure scheduler, the jobs-running marker
/// and the sync-state events, behind one lock. The lock is only held for bookkeeping, never
/// across a commit, a sync or a process spawn.
pub struct JobHub {
    inner: Mutex<HubInner>,
}

impl JobHub {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: Mutex::new(HubInner {
                sched: JobScheduler::new(cap),
                markers: JobMarkers::default(),
                announced: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read-only view of the scheduler, for queries.
    pub fn read<R>(&self, f: impl FnOnce(&JobScheduler) -> R) -> R {
        f(&self.lock().sched)
    }

    /// Keep the jobs-running marker and the sync-state events in step with the scheduler.
    /// Runs after every change, under the lock, before anything is launched.
    fn settle(inner: &mut HubInner, sink: &dyn EventSink) {
        let running_roots = inner.sched.running_roots();
        inner.markers.sync_to(&running_roots);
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
            sink.send(
                "arbor://sync-state",
                serde_json::json!({ "root": root, "state": now.0.as_str(), "running": now.1 }),
            );
            if now == (SyncState::Idle, 0) {
                inner.announced.remove(&root);
            } else {
                inner.announced.insert(root, now);
            }
        }
    }

    /// The conflict session file is the hold signal (Q39). Hold every library that has one and
    /// is not held yet: the libraries the scheduler knows, and `also`. `skip` is a library whose
    /// own sync outcome or conflict resolution the caller is about to apply.
    ///
    /// A conflict that no scheduler sync reported (a grading or card commit synced and
    /// conflicted) is otherwise only noticed by a command that reads the file. This runs
    /// before anything that can start a waiting job, so a ticket is never released into a
    /// library with an open conflict. Returns whether a library was newly held.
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

    /// The worker left a sync-owed marker while jobs ran. Once the library is idle that is a
    /// sync to run (Q33). Called after the jobs-running marker is gone: the worker writes
    /// sync-owed first and then looks at jobs-running, so one side always sees the other.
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

    /// Store the launch payload and ask the scheduler to start or queue the job. A queued job
    /// announces itself with `arbor://job-queued`.
    pub fn submit(&self, ticket: JobTicket, spec: LaunchSpec, sink: &dyn EventSink) -> Admit {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, Some(ticket.scope.root()), None);
        let course = spec.course().map(str::to_string);
        inner.sched.put_spec(&ticket.id, spec);
        let admit = inner.sched.submit(ticket.clone());
        Self::settle(&mut inner, sink);
        if matches!(admit, Admit::Queued { .. }) {
            sink.send("arbor://job-queued", job_event_fields(&ticket, course.as_deref()));
        }
        admit
    }

    /// A folder-watch trigger for one class: add its new files to the class's waiting watch
    /// job and return true, or false when none waits (the caller queues a new one). See
    /// `JobScheduler::merge_into_queued_watch_job`.
    pub fn merge_into_queued_watch_job(&self, root: &str, course: &str, files: &[Selection]) -> bool {
        self.lock().sched.merge_into_queued_watch_job(root, course, files)
    }

    pub fn take_spec(&self, id: &str) -> Option<LaunchSpec> {
        self.lock().sched.take_spec(id)
    }

    /// A running job ended (whatever its status). Frees its slot, holds the library for its
    /// owed sync, and says what may start or sync now.
    pub fn finish(&self, id: &str, sink: &dyn EventSink) -> Next {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, None, None);
        let root = inner
            .sched
            .running_ticket(id)
            .map(|t| t.scope.root().to_string());
        let outcome = inner.sched.finish(id);
        let mut next = Next {
            launch: outcome.release,
            syncs: outcome.sync_now.into_iter().collect(),
        };
        let running_roots = inner.sched.running_roots();
        inner.markers.sync_to(&running_roots);
        if let Some(root) = root {
            next.absorb(Self::read_sync_owed_marker(&mut inner, &root));
        }
        Self::settle(&mut inner, sink);
        next
    }

    /// The one place a started job ends, whatever way: its row, the exit line, the scheduler
    /// slot and `arbor://job-finished`. Returns what to launch or sync next; the caller starts it.
    pub fn complete_job(
        &self,
        ticket: &JobTicket,
        status: JobStatus,
        exit_code: i32,
        summary: Option<&str>,
        exit_line: Option<&str>,
        sink: &dyn EventSink,
    ) -> Next {
        let root = ticket.scope.root();
        if let Err(error) = finish_job(
            Path::new(root),
            &ticket.id,
            status,
            exit_code,
            summary.map(str::to_string),
        ) {
            eprintln!("could not record the end of job {}: {error}", ticket.id);
        }
        if let Some(line) = exit_line {
            sink.send("arbor://progress", progress_payload(line, Some(&ticket.id), root));
        }
        let next = self.finish(&ticket.id, sink);
        sink.send(
            "arbor://job-finished",
            job_finished_payload(&ticket.id, status, summary, operation_for(ticket.kind), root),
        );
        next
    }

    /// A job of `root` committed: the library owes a sync when its last job ends.
    pub fn note_commit(&self, root: &str) {
        self.lock().sched.note_commit(root);
    }

    /// The sync `finish`, `release_ready` or a manual Sync now began has ended.
    pub fn sync_done(&self, root: &str, outcome: SyncOutcome, sink: &dyn EventSink) -> Next {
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
        Self::settle(&mut inner, sink);
        next
    }

    /// Sync now: hold an idle library for the sync, or defer it until the library's jobs end.
    /// A library with an open sync conflict refuses it (a conflict nobody has seen yet is read
    /// from its session file first).
    pub fn begin_manual_sync(&self, root: &str, sink: &dyn EventSink) -> ManualSync {
        let mut inner = self.lock();
        if Self::hold_open_conflicts(&mut inner, Some(root), None) {
            Self::settle(&mut inner, sink);
        }
        if inner.sched.is_conflicted(root) {
            return ManualSync::Refused(
                "This library has a sync conflict. Continue or Abort the sync first, then Sync now."
                    .to_string(),
            );
        }
        let begun = inner.sched.begin_sync(root, SyncKind::Manual);
        let running = inner.sched.running_in_library(root);
        Self::settle(&mut inner, sink);
        if begun {
            ManualSync::Begun
        } else {
            ManualSync::Deferred { running }
        }
    }

    /// Continue or Abort ended the conflict: release the library.
    pub fn conflict_resolved(&self, root: &str, sink: &dyn EventSink) -> Next {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, None, Some(root));
        let mut next = Next {
            launch: inner.sched.conflict_resolved(root),
            syncs: Vec::new(),
        };
        let ready = inner.sched.release_ready();
        next.launch.extend(ready.release);
        next.syncs.extend(ready.syncs);
        Self::settle(&mut inner, sink);
        next
    }

    /// Any sync reported a conflict: pause the library.
    pub fn hold_for_conflict(&self, root: &str, sink: &dyn EventSink) {
        let mut inner = self.lock();
        inner.sched.hold_for_conflict(root);
        Self::settle(&mut inner, sink);
    }

    /// The conflict session file is the hold signal (Q39): hold a library that has one and is
    /// not held already. A sync in flight is left to report its own outcome.
    pub fn refresh_conflict_hold(&self, root: &str, sink: &dyn EventSink) {
        if !conflict_session_exists(root) {
            return;
        }
        let mut inner = self.lock();
        if Self::hold_open_conflicts(&mut inner, Some(root), None) {
            Self::settle(&mut inner, sink);
        }
    }

    /// A worker call that runs in `root` returned. A grading or card commit syncs after it
    /// commits, and a conflict there reports on the worker's stderr, not in its result, so
    /// besides a result that carries the conflict, the session file is read (Q39): the library
    /// is held either way, before the next job could start in it.
    pub fn note_worker_result(
        &self,
        root: &str,
        result: &Result<serde_json::Value, String>,
        sink: &dyn EventSink,
    ) {
        match result {
            Ok(value) if crate::worker::reports_sync_conflict(value) => {
                self.hold_for_conflict(root, sink)
            }
            _ => self.refresh_conflict_hold(root, sink),
        }
    }

    /// The sync state of every library in `roots`, plus any other library whose state is not
    /// idle or that has a job running (a library whose jobs only wait reads as idle and is left
    /// out; the UI treats a missing row as idle): what `arbor://sync-state` last said,
    /// asked for. The UI subscribes after app setup, so the event that held a library with an
    /// open conflict at startup is lost; this is how it learns the current state. A conflict
    /// session nobody has looked at yet is read first.
    pub fn sync_states(&self, roots: &[String], sink: &dyn EventSink) -> Vec<SyncStateRow> {
        let mut inner = self.lock();
        let mut changed = false;
        for root in roots {
            changed |= Self::hold_open_conflicts(&mut inner, Some(root), None);
        }
        if changed {
            Self::settle(&mut inner, sink);
        }
        let row = |inner: &HubInner, root: &str| SyncStateRow {
            root: root.to_string(),
            state: inner.sched.sync_state(root).as_str().to_string(),
            running: inner.sched.running_in_library(root),
        };
        let mut rows: Vec<SyncStateRow> = Vec::new();
        for root in roots {
            if !rows.iter().any(|r| &r.root == root) {
                rows.push(row(&inner, root));
            }
        }
        for root in inner.sched.known_roots() {
            if rows.iter().any(|r| r.root == root) {
                continue;
            }
            let extra = row(&inner, &root);
            if extra.state != SyncState::Idle.as_str() || extra.running > 0 {
                rows.push(extra);
            }
        }
        rows
    }

    /// Continue and Abort run only while the library is held for a conflict and none of its
    /// jobs still run.
    pub fn check_conflict_action(&self, root: &str) -> Result<(), String> {
        let inner = self.lock();
        if !inner.sched.is_conflicted(root) {
            return Err("This library has no sync conflict to resolve.".to_string());
        }
        let running = inner.sched.running_in_library(root);
        if running > 0 {
            return Err(format!(
                "{running} job(s) are still running in this library. Resolve the conflict when they finish."
            ));
        }
        Ok(())
    }

    /// Cancel a job by id: a waiting one leaves the queue, a running one is for the caller to
    /// signal. After a dequeue the scheduler catches up (`Next` of the same call).
    pub fn cancel(&self, id: &str, sink: &dyn EventSink) -> (CancelOutcome, Next) {
        let mut inner = self.lock();
        if let Some(ticket) = inner.sched.cancel_queued(id) {
            Self::hold_open_conflicts(&mut inner, None, None);
            let ready = inner.sched.release_ready();
            Self::settle(&mut inner, sink);
            let next = Next {
                launch: ready.release,
                syncs: ready.syncs,
            };
            return (CancelOutcome::Dequeued(ticket), next);
        }
        let outcome = match inner.sched.running_ticket(id) {
            Some(ticket) => CancelOutcome::Running(ticket),
            None => CancelOutcome::Unknown,
        };
        (outcome, Next::default())
    }

    /// Cancel a waiting job completely: out of the queue, row `cancelled`, `job-finished`
    /// emitted. `None` when the job is not waiting (it may have started a moment ago).
    pub fn cancel_queued_job(&self, id: &str, sink: &dyn EventSink) -> Option<Next> {
        let (outcome, next) = self.cancel(id, sink);
        let CancelOutcome::Dequeued(ticket) = outcome else {
            return None;
        };
        end_queued_job(&ticket, sink);
        Some(next)
    }

    /// Every waiting job, in queue order.
    pub fn queued_tickets(&self) -> Vec<JobTicket> {
        self.read(|s| s.queued())
    }

    /// The cap changed (Settings): raising it may start jobs.
    pub fn set_cap(&self, cap: usize, sink: &dyn EventSink) -> Next {
        let mut inner = self.lock();
        Self::hold_open_conflicts(&mut inner, None, None);
        let mut next = Next {
            launch: inner.sched.set_cap(cap),
            syncs: Vec::new(),
        };
        let ready = inner.sched.release_ready();
        next.launch.extend(ready.release);
        next.syncs.extend(ready.syncs);
        Self::settle(&mut inner, sink);
        next
    }

    /// First look at a library this session: remove a marker a crash left behind, hold the
    /// library if it has an open sync conflict (Q34, Q39), and run the sync a UI commit left
    /// owed when Arbor quit before it could (Q33). The caller advances the returned `Next`.
    pub fn startup_library(&self, root: &str, sink: &dyn EventSink) -> Next {
        {
            let mut inner = self.lock();
            let running = inner.sched.running_in_library(root);
            inner.markers.crash_cleanup(root, running);
        }
        self.refresh_conflict_hold(root, sink);
        let mut inner = self.lock();
        let next = Self::read_sync_owed_marker(&mut inner, root);
        Self::settle(&mut inner, sink);
        next
    }

    /// End the stale `running` and `queued` rows of a library, sparing every job this process
    /// owns, under the scheduler lock so a job being started is not mistaken for one of them.
    /// The first call for a library also removes a jobs-running marker a crash left (Q41).
    pub fn reconcile_library(&self, root: &Path) -> Result<usize, String> {
        let mut inner = self.lock();
        let root_str = root.to_string_lossy().into_owned();
        let running = inner.sched.running_in_library(&root_str);
        inner.markers.crash_cleanup(&root_str, running);
        let running_ids = inner.sched.running_ids();
        let queued_ids: Vec<String> = inner.sched.queued().into_iter().map(|t| t.id).collect();
        reconcile_library_live(root, &running_ids, &queued_ids, inner.sched.app_started_at())
    }
}

/// The `operation` the UI reads in `job-finished`: Update jobs are `update`, study jobs `generate`.
pub fn operation_for(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Update => "update",
        JobKind::Study => "generate",
    }
}

/// A waiting job was cancelled: its row ends `cancelled` and the UI hears `job-finished`.
fn end_queued_job(ticket: &JobTicket, sink: &dyn EventSink) {
    let root = ticket.scope.root();
    if let Err(error) = finish_job(Path::new(root), &ticket.id, JobStatus::Cancelled, 0, None) {
        eprintln!("could not end cancelled job {}: {error}", ticket.id);
    }
    sink.send(
        "arbor://job-finished",
        job_finished_payload(
            &ticket.id,
            JobStatus::Cancelled,
            None,
            operation_for(ticket.kind),
            root,
        ),
    );
}

pub fn ensure_db(knowledge_root: &Path) -> Result<(), String> {
    db::open(knowledge_root).map(|_| ())
}

/// A row for a job that is starting right now.
#[cfg(test)]
pub fn create_job(
    knowledge_root: &Path,
    trigger: JobTrigger,
    model_id: &str,
    plan_json: &str,
) -> Result<String, String> {
    create_job_with_status(knowledge_root, trigger, model_id, plan_json, JobStatus::Running)
}

/// A row for a job in `status`: `Queued` when the scheduler could not start it yet,
/// `Running` when it starts at once. A queued row's `started_at` is its selection time
/// until `mark_started` resets it.
pub fn create_job_with_status(
    knowledge_root: &Path,
    trigger: JobTrigger,
    model_id: &str,
    plan_json: &str,
    status: JobStatus,
) -> Result<String, String> {
    let conn = db::open(knowledge_root)?;
    let id = new_job_id();
    let started_at = now_stamp();
    conn.execute(
        "INSERT INTO jobs (id, knowledge_root, status, trigger_kind, model_id, plan_json, started_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            knowledge_root.to_string_lossy(),
            status.as_str(),
            trigger.as_str(),
            model_id,
            plan_json,
            started_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(id)
}

/// A queued job's worker is about to launch: the row becomes `running` and its
/// `started_at` becomes now. A row that is no longer `queued` (already finished or
/// cancelled) is left as it is.
pub fn mark_started(knowledge_root: &Path, job_id: &str) -> Result<(), String> {
    let conn = db::open(knowledge_root)?;
    conn.execute(
        "UPDATE jobs SET status = ?1, started_at = ?2 WHERE id = ?3 AND status = ?4",
        params![
            JobStatus::Running.as_str(),
            now_stamp(),
            job_id,
            JobStatus::Queued.as_str(),
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn append_event(knowledge_root: &Path, job_id: &str, line: &str) -> Result<(), String> {
    let conn = db::open(knowledge_root)?;
    conn.execute(
        "INSERT INTO job_events (job_id, line, created_at) VALUES (?1, ?2, ?3)",
        params![job_id, line, now_stamp()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn finish_job(
    knowledge_root: &Path,
    job_id: &str,
    status: JobStatus,
    exit_code: i32,
    error_summary: Option<String>,
) -> Result<(), String> {
    let conn = db::open(knowledge_root)?;
    conn.execute(
        "UPDATE jobs SET status = ?1, finished_at = ?2, exit_code = ?3, error_summary = ?4
         WHERE id = ?5",
        params![
            status.as_str(),
            now_stamp(),
            exit_code,
            error_summary,
            job_id,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Shown as the error of a job whose app closed before the job finished.
pub const ARBOR_CLOSED_SUMMARY: &str = "Arbor closed before this job finished";

fn has_cancelled_event(conn: &Connection, job_id: &str) -> bool {
    let Ok(mut stmt) = conn
        .prepare("SELECT line FROM job_events WHERE job_id = ?1 AND line LIKE '%cancelled%'")
    else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![job_id], |row| row.get::<_, String>(0)) else {
        return false;
    };
    let found = rows.flatten().any(|line| {
        serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|value| value.get("type").and_then(|t| t.as_str()).map(str::to_string))
            .as_deref()
            == Some("cancelled")
    });
    found
}

/// Shown as the summary of a queued job that never started because the app closed.
pub const ARBOR_CLOSED_NOT_STARTED_SUMMARY: &str = "Not started: Arbor was closed";

/// End every `running` or `queued` row left by an app that closed: those started
/// before this process (`app_started_at`, epoch seconds) other than the active job.
/// A `running` row whose events include `cancelled` ends Cancelled, any other Failed,
/// both with "Arbor closed before this job finished". A `queued` row never started: it
/// ends Cancelled with "Not started: Arbor was closed". Returns how many rows it ended.
#[cfg(test)]
pub fn reconcile_stale_jobs(
    conn: &Connection,
    active_job_id: Option<&str>,
    app_started_at: i64,
) -> usize {
    let running: Vec<String> = active_job_id.map(str::to_string).into_iter().collect();
    reconcile_stale_jobs_live(conn, &running, &[], app_started_at)
}

/// `reconcile_stale_jobs` for a scheduler that can run several jobs at once: every id
/// in `running_ids` or `queued_ids` is still owned by this process and is left alone.
pub fn reconcile_stale_jobs_live(
    conn: &Connection,
    running_ids: &[String],
    queued_ids: &[String],
    app_started_at: i64,
) -> usize {
    let stale: Vec<(String, String)> = match conn
        .prepare(
            "SELECT id, status FROM jobs
             WHERE status IN ('running', 'queued') AND CAST(started_at AS INTEGER) < ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![app_started_at], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map(|rows| rows.flatten().collect())
        }) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("could not look for stale jobs: {error}");
            return 0;
        }
    };
    let mut ended = 0;
    for (id, status) in stale {
        if running_ids.contains(&id) || queued_ids.contains(&id) {
            continue;
        }
        let result = if status == JobStatus::Queued.as_str() {
            conn.execute(
                "UPDATE jobs SET status = ?1, finished_at = ?2, error_summary = ?3
                 WHERE id = ?4 AND status = 'queued'",
                params![
                    JobStatus::Cancelled.as_str(),
                    now_stamp(),
                    ARBOR_CLOSED_NOT_STARTED_SUMMARY,
                    id
                ],
            )
        } else {
            let ended_as = if has_cancelled_event(conn, &id) {
                JobStatus::Cancelled
            } else {
                JobStatus::Failed
            };
            conn.execute(
                "UPDATE jobs SET status = ?1, finished_at = ?2, error_summary = ?3
                 WHERE id = ?4 AND status = 'running'",
                params![ended_as.as_str(), now_stamp(), ARBOR_CLOSED_SUMMARY, id],
            )
        };
        match result {
            Ok(changed) => ended += changed,
            Err(error) => eprintln!("could not end stale job {id}: {error}"),
        }
    }
    ended
}

/// `reconcile_stale_jobs` for one library, opened by root.
#[cfg(test)]
pub fn reconcile_library(
    knowledge_root: &Path,
    active_job_id: Option<&str>,
    app_started_at: i64,
) -> Result<usize, String> {
    let conn = db::open(knowledge_root)?;
    Ok(reconcile_stale_jobs(&conn, active_job_id, app_started_at))
}

/// `reconcile_library` for the scheduler: its running and queued job ids are spared.
pub fn reconcile_library_live(
    knowledge_root: &Path,
    running_ids: &[String],
    queued_ids: &[String],
    app_started_at: i64,
) -> Result<usize, String> {
    let conn = db::open(knowledge_root)?;
    Ok(reconcile_stale_jobs_live(
        &conn,
        running_ids,
        queued_ids,
        app_started_at,
    ))
}

pub fn list_jobs(knowledge_root: &Path, limit: u32) -> Result<Vec<JobSummary>, String> {
    let conn = db::open(knowledge_root)?;
    list_jobs_conn(&conn, limit)
}

fn list_jobs_conn(conn: &Connection, limit: u32) -> Result<Vec<JobSummary>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, status, trigger_kind, plan_json, model_id, started_at, finished_at, error_summary, exit_code
             FROM jobs ORDER BY started_at DESC LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit], |row| {
            let trigger_kind: String = row.get(2)?;
            let plan_json: String = row.get(3)?;
            let (course, digests) = scope_from_plan(&trigger_kind, &plan_json);
            Ok(JobSummary {
                id: row.get(0)?,
                status: row.get(1)?,
                trigger_kind: trigger_kind.clone(),
                skill: skill_from_plan(&trigger_kind, &plan_json),
                model_id: row.get(4)?,
                started_at: row.get(5)?,
                finished_at: row.get(6)?,
                error_summary: row.get(7)?,
                exit_code: row.get(8)?,
                course,
                digests,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn job_events(knowledge_root: &Path, job_id: &str) -> Result<Vec<JobEventRow>, String> {
    let conn = db::open(knowledge_root)?;
    let mut stmt = conn
        .prepare(
            "SELECT line, created_at FROM job_events WHERE job_id = ?1 ORDER BY id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![job_id], |row| {
            Ok(JobEventRow {
                line: row.get(0)?,
                created_at: row.get(1)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn resolve_terminal_status(
    line: &str,
    exit_code: i32,
    provider_label: &str,
) -> (JobStatus, Option<String>) {
    let auth_fallback = || format!("{provider_label} is not authenticated");
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
        if value.get("type").and_then(|t| t.as_str()) == Some("cancelled") {
            return (JobStatus::Cancelled, None);
        }
        if value.get("type").and_then(|t| t.as_str()) == Some("auth_failed") {
            let reason = value
                .get("reason")
                .and_then(|r| r.as_str())
                .map(str::to_string)
                .unwrap_or_else(auth_fallback);
            return (JobStatus::Failed, Some(reason));
        }
        if value.get("type").and_then(|t| t.as_str()) == Some("error") {
            let message = value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("worker error")
                .to_string();
            return (JobStatus::Failed, Some(message));
        }
    }
    if exit_code == 3 {
        return (JobStatus::Failed, Some(auth_fallback()));
    }
    if exit_code != 0 {
        return (
            JobStatus::Failed,
            Some(format!("worker exited with code {exit_code}")),
        );
    }
    (JobStatus::Succeeded, None)
}

/// Job summary for a `skill_failed` event, used when the worker then exits nonzero.
/// Without it the Jobs row only says "worker exited with code 1".
pub fn skill_failure_summary(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|t| t.as_str()) != Some("skill_failed") {
        return None;
    }
    let skill = value.get("skill").and_then(|s| s.as_str()).unwrap_or("skill");
    Some(match value.get("message").and_then(|m| m.as_str()) {
        Some(message) if !message.trim().is_empty() => {
            format!("Study {skill} failed: {}", message.trim())
        }
        _ => format!("Study {skill} failed"),
    })
}

/// A nonzero exit without its own summary takes the last skill failure instead.
pub fn prefer_skill_failure(
    resolved: (JobStatus, Option<String>),
    exit_code: i32,
    skill_failure: Option<String>,
) -> (JobStatus, Option<String>) {
    match (resolved, skill_failure) {
        ((JobStatus::Failed, _), Some(summary)) if exit_code != 0 && exit_code != 3 => {
            (JobStatus::Failed, Some(summary))
        }
        (resolved, _) => resolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("arbor-jobs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn create_list_and_finish_job() {
        let root = temp_root("lifecycle");
        let id = create_job(&root, JobTrigger::Manual, "gpt-5.6-sol", r#"{"selections":[]}"#)
            .unwrap();
        append_event(&root, &id, r#"{"type":"run_started"}"#).unwrap();
        finish_job(&root, &id, JobStatus::Succeeded, 0, None).unwrap();
        let jobs = list_jobs(&root, 10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].status, "succeeded");
        let events = job_events(&root, &id).unwrap();
        assert_eq!(events.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scope_from_plan_covers_study_update_and_legacy_rows() {
        // Study job: course and digests come straight from the plan.
        let study = r#"{"course":"Cell Biology","skill":"flashcards","force":false,"digests":["Cell Biology/digests/a.md","Cell Biology/digests/b.md"]}"#;
        let (course, digests) = scope_from_plan("study", study);
        assert_eq!(course.as_deref(), Some("Cell Biology"));
        assert_eq!(
            digests,
            Some(vec![
                "Cell Biology/digests/a.md".to_string(),
                "Cell Biology/digests/b.md".to_string()
            ])
        );

        // Study job over the whole class: no digests.
        let full = r#"{"course":"Genetics","skill":"quiz","force":true,"digests":[]}"#;
        let (course, digests) = scope_from_plan("study", full);
        assert_eq!(course.as_deref(), Some("Genetics"));
        assert_eq!(digests, None);

        // Update job inside one class: that class, with the source paths.
        let one = r#"{"selections":[{"path":"Cell Biology/week1.pdf","ranges":null},{"path":"Cell Biology/Unit 2/week2.pdf","ranges":[[1,3]]}]}"#;
        let (course, digests) = scope_from_plan("manual", one);
        assert_eq!(course.as_deref(), Some("Cell Biology"));
        assert_eq!(
            digests,
            Some(vec![
                "Cell Biology/week1.pdf".to_string(),
                "Cell Biology/Unit 2/week2.pdf".to_string()
            ])
        );

        // Update job across classes: no single class.
        let many = r#"{"selections":[{"path":"Cell Biology/a.pdf"},{"path":"Genetics/b.pdf"}]}"#;
        let (course, digests) = scope_from_plan("watch", many);
        assert_eq!(course, None);
        assert_eq!(digests.map(|d| d.len()), Some(2));

        // Legacy rows without the keys, an embed job and bad JSON give null.
        assert_eq!(scope_from_plan("manual", r#"{"selections":[]}"#), (None, None));
        assert_eq!(scope_from_plan("manual", r#"{"op":"embed"}"#), (None, None));
        assert_eq!(scope_from_plan("study", "{}"), (None, None));
        assert_eq!(scope_from_plan("manual", "not json"), (None, None));
    }

    #[test]
    fn list_jobs_returns_scope_for_study_and_update_rows() {
        let root = temp_root("scope");
        create_job(
            &root,
            JobTrigger::Study,
            "m",
            r#"{"course":"Cell Biology","skill":"quiz","force":false,"digests":["Cell Biology/digests/a.md"]}"#,
        )
        .unwrap();
        create_job(&root, JobTrigger::Manual, "m", r#"{"selections":[{"path":"Genetics/a.pdf"}]}"#)
            .unwrap();
        create_job(&root, JobTrigger::Manual, "m", r#"{"selections":[]}"#).unwrap();
        let jobs = list_jobs(&root, 10).unwrap();
        assert_eq!(jobs.len(), 3);
        let courses: Vec<Option<&str>> = jobs.iter().map(|j| j.course.as_deref()).collect();
        assert!(courses.contains(&Some("Cell Biology")));
        assert!(courses.contains(&Some("Genetics")));
        assert!(courses.contains(&None));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_terminal_status_maps_cancelled() {
        let (status, _) = resolve_terminal_status(r#"{"type":"cancelled"}"#, 0, "Codex");
        assert_eq!(status, JobStatus::Cancelled);
    }

    #[test]
    fn resolve_terminal_status_exit_code_3_uses_provider_label() {
        let (status, summary) = resolve_terminal_status("", 3, "Grok");
        assert_eq!(status, JobStatus::Failed);
        assert_eq!(summary.as_deref(), Some("Grok is not authenticated"));
    }

    #[test]
    fn resolve_terminal_status_auth_failed_without_reason_uses_provider_label() {
        let (status, summary) =
            resolve_terminal_status(r#"{"type":"auth_failed"}"#, 0, "Claude");
        assert_eq!(status, JobStatus::Failed);
        assert_eq!(summary.as_deref(), Some("Claude is not authenticated"));
    }

    #[test]
    fn skill_failure_becomes_the_summary_on_nonzero_exit() {
        let event: serde_json::Value = serde_json::from_str(
            r#"{"type":"skill_failed","skill":"diagrams","message":"Codex is rate limited (HTTP 429).","kind":"rate_limited"}"#,
        )
        .unwrap();
        let failure = skill_failure_summary(&event);
        assert_eq!(
            failure.as_deref(),
            Some("Study diagrams failed: Codex is rate limited (HTTP 429).")
        );
        let resolved = resolve_terminal_status(r#"{"type":"worker_exit"}"#, 1, "Codex");
        let (status, summary) = prefer_skill_failure(resolved, 1, failure.clone());
        assert_eq!(status, JobStatus::Failed);
        assert_eq!(summary, failure);
    }

    #[test]
    fn skill_failure_does_not_fail_a_successful_exit_or_mask_auth() {
        let failure = Some("Study diagrams failed".to_string());
        let ok = prefer_skill_failure(resolve_terminal_status("", 0, "Codex"), 0, failure.clone());
        assert_eq!(ok, (JobStatus::Succeeded, None));
        let auth = prefer_skill_failure(resolve_terminal_status("", 3, "Grok"), 3, failure);
        assert_eq!(auth.1.as_deref(), Some("Grok is not authenticated"));
        let other: serde_json::Value = serde_json::from_str(r#"{"type":"skill_done"}"#).unwrap();
        assert_eq!(skill_failure_summary(&other), None);
    }

    #[test]
    fn watch_trigger_persists_kind() {
        let root = temp_root("watch-trigger");
        let id = create_job(&root, JobTrigger::Watch, "gpt-5.6-sol", r#"{"selections":[]}"#)
            .unwrap();
        let jobs = list_jobs(&root, 10).unwrap();
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].trigger_kind, "watch");
        assert_eq!(JobTrigger::from_arg(Some("watch")).as_str(), "watch");
        assert_eq!(JobTrigger::from_arg(None).as_str(), "manual");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn study_trigger_persists_kind() {
        let root = temp_root("study-trigger");
        let id = create_job(
            &root,
            JobTrigger::Study,
            "fake",
            r#"{"course":"Biology","skill":"flashcards","force":false}"#,
        )
        .unwrap();
        let jobs = list_jobs(&root, 10).unwrap();
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].trigger_kind, "study");
        assert_eq!(jobs[0].skill.as_deref(), Some("flashcards"));
        assert_eq!(JobTrigger::from_arg(Some("study")), JobTrigger::Study);
        let _ = fs::remove_dir_all(&root);
    }

    /// A job row as left behind by an app that closed: `running`, started at `started_at`.
    fn stale_job(root: &Path, started_at: &str, events: &[&str]) -> String {
        let id = create_job(root, JobTrigger::Manual, "m", r#"{"selections":[]}"#).unwrap();
        db::open(root)
            .unwrap()
            .execute(
                "UPDATE jobs SET started_at = ?1 WHERE id = ?2",
                params![started_at, id],
            )
            .unwrap();
        for line in events {
            append_event(root, &id, line).unwrap();
        }
        id
    }

    fn job_by_id(root: &Path, id: &str) -> JobSummary {
        list_jobs(root, 50)
            .unwrap()
            .into_iter()
            .find(|job| job.id == id)
            .unwrap()
    }

    #[test]
    fn reconcile_ends_a_stale_running_job_with_a_cancelled_event_as_cancelled() {
        let root = temp_root("reconcile-cancelled");
        let id = stale_job(
            &root,
            "1000",
            &[
                r#"{"type":"run_started"}"#,
                r#"{"type":"cancelled","after_sources":1}"#,
                r#"{"type":"course_synthesis_started"}"#,
            ],
        );
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 1);

        let job = job_by_id(&root, &id);
        assert_eq!(job.status, "cancelled");
        assert_eq!(
            job.error_summary.as_deref(),
            Some("Arbor closed before this job finished")
        );
        assert!(job.finished_at.is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_ends_a_stale_running_job_without_a_cancelled_event_as_failed() {
        let root = temp_root("reconcile-failed");
        let plain = stale_job(&root, "1000", &[r#"{"type":"run_started"}"#]);
        let no_events = stale_job(&root, "1500", &[]);
        let mentions = stale_job(
            &root,
            "1600",
            &[r#"{"type":"warning","message":"the word cancelled is only text here"}"#],
        );
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 3);

        for id in [plain, no_events, mentions] {
            let job = job_by_id(&root, &id);
            assert_eq!(job.status, "failed");
            assert_eq!(
                job.error_summary.as_deref(),
                Some("Arbor closed before this job finished")
            );
            assert!(job.finished_at.is_some());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_leaves_the_active_job_and_newer_rows_and_finished_rows_alone() {
        let root = temp_root("reconcile-untouched");
        let active = stale_job(&root, "1000", &[r#"{"type":"run_started"}"#]);
        let newer = stale_job(&root, "2000", &[]);
        let later = stale_job(&root, "2500", &[]);
        let done = stale_job(&root, "900", &[]);
        finish_job(&root, &done, JobStatus::Succeeded, 0, None).unwrap();
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, Some(&active), 2000), 0);

        for id in [&active, &newer, &later] {
            let job = job_by_id(&root, id);
            assert_eq!(job.status, "running", "{id}");
            assert_eq!(job.finished_at, None);
        }
        assert_eq!(job_by_id(&root, &done).status, "succeeded");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_runs_once_and_does_not_rewrite_a_row_it_already_ended() {
        let root = temp_root("reconcile-once");
        let id = stale_job(&root, "1000", &[]);
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 1);
        let first = job_by_id(&root, &id);
        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 0);

        assert_eq!(job_by_id(&root, &id).finished_at, first.finished_at);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_library_ends_stale_rows_for_one_library_root() {
        let root = temp_root("reconcile-library");
        let id = stale_job(&root, "1000", &[r#"{"type":"cancelled"}"#]);

        assert_eq!(reconcile_library(&root, None, 2000).unwrap(), 1);

        assert_eq!(job_by_id(&root, &id).status, "cancelled");
        let _ = fs::remove_dir_all(&root);
    }

    /// A job row waiting in the queue, as left behind by an app that closed.
    fn stale_queued_job(root: &Path, started_at: &str) -> String {
        let id = create_job_with_status(
            root,
            JobTrigger::Manual,
            "m",
            r#"{"selections":[]}"#,
            JobStatus::Queued,
        )
        .unwrap();
        db::open(root)
            .unwrap()
            .execute(
                "UPDATE jobs SET started_at = ?1 WHERE id = ?2",
                params![started_at, id],
            )
            .unwrap();
        id
    }

    #[test]
    fn queued_status_is_named_queued() {
        assert_eq!(JobStatus::Queued.as_str(), "queued");
    }

    #[test]
    fn create_job_keeps_writing_running_rows_and_the_status_variant_writes_queued_ones() {
        let root = temp_root("queued-rows");
        let running = create_job(&root, JobTrigger::Manual, "m", r#"{"selections":[]}"#).unwrap();
        let queued = create_job_with_status(
            &root,
            JobTrigger::Study,
            "m",
            r#"{"course":"Biology","skill":"quiz","force":false}"#,
            JobStatus::Queued,
        )
        .unwrap();
        let direct = create_job_with_status(
            &root,
            JobTrigger::Watch,
            "m",
            r#"{"selections":[]}"#,
            JobStatus::Running,
        )
        .unwrap();

        assert_eq!(job_by_id(&root, &running).status, "running");
        let row = job_by_id(&root, &queued);
        assert_eq!(row.status, "queued");
        assert_eq!(row.trigger_kind, "study");
        assert_eq!(row.skill.as_deref(), Some("quiz"));
        assert_eq!(row.finished_at, None);
        assert_eq!(job_by_id(&root, &direct).status, "running");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mark_started_turns_a_queued_row_running_and_resets_started_at() {
        let root = temp_root("mark-started");
        let id = stale_queued_job(&root, "1000");

        mark_started(&root, &id).unwrap();

        let row = job_by_id(&root, &id);
        assert_eq!(row.status, "running");
        assert!(
            row.started_at.parse::<i64>().unwrap() > 1000,
            "started_at should be reset to now, got {}",
            row.started_at
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mark_started_does_not_revive_a_finished_row() {
        let root = temp_root("mark-started-finished");
        let id = stale_queued_job(&root, "1000");
        finish_job(&root, &id, JobStatus::Cancelled, 0, None).unwrap();

        mark_started(&root, &id).unwrap();

        let row = job_by_id(&root, &id);
        assert_eq!(row.status, "cancelled");
        assert_eq!(row.started_at, "1000");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_ends_a_stale_queued_row_as_cancelled_with_the_not_started_summary() {
        let root = temp_root("reconcile-queued");
        let id = stale_queued_job(&root, "1000");
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 1);

        let row = job_by_id(&root, &id);
        assert_eq!(row.status, "cancelled");
        assert_eq!(row.error_summary.as_deref(), Some("Not started: Arbor was closed"));
        assert!(row.finished_at.is_some());
        assert_eq!(row.exit_code, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_ends_a_running_row_and_a_queued_row_each_with_its_own_summary() {
        let root = temp_root("reconcile-both");
        let running = stale_job(&root, "1000", &[r#"{"type":"run_started"}"#]);
        let queued = stale_queued_job(&root, "1100");
        let conn = db::open(&root).unwrap();

        assert_eq!(reconcile_stale_jobs(&conn, None, 2000), 2);

        assert_eq!(job_by_id(&root, &running).status, "failed");
        assert_eq!(
            job_by_id(&root, &running).error_summary.as_deref(),
            Some("Arbor closed before this job finished")
        );
        assert_eq!(job_by_id(&root, &queued).status, "cancelled");
        assert_eq!(
            job_by_id(&root, &queued).error_summary.as_deref(),
            Some("Not started: Arbor was closed")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_live_spares_every_running_and_queued_id_the_scheduler_still_owns() {
        let root = temp_root("reconcile-live");
        let running = stale_job(&root, "1000", &[]);
        let queued = stale_queued_job(&root, "1100");
        let gone_running = stale_job(&root, "1200", &[]);
        let gone_queued = stale_queued_job(&root, "1300");
        let newer_queued = stale_queued_job(&root, "2500");
        let conn = db::open(&root).unwrap();

        let ended = reconcile_stale_jobs_live(
            &conn,
            &[running.clone()],
            &[queued.clone()],
            2000,
        );

        assert_eq!(ended, 2);
        assert_eq!(job_by_id(&root, &running).status, "running");
        assert_eq!(job_by_id(&root, &queued).status, "queued");
        assert_eq!(job_by_id(&root, &gone_running).status, "failed");
        assert_eq!(job_by_id(&root, &gone_queued).status, "cancelled");
        assert_eq!(job_by_id(&root, &newer_queued).status, "queued");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_library_live_ends_stale_rows_for_one_library_root() {
        let root = temp_root("reconcile-library-live");
        let queued = stale_queued_job(&root, "1000");
        let kept = stale_queued_job(&root, "1100");

        let ended = reconcile_library_live(&root, &[], &[kept.clone()], 2000).unwrap();

        assert_eq!(ended, 1);
        assert_eq!(job_by_id(&root, &queued).status, "cancelled");
        assert_eq!(job_by_id(&root, &kept).status, "queued");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_library_keeps_its_signature_and_also_cancels_stale_queued_rows() {
        let root = temp_root("reconcile-library-queued");
        let id = stale_queued_job(&root, "1000");

        assert_eq!(reconcile_library(&root, None, 2000).unwrap(), 1);

        assert_eq!(job_by_id(&root, &id).status, "cancelled");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn embed_skill_from_manual_plan_json() {
        let root = temp_root("embed-skill");
        let id = create_job(
            &root,
            JobTrigger::Manual,
            "hashed",
            r#"{"op":"embed","force":false}"#,
        )
        .unwrap();
        let jobs = list_jobs(&root, 10).unwrap();
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].trigger_kind, "manual");
        assert_eq!(jobs[0].skill.as_deref(), Some("embed"));
        let _ = fs::remove_dir_all(&root);
    }

    // --- the hub ---------------------------------------------------------------------------

    use crate::job_scheduler::{JobScope, RemoveOnDrop};
    use crate::transport::WorkerTransport;

    #[derive(Default)]
    struct VecSink(Mutex<Vec<(String, serde_json::Value)>>);

    impl EventSink for VecSink {
        fn send(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
    }

    impl VecSink {
        fn all(&self) -> Vec<(String, serde_json::Value)> {
            self.0.lock().unwrap().clone()
        }

        fn events(&self, name: &str) -> Vec<serde_json::Value> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|(event, _)| event == name)
                .map(|(_, payload)| payload.clone())
                .collect()
        }

        fn last_sync_state(&self) -> serde_json::Value {
            self.events("arbor://sync-state").last().cloned().expect("a sync-state event")
        }
    }

    /// A temp library root that looks like a git repo (the markers live under `.git`).
    fn git_root(name: &str) -> PathBuf {
        let root = temp_root(&format!("hub-{name}"));
        fs::create_dir_all(root.join(".git")).unwrap();
        root
    }

    fn root_str(root: &Path) -> String {
        root.to_string_lossy().into_owned()
    }

    fn ticket(id: &str, root: &Path, course: &str, selected_at: u128) -> JobTicket {
        JobTicket {
            id: id.to_string(),
            scope: JobScope::Class {
                root: root_str(root),
                course: course.to_string(),
            },
            selected_at,
            kind: JobKind::Update,
            trigger: JobTrigger::Manual,
        }
    }

    fn update_spec(root: &Path, course: &str) -> LaunchSpec {
        LaunchSpec::Update {
            root: root_str(root),
            model: "m".to_string(),
            provider: "claude".to_string(),
            selections: Vec::new(),
            courses: vec![course.to_string()],
            trigger: JobTrigger::Manual,
            transport: WorkerTransport::Local,
        }
    }

    fn submit(hub: &JobHub, sink: &VecSink, id: &str, root: &Path, course: &str, at: u128) -> Admit {
        hub.submit(ticket(id, root, course, at), update_spec(root, course), sink)
    }

    fn marker(root: &Path) -> PathBuf {
        jobs_running_marker_path(root).unwrap()
    }

    #[test]
    fn hub_the_first_job_writes_the_jobs_running_marker_and_the_last_finish_removes_it() {
        let root = git_root("marker");
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        assert!(!marker(&root).exists());

        assert_eq!(submit(&hub, &sink, "a", &root, "A", 1), Admit::Started);
        assert_eq!(
            fs::read_to_string(marker(&root)).unwrap().trim(),
            std::process::id().to_string(),
            "the marker names this process"
        );
        assert_eq!(submit(&hub, &sink, "b", &root, "B", 2), Admit::Started);

        hub.finish("a", &sink);
        assert!(marker(&root).exists(), "b still runs in the library");
        hub.finish("b", &sink);
        assert!(!marker(&root).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_a_reconcile_keeps_the_jobs_running_marker_while_a_job_runs() {
        let root = git_root("reconcile-running");
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);

        hub.reconcile_library(&root).unwrap();
        hub.reconcile_library(&root).unwrap();

        assert!(marker(&root).exists(), "a Jobs refresh must not delete a running job's marker");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_the_first_reconcile_after_a_crash_removes_the_stale_marker_once() {
        let root = git_root("reconcile-crash");
        let path = marker(&root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "4194300\n").unwrap();
        let hub = JobHub::new(3);

        hub.reconcile_library(&root).unwrap();
        assert!(!path.exists(), "the crash left it; the first reconcile removes it");

        // Cleanup is once per library per process: a later reconcile never touches the file.
        fs::write(&path, "4194300\n").unwrap();
        hub.reconcile_library(&root).unwrap();
        assert!(path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_startup_removes_a_crash_marker_and_holds_a_library_with_a_conflict_session() {
        let root = git_root("startup");
        let path = marker(&root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "4194300\n").unwrap();
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        hub.startup_library(&root_str(&root), &sink);

        assert!(!path.exists());
        assert!(hub.read(|s| s.is_conflicted(&root_str(&root))));
        assert_eq!(submit(&hub, &sink, "a", &root, "A", 1), Admit::Queued { ahead: 0 });
        assert_eq!(sink.last_sync_state()["state"], "conflict");
        let _ = fs::remove_dir_all(&root);
    }

    // --- council C2: a sync-owed marker left across a quit is run at startup ---

    #[test]
    fn hub_startup_runs_the_commit_sync_a_quit_left_owed() {
        let root = git_root("startup-owed");
        let key = root_str(&root);
        let owed = sync_owed_marker_path(&root).unwrap();
        fs::create_dir_all(owed.parent().unwrap()).unwrap();
        // A UI commit deferred its sync during a job, then Arbor quit: both markers stay.
        fs::write(&owed, "1\n").unwrap();
        fs::write(marker(&root), "4194300\n").unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        let next = hub.startup_library(&key, &sink);

        assert_eq!(next.syncs, vec![(key.clone(), SyncKind::Commit)]);
        assert!(next.launch.is_empty());
        assert!(!marker(&root).exists(), "the dead job's marker goes before the sync starts");
        assert_eq!(sink.last_sync_state()["state"], "syncing");
        // The library is held for that sync: a job waits until it ends.
        assert_eq!(submit(&hub, &sink, "a", &root, "A", 1), Admit::Queued { ahead: 0 });
        let after = hub.sync_done(&key, SyncOutcome::Ok, &sink);
        assert_eq!(after.launch.len(), 1);
        assert_eq!(after.launch[0].id, "a");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_startup_has_nothing_to_sync_without_the_marker_or_with_a_conflict_open() {
        let quiet = git_root("startup-quiet");
        let held = conflicted_root("startup-owed-conflict");
        let owed = sync_owed_marker_path(&held).unwrap();
        fs::create_dir_all(owed.parent().unwrap()).unwrap();
        fs::write(&owed, "1\n").unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        assert_eq!(hub.startup_library(&root_str(&quiet), &sink), Next::default());
        // A conflict is open: Continue or Abort comes before any sync (Q39).
        assert_eq!(hub.startup_library(&root_str(&held), &sink), Next::default());
        assert!(hub.read(|s| s.is_conflicted(&root_str(&held))));
        let _ = fs::remove_dir_all(&quiet);
        let _ = fs::remove_dir_all(&held);
    }

    // --- council C1: a job starts only once any sync holding git.lock has finished ---

    fn hold_repo_lock(root: &Path) -> fs::File {
        let path = repo_lock_path(root).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .unwrap();
        file.lock().unwrap();
        file
    }

    #[test]
    fn launch_waits_for_a_sync_that_holds_the_repo_lock_and_goes_on_once_it_is_released() {
        let root = git_root("repo-lock-wait");
        let holder = hold_repo_lock(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter_root = root.clone();
        let waiter = std::thread::spawn(move || {
            wait_for_repo_lock(&waiter_root);
            tx.send(()).unwrap();
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(400)).is_err(),
            "a job may not start while a sync holds git.lock"
        );
        holder.unlock().unwrap();
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "the launch goes on once the sync lets go"
        );
        waiter.join().unwrap();
        // It only waits its turn: the lock is free again for the job's own commits.
        let next = fs::OpenOptions::new().read(true).write(true).open(repo_lock_path(&root).unwrap()).unwrap();
        assert!(next.try_lock().is_ok(), "the launch must not keep git.lock");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_creates_a_missing_lock_file_and_never_waits_for_a_folder_that_is_not_a_repo() {
        let root = git_root("repo-lock-create");
        wait_for_repo_lock(&root);
        assert!(repo_lock_path(&root).unwrap().is_file(), "the worker flocks the same file");

        let plain = temp_root("repo-lock-plain");
        wait_for_repo_lock(&plain);
        assert!(!plain.join(".git").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn hub_refresh_conflict_hold_reads_the_session_file_but_not_during_a_running_sync() {
        let root = git_root("refresh");
        fs::create_dir_all(root.join(".arbor")).unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        let key = root_str(&root);

        hub.refresh_conflict_hold(&key, &sink);
        assert!(!hub.read(|s| s.is_conflicted(&key)), "no session file, no hold");

        assert_eq!(hub.begin_manual_sync(&key, &sink), ManualSync::Begun);
        // The sync itself writes the session file when it conflicts.
        fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
        hub.refresh_conflict_hold(&key, &sink);
        assert!(!hub.read(|s| s.is_conflicted(&key)), "the running sync reports its own outcome");

        hub.sync_done(&key, SyncOutcome::Ok, &sink);
        hub.refresh_conflict_hold(&key, &sink);
        assert!(hub.read(|s| s.is_conflicted(&key)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_finish_reads_the_workers_sync_owed_marker_and_syncs_the_idle_library() {
        let root = git_root("owed-marker");
        let owed = sync_owed_marker_path(&root).unwrap();
        fs::create_dir_all(owed.parent().unwrap()).unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        // A UI commit during the job deferred its sync and left the marker (Q33).
        fs::write(&owed, "1\n").unwrap();

        let next = hub.finish("a", &sink);

        assert_eq!(next.syncs, vec![(root_str(&root), SyncKind::Commit)]);
        assert!(!marker(&root).exists(), "the jobs marker is gone before the sync starts");
        assert_eq!(sink.last_sync_state()["state"], "syncing");
        let after = hub.sync_done(&root_str(&root), SyncOutcome::Ok, &sink);
        assert_eq!(after, Next::default());
        assert_eq!(sink.last_sync_state()["state"], "idle");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_a_library_that_stays_busy_does_not_sync_on_the_owed_marker() {
        let root = git_root("owed-busy");
        let owed = sync_owed_marker_path(&root).unwrap();
        fs::create_dir_all(owed.parent().unwrap()).unwrap();
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        assert_eq!(submit(&hub, &sink, "a2", &root, "A", 2), Admit::Queued { ahead: 0 });
        fs::write(&owed, "1\n").unwrap();

        let next = hub.finish("a", &sink);

        assert_eq!(next.launch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["a2"]);
        assert!(next.syncs.is_empty(), "a2 runs in the library: the sync waits for it");
        assert!(marker(&root).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_sync_now_defers_while_jobs_run_and_runs_when_the_last_one_finishes() {
        let root = git_root("sync-now-defer");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        submit(&hub, &sink, "b", &root, "B", 2);

        assert_eq!(hub.begin_manual_sync(&key, &sink), ManualSync::Deferred { running: 2 });
        let state = sink.last_sync_state();
        assert_eq!(state["root"], key.as_str(), "sync-state names its library");
        assert_eq!(state["state"], "queued");
        assert_eq!(state["running"], 2);

        assert!(hub.finish("a", &sink).syncs.is_empty());
        let last = hub.finish("b", &sink);
        assert_eq!(last.syncs, vec![(key.clone(), SyncKind::Manual)]);
        assert_eq!(sink.last_sync_state()["state"], "syncing");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_a_manual_sync_conflict_on_an_idle_library_holds_it_and_allows_continue_and_abort() {
        let root = git_root("sync-now-conflict");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        assert!(hub.check_conflict_action(&key).is_err(), "nothing to resolve yet");
        assert_eq!(hub.begin_manual_sync(&key, &sink), ManualSync::Begun);
        assert_eq!(sink.last_sync_state()["state"], "syncing");

        assert_eq!(hub.sync_done(&key, SyncOutcome::Conflict, &sink), Next::default());
        assert_eq!(sink.last_sync_state()["state"], "conflict");
        assert_eq!(sink.last_sync_state()["root"], key.as_str());
        assert!(hub.check_conflict_action(&key).is_ok(), "Continue and Abort may run");

        // A job started now waits for the conflict.
        assert_eq!(submit(&hub, &sink, "a", &root, "A", 1), Admit::Queued { ahead: 0 });
        assert_eq!(sink.events("arbor://job-queued").len(), 1);

        let next = hub.conflict_resolved(&key, &sink);
        assert_eq!(next.launch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(sink.last_sync_state()["running"], 1);
        assert!(hub.check_conflict_action(&key).is_err(), "resolved: nothing to resolve");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_continue_and_abort_are_refused_while_the_librarys_jobs_still_run() {
        let root = git_root("conflict-running");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        hub.hold_for_conflict(&key, &sink);

        let error = hub.check_conflict_action(&key).unwrap_err();
        assert!(error.contains("1 job"), "{error}");

        hub.finish("a", &sink);
        assert!(hub.check_conflict_action(&key).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_submit_queued_announces_the_job_with_its_root_class_kind_and_trigger() {
        let root = git_root("queued-event");
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        submit(&hub, &sink, "a1", &root, "Bio", 1);
        assert!(sink.events("arbor://job-queued").is_empty(), "a started job is not queued");

        assert_eq!(submit(&hub, &sink, "a2", &root, "Bio", 2), Admit::Queued { ahead: 0 });

        let queued = sink.events("arbor://job-queued");
        assert_eq!(
            queued,
            vec![serde_json::json!({
                "job_id": "a2",
                "root": root_str(&root),
                "course": "Bio",
                "kind": "update",
                "trigger": "manual",
            })]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_cancel_queued_job_ends_the_row_cancelled_and_emits_job_finished() {
        let root = temp_root("hub-cancel-queued");
        fs::create_dir_all(root.join(".git")).unwrap();
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        submit(&hub, &sink, "running", &root, "A", 1);
        let queued_id =
            create_job_with_status(&root, JobTrigger::Manual, "m", r#"{"selections":[]}"#, JobStatus::Queued)
                .unwrap();
        assert_eq!(
            submit(&hub, &sink, &queued_id, &root, "A", 2),
            Admit::Queued { ahead: 0 }
        );

        let next = hub.cancel_queued_job(&queued_id, &sink).expect("it was waiting");

        assert_eq!(next, Next::default());
        assert_eq!(job_by_id(&root, &queued_id).status, "cancelled");
        assert_eq!(
            sink.events("arbor://job-finished"),
            vec![serde_json::json!({
                "job_id": queued_id,
                "status": "cancelled",
                "summary": null,
                "operation": "update",
                "root": root_str(&root),
            })]
        );
        assert!(hub.take_spec(&queued_id).is_none(), "the launch payload is dropped");
        assert!(hub.queued_tickets().is_empty());
        assert!(
            hub.cancel_queued_job("running", &sink).is_none(),
            "a running job is not cancelled here"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_complete_job_ends_the_row_frees_the_slot_and_emits_the_exit_line_before_job_finished() {
        let root = git_root("complete-job");
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        let running_id =
            create_job(&root, JobTrigger::Manual, "m", r#"{"selections":[]}"#).unwrap();
        submit(&hub, &sink, &running_id, &root, "A", 1);
        assert_eq!(submit(&hub, &sink, "waiting", &root, "B", 2), Admit::Queued { ahead: 0 });
        let ticket = hub.read(|s| s.running_ticket(&running_id)).expect("it runs");

        let next = hub.complete_job(
            &ticket,
            JobStatus::Failed,
            1,
            Some("worker failed"),
            Some("exit 1"),
            &sink,
        );

        assert_eq!(job_by_id(&root, &running_id).status, "failed");
        assert!(hub.read(|s| s.running_ticket(&running_id)).is_none(), "the slot is free");
        assert_eq!(
            next.launch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["waiting"],
            "the waiting job is handed back to launch"
        );
        let names: Vec<String> = sink
            .all()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| name == "arbor://progress" || name == "arbor://job-finished")
            .collect();
        assert_eq!(names.last().map(String::as_str), Some("arbor://job-finished"));
        assert!(names.contains(&"arbor://progress".to_string()));
        assert_eq!(
            sink.events("arbor://job-finished"),
            vec![serde_json::json!({
                "job_id": running_id,
                "status": "failed",
                "summary": "worker failed",
                "operation": "update",
                "root": root_str(&root),
            })]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_cancel_reports_whether_a_job_waited_ran_or_is_unknown() {
        let root = git_root("cancel-outcome");
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        submit(&hub, &sink, "b", &root, "B", 2);

        assert!(matches!(hub.cancel("a", &sink).0, CancelOutcome::Running(t) if t.id == "a"));
        assert!(matches!(hub.cancel("b", &sink).0, CancelOutcome::Dequeued(t) if t.id == "b"));
        assert_eq!(hub.cancel("nope", &sink).0, CancelOutcome::Unknown);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_sync_done_runs_the_sync_marked_owed_while_the_first_one_ran() {
        let root = git_root("cancel-releases");
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        // A sync runs; a job queues behind it; Sync now is pressed again and the job is cancelled.
        hub.begin_manual_sync(&root_str(&root), &sink);
        submit(&hub, &sink, "a", &root, "A", 1);
        hub.begin_manual_sync(&root_str(&root), &sink); // marks another sync owed on the held library
        let (outcome, _) = hub.cancel("a", &sink);
        assert!(matches!(outcome, CancelOutcome::Dequeued(_)));
        // The first sync is still running; nothing is released until its sync_done.
        let done = hub.sync_done(&root_str(&root), SyncOutcome::Ok, &sink);
        assert_eq!(done.syncs, vec![(root_str(&root), SyncKind::Manual)], "the owed sync begins");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_raising_the_cap_starts_waiting_jobs() {
        let root = git_root("cap");
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        submit(&hub, &sink, "a", &root, "A", 1);
        assert_eq!(submit(&hub, &sink, "b", &root, "B", 2), Admit::Queued { ahead: 0 });

        let next = hub.set_cap(2, &sink);

        assert_eq!(next.launch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
        assert!(marker(&root).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// A library that has a conflict session file on disk (a grading or card commit's sync
    /// conflicted; nothing in the hub has seen it yet).
    fn conflicted_root(name: &str) -> PathBuf {
        let root = git_root(name);
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(root.join(".arbor/sync-conflict.json"), "{\"files\":[\"B/course.md\"]}").unwrap();
        root
    }

    #[test]
    fn hub_a_job_released_by_a_finish_stays_queued_when_its_library_has_an_open_conflict() {
        let x = git_root("conflict-cap-x");
        let l = git_root("conflict-cap-l");
        let key = root_str(&l);
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        assert_eq!(submit(&hub, &sink, "x1", &x, "A", 1), Admit::Started);
        // l1 waits only for the cap. Its library has no job running, so no jobs-running marker:
        // a grading commit there syncs at once, conflicts, and leaves the session file.
        assert_eq!(submit(&hub, &sink, "l1", &l, "B", 2), Admit::Queued { ahead: 0 });
        fs::create_dir_all(l.join(".arbor")).unwrap();
        fs::write(l.join(".arbor/sync-conflict.json"), "{\"files\":[\"B/course.md\"]}").unwrap();

        let next = hub.finish("x1", &sink);

        assert!(next.launch.is_empty(), "l1 must not start in a conflicted library: {next:?}");
        assert!(hub.read(|s| s.is_conflicted(&key)), "the library is held");
        assert_eq!(hub.queued_tickets().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["l1"]);
        let state = sink.events("arbor://sync-state");
        assert!(
            state.iter().any(|e| e["root"] == key.as_str() && e["state"] == "conflict"),
            "the UI hears about the hold: {state:?}"
        );

        // Continue or Abort ends the conflict: the session file goes and l1 starts.
        fs::remove_file(l.join(".arbor/sync-conflict.json")).unwrap();
        let resolved = hub.conflict_resolved(&key, &sink);
        assert_eq!(resolved.launch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["l1"]);
        let _ = fs::remove_dir_all(&x);
        let _ = fs::remove_dir_all(&l);
    }

    #[test]
    fn hub_a_raised_cap_starts_no_job_in_a_library_with_an_open_conflict() {
        let x = git_root("conflict-setcap-x");
        let l = conflicted_root("conflict-setcap-l");
        let hub = JobHub::new(1);
        let sink = VecSink::default();
        assert_eq!(submit(&hub, &sink, "x1", &x, "A", 1), Admit::Started);
        // The hub has not looked at l's session file yet when l1 is submitted behind the cap.
        assert!(matches!(
            hub.submit(ticket("l1", &l, "B", 2), update_spec(&l, "B"), &sink),
            Admit::Queued { .. }
        ));

        let next = hub.set_cap(3, &sink);

        assert!(next.launch.is_empty(), "{next:?}");
        assert!(hub.read(|s| s.is_conflicted(&root_str(&l))));
        let _ = fs::remove_dir_all(&x);
        let _ = fs::remove_dir_all(&l);
    }

    #[test]
    fn hub_a_worker_result_that_reports_a_sync_conflict_holds_the_library() {
        let root = git_root("worker-result");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        // A clean result, an error and a result that is not a sync report hold nothing.
        hub.note_worker_result(&key, &Ok(serde_json::json!({"id": "fc-1"})), &sink);
        hub.note_worker_result(&key, &Err("worker timed out".to_string()), &sink);
        assert!(!hub.read(|s| s.is_conflicted(&key)));

        // An append-card or grading commit whose sync conflicted: the event shape.
        hub.note_worker_result(
            &key,
            &Ok(serde_json::json!({"type": "sync_conflict", "files": ["A/course.md"]})),
            &sink,
        );
        assert!(hub.read(|s| s.is_conflicted(&key)));
        assert_eq!(sink.last_sync_state()["state"], "conflict");
        assert_eq!(sink.last_sync_state()["root"], key.as_str());
        assert_eq!(submit(&hub, &sink, "a", &root, "A", 1), Admit::Queued { ahead: 0 });

        // Resolved: the report shape holds it again.
        hub.conflict_resolved(&key, &sink);
        assert!(!hub.read(|s| s.is_conflicted(&key)));
        hub.finish("a", &sink);
        hub.note_worker_result(
            &key,
            &Ok(serde_json::json!({"ok": false, "action": "conflict", "files": ["A.md"]})),
            &sink,
        );
        assert!(hub.read(|s| s.is_conflicted(&key)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_a_worker_result_notices_a_conflict_session_the_result_did_not_carry() {
        // The worker prints its sync_conflict event on stderr for a UI commit, so the result
        // is the card or the grade; the session file is what is left.
        let root = conflicted_root("worker-result-file");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();

        hub.note_worker_result(&key, &Ok(serde_json::json!({"id": "fc-1"})), &sink);

        assert!(hub.read(|s| s.is_conflicted(&key)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_sync_now_during_a_conflict_is_refused_naming_the_conflict_and_leaves_nothing_owed() {
        let root = git_root("sync-now-refused");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        assert_eq!(hub.begin_manual_sync(&key, &sink), ManualSync::Begun);
        hub.sync_done(&key, SyncOutcome::Conflict, &sink);

        let ManualSync::Refused(message) = hub.begin_manual_sync(&key, &sink) else {
            panic!("Sync now on a library held for a conflict must be refused");
        };
        assert!(message.contains("conflict"), "{message}");
        assert!(message.contains("Continue") && message.contains("Abort"), "{message}");
        assert_eq!(sink.last_sync_state()["state"], "conflict", "still held, not 'queued'");

        // Abort or Continue ends the conflict. The refused Sync now left nothing owed.
        let next = hub.conflict_resolved(&key, &sink);
        assert!(next.syncs.is_empty(), "{next:?}");
        assert_eq!(hub.begin_manual_sync(&key, &sink), ManualSync::Begun);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_sync_now_is_refused_for_a_conflict_the_hub_has_not_seen_and_while_jobs_run() {
        let root = conflicted_root("sync-now-refused-file");
        let key = root_str(&root);
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        assert!(matches!(hub.begin_manual_sync(&key, &sink), ManualSync::Refused(_)));
        assert!(hub.read(|s| s.is_conflicted(&key)), "the session file held the library");

        let busy = git_root("sync-now-refused-busy");
        let busy_key = root_str(&busy);
        submit(&hub, &sink, "a", &busy, "A", 1);
        hub.hold_for_conflict(&busy_key, &sink);
        assert!(
            matches!(hub.begin_manual_sync(&busy_key, &sink), ManualSync::Refused(_)),
            "a conflict is not 'deferred until the jobs finish'"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&busy);
    }

    #[test]
    fn hub_a_remote_watch_trigger_digests_every_new_file_of_every_class() {
        // A remote (SSH) library: its jobs take the whole library, run one at a time, and a
        // remote watch job runs exactly the files it was created with.
        let root = git_root("remote-watch");
        let key = root_str(&root);
        let ssh = WorkerTransport::Ssh {
            host: "h".into(),
            port: 22,
            user: None,
            identity_file: None,
            worker_cmd: "arbor-worker".into(),
            remote_root: "/r".into(),
        };
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        let remote_job = |id: &str, at: u128, trigger: JobTrigger| JobTicket {
            id: id.to_string(),
            scope: JobScope::Library { root: key.clone() },
            selected_at: at,
            kind: JobKind::Update,
            trigger,
        };
        let remote_spec = |course: &str, files: &[&str], trigger: JobTrigger| LaunchSpec::Update {
            root: key.clone(),
            model: "m".to_string(),
            provider: "claude".to_string(),
            selections: files
                .iter()
                .map(|path| Selection { path: (*path).to_string(), ranges: None })
                .collect(),
            courses: vec![course.to_string()],
            trigger,
            transport: ssh.clone(),
        };
        let files = |paths: &[&str]| -> Vec<Selection> {
            paths.iter().map(|path| Selection { path: (*path).to_string(), ranges: None }).collect()
        };
        assert_eq!(
            hub.submit(remote_job("m1", 1, JobTrigger::Manual), remote_spec("A", &["A/m.pdf"], JobTrigger::Manual), &sink),
            Admit::Started
        );
        // The first watch trigger (class A) waits behind the running remote job.
        assert!(!hub.merge_into_queued_watch_job(&key, "A", &files(&["A/old.pdf"])));
        assert!(matches!(
            hub.submit(remote_job("wa", 2, JobTrigger::Watch), remote_spec("A", &["A/old.pdf"], JobTrigger::Watch), &sink),
            Admit::Queued { .. }
        ));

        // Class B's trigger is not skipped: no watch job waits for B.
        assert!(
            !hub.merge_into_queued_watch_job(&key, "B", &files(&["B/new.pdf"])),
            "class B's files must get a job of their own"
        );
        assert!(matches!(
            hub.submit(remote_job("wb", 3, JobTrigger::Watch), remote_spec("B", &["B/new.pdf"], JobTrigger::Watch), &sink),
            Admit::Queued { .. }
        ));

        // Class A fires again with a new file: it joins A's waiting job.
        assert!(hub.merge_into_queued_watch_job(&key, "A", &files(&["A/new.pdf"])));

        // When the remote jobs run, each carries its class's files, the later ones included.
        let plan_of = |id: &str| match hub.take_spec(id) {
            Some(LaunchSpec::Update { selections, courses, trigger, transport, .. }) => {
                let remote = matches!(transport, WorkerTransport::Ssh { .. });
                crate::worker::update_plan_json(
                    &selections,
                    &courses,
                    trigger == JobTrigger::Watch && !remote,
                    &transport,
                )
            }
            _ => panic!("{id} has no update spec"),
        };
        let wa: serde_json::Value = serde_json::from_str(&plan_of("wa")).unwrap();
        assert_eq!(wa["courses"], serde_json::json!(["A"]));
        assert_eq!(
            wa["selections"],
            serde_json::json!([{"path": "A/old.pdf", "ranges": null}, {"path": "A/new.pdf", "ranges": null}])
        );
        let wb: serde_json::Value = serde_json::from_str(&plan_of("wb")).unwrap();
        assert_eq!(wb["selections"], serde_json::json!([{"path": "B/new.pdf", "ranges": null}]));
        // Both are SSH jobs, so each plan says so for the worker (D23, Q188).
        assert_eq!(wa["remote"], serde_json::json!(true));
        assert_eq!(wb["remote"], serde_json::json!(true));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_sync_states_answers_what_a_late_subscriber_missed_at_startup() {
        // A library with an open conflict is held in app setup, before the webview listens: the
        // one arbor://sync-state event is lost, and a refresh never sends an unchanged state
        // again. The UI asks instead (P4's startup banner).
        let held = conflicted_root("states-held");
        let idle = git_root("states-idle");
        let busy = git_root("states-busy");
        let (held_key, idle_key, busy_key) = (root_str(&held), root_str(&idle), root_str(&busy));
        let hub = JobHub::new(3);
        let setup_sink = VecSink::default();
        hub.startup_library(&held_key, &setup_sink);
        assert_eq!(setup_sink.events("arbor://sync-state").len(), 1, "announced once, during setup");
        submit(&hub, &setup_sink, "b1", &busy, "A", 1);
        assert_eq!(hub.begin_manual_sync(&busy_key, &setup_sink), ManualSync::Deferred { running: 1 });

        let late_sink = VecSink::default();
        let rows = hub.sync_states(&[held_key.clone(), idle_key.clone(), busy_key.clone()], &late_sink);

        assert_eq!(
            rows,
            vec![
                SyncStateRow { root: held_key.clone(), state: "conflict".to_string(), running: 0 },
                SyncStateRow { root: idle_key.clone(), state: "idle".to_string(), running: 0 },
                SyncStateRow { root: busy_key.clone(), state: "queued".to_string(), running: 1 },
            ]
        );
        // The row is the event's payload: root, state, running.
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap(),
            serde_json::json!({"root": held_key, "state": "conflict", "running": 0})
        );
        let _ = fs::remove_dir_all(&held);
        let _ = fs::remove_dir_all(&idle);
        let _ = fs::remove_dir_all(&busy);
    }

    #[test]
    fn hub_sync_states_reads_a_conflict_session_the_hub_has_not_seen_and_lists_unlisted_busy_libraries() {
        let unseen = conflicted_root("states-unseen");
        let stray = git_root("states-stray");
        let hub = JobHub::new(3);
        let sink = VecSink::default();
        // A library no longer configured that still has a job running is still reported.
        submit(&hub, &sink, "s1", &stray, "A", 1);

        let rows = hub.sync_states(&[root_str(&unseen)], &sink);

        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!((rows[0].root.as_str(), rows[0].state.as_str()), (root_str(&unseen).as_str(), "conflict"));
        assert_eq!(
            (rows[1].root.clone(), rows[1].state.as_str(), rows[1].running),
            (root_str(&stray), "idle", 1)
        );
        let _ = fs::remove_dir_all(&unseen);
        let _ = fs::remove_dir_all(&stray);
    }

    #[test]
    fn hub_events_and_payload_helpers_carry_job_id_and_root() {
        let progress = progress_payload("{\"type\":\"x\"}", Some("job-1"), "/k");
        assert_eq!(progress["job_id"], "job-1");
        assert_eq!(progress["root"], "/k");
        assert_eq!(progress["line"], "{\"type\":\"x\"}");
        assert!(progress_payload("sync", None, "/k")["job_id"].is_null());

        let root = PathBuf::from("/k");
        let started = job_started_payload(&ticket("j", &root, "Bio", 1), Some("Bio"));
        assert_eq!(
            started,
            serde_json::json!({ "job_id": "j", "root": "/k", "course": "Bio", "kind": "update" })
        );
        assert_eq!(operation_for(JobKind::Study), "generate");
        assert_eq!(operation_for(JobKind::Update), "update");
    }

    #[test]
    fn scope_from_plan_reads_the_single_class_of_an_update_row_that_names_one() {
        let (course, digests) =
            scope_from_plan("manual", r#"{"selections":[],"courses":["Cell Biology"]}"#);
        assert_eq!(course.as_deref(), Some("Cell Biology"));
        assert_eq!(digests, None);

        let (course, _) = scope_from_plan(
            "watch",
            r#"{"selections":[{"path":"Genetics/a.pdf"}],"courses":["Genetics"]}"#,
        );
        assert_eq!(course.as_deref(), Some("Genetics"));

        let (course, _) = scope_from_plan("manual", r#"{"selections":[],"courses":["A","B"]}"#);
        assert_eq!(course, None, "a row for several classes names none");
    }

    #[test]
    fn a_launch_spec_names_its_class_for_events() {
        let root = PathBuf::from("/k");
        let update = update_spec(&root, "Bio");
        assert_eq!(update.course(), Some("Bio"));
        let study = LaunchSpec::Study {
            root: "/k".into(),
            course: "Bio".into(),
            skill: "quiz".into(),
            force: false,
            thorough: false,
            digests: vec![],
            remote_full: false,
            model: "m".into(),
            provider: "claude".into(),
            from_text_file: Some(RemoveOnDrop(PathBuf::from("/nonexistent/arbor-from-text"))),
            transport: WorkerTransport::Local,
        };
        assert_eq!(study.course(), Some("Bio"));
    }

    #[test]
    fn queued_line_names_why_the_job_waits() {
        assert_eq!(
            queued_line(QueueReason::Scope, "Biology"),
            "Queued: starts when Biology finishes."
        );
        assert!(queued_line(QueueReason::Conflict, "Biology").contains("sync conflict"));
        assert!(queued_line(QueueReason::Syncing, "Biology").contains("sync"));
        assert_eq!(
            queued_line(QueueReason::Capacity, "Biology"),
            "Queued: starts when a running job finishes."
        );
    }

    #[test]
    fn queue_reason_tells_a_class_wait_from_a_cap_wait_a_sync_and_a_conflict() {
        let root = PathBuf::from("/k");
        let mut s = JobScheduler::new(1);
        s.submit(ticket("a", &root, "A", 1));
        s.submit(ticket("a2", &root, "A", 2));
        s.submit(ticket("b", &root, "B", 3));
        assert_eq!(queue_reason(&s, &ticket("a2", &root, "A", 2)), QueueReason::Scope);
        assert_eq!(queue_reason(&s, &ticket("b", &root, "B", 3)), QueueReason::Capacity);

        s.hold_for_conflict("/k");
        assert_eq!(queue_reason(&s, &ticket("b", &root, "B", 3)), QueueReason::Conflict);

        let mut syncing = JobScheduler::new(3);
        assert!(syncing.begin_sync("/k", SyncKind::Manual));
        syncing.submit(ticket("c", &root, "C", 1));
        assert_eq!(queue_reason(&syncing, &ticket("c", &root, "C", 1)), QueueReason::Syncing);
    }
}

#[cfg(test)]
mod git_dir_tests {
    use super::*;

    #[test]
    fn markers_live_in_the_git_dir_a_gitfile_points_to_like_the_worker_reads_them() {
        let base = std::env::temp_dir().join(format!("arbor-gitfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("main.git").join("worktrees").join("lib");
        std::fs::create_dir_all(&real).unwrap();
        let lib = base.join("lib");
        std::fs::create_dir_all(&lib).unwrap();

        // A worktree or submodule checkout: `.git` is a file naming the git dir.
        std::fs::write(lib.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
        assert_eq!(
            jobs_running_marker_path(&lib),
            Some(real.join(LOCKS_DIRNAME).join(JOBS_RUNNING_MARKER))
        );
        // The repo lock the launch waits on is the file the worker's repo_lock flocks.
        assert_eq!(
            repo_lock_path(&lib),
            Some(real.join(LOCKS_DIRNAME).join(REPO_LOCK_NAME))
        );

        // A relative gitdir resolves against the checkout.
        std::fs::write(lib.join(".git"), "gitdir: ../main.git/worktrees/lib\n").unwrap();
        let marker = sync_owed_marker_path(&lib).unwrap();
        assert_eq!(
            std::fs::canonicalize(marker.parent().unwrap().parent().unwrap()).unwrap(),
            std::fs::canonicalize(&real).unwrap()
        );

        // A plain `.git` directory is unchanged; no `.git` means no markers.
        let plain = base.join("plain");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        assert_eq!(
            jobs_running_marker_path(&plain),
            Some(plain.join(".git").join(LOCKS_DIRNAME).join(JOBS_RUNNING_MARKER))
        );
        assert_eq!(jobs_running_marker_path(&base.join("nothing")), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// The real Python worker against the hub: a UI committer's sync and a job start race for one
/// library (council C1). They need `uv`, `git` and the worker's Python environment, so they run
/// only on request:
/// `cargo test --manifest-path desktop/src-tauri/Cargo.toml real_worker -- --ignored --nocapture`
#[cfg(test)]
mod real_worker_race {
    use super::*;
    use crate::job_scheduler::{JobKind, JobScope, JobTicket, LaunchSpec, SyncKind};
    use crate::transport::WorkerTransport;
    use std::fs;
    use std::process::Command;
    use std::time::Duration;

    #[derive(Default)]
    struct Sink(Mutex<Vec<(String, serde_json::Value)>>);

    impl EventSink for Sink {
        fn send(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn worker(args: &[&str]) -> (i32, String) {
        let app_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").canonicalize().unwrap();
        let argv = crate::worker::resolve_worker_argv(
            &|key| std::env::var(key).ok(),
            &crate::worker::default_python_dir(&app_dir),
            args,
            None,
        );
        let out = crate::worker::worker_command(&argv[0]).args(&argv[1..]).output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.code().unwrap_or(-1), text)
    }

    fn job(id: &str, root: &str) -> (JobTicket, LaunchSpec) {
        (
            JobTicket {
                id: id.into(),
                scope: JobScope::Class { root: root.into(), course: "Bio".into() },
                selected_at: now_nanos(),
                kind: JobKind::Update,
                trigger: JobTrigger::Manual,
            },
            LaunchSpec::Update {
                root: root.into(),
                model: "m".into(),
                provider: "fake".into(),
                selections: vec![],
                courses: vec!["Bio".into()],
                trigger: JobTrigger::Manual,
                transport: WorkerTransport::Local,
            },
        )
    }

    /// A synced library whose remote a peer has since changed (`Bio/course.md` now says "v2"),
    /// with a remote that takes 3 s to answer a fetch.
    fn synced_library_with_a_peer_edit_and_a_slow_remote(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("arbor-race-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (remote, lib, peer) = (base.join("remote.git"), base.join("lib"), base.join("peer"));
        fs::create_dir_all(lib.join("Bio")).unwrap();
        fs::create_dir_all(lib.join(".arbor")).unwrap();
        git(&base, &["init", "--bare", "-q", "-b", "main", remote.to_str().unwrap()]);
        git(&lib, &["init", "-q", "-b", "main"]);
        git(&lib, &["config", "user.name", "Me"]);
        git(&lib, &["config", "user.email", "me@x.invalid"]);
        fs::write(lib.join("Bio/course.md"), "# Bio v1\n").unwrap();
        fs::write(lib.join(".arbor/settings.json"), r#"{"sync_after_commit": true}"#).unwrap();
        git(&lib, &["add", "-A"]);
        git(&lib, &["commit", "-q", "-m", "init"]);
        let root = lib.to_string_lossy().into_owned();
        assert_eq!(worker(&["sync", "--root", &root, "--set-remote", remote.to_str().unwrap()]).0, 0);
        assert_eq!(worker(&["sync", "--root", &root]).0, 0);
        git(&base, &["clone", "-q", remote.to_str().unwrap(), peer.to_str().unwrap()]);
        git(&peer, &["config", "user.name", "Peer"]);
        git(&peer, &["config", "user.email", "peer@x.invalid"]);
        fs::write(peer.join("Bio/course.md"), "# Bio v2 from peer\n").unwrap();
        git(&peer, &["commit", "-qam", "peer edit"]);
        git(&peer, &["push", "-q", "origin", "main"]);
        let slow = base.join("slow-upload-pack.sh");
        fs::write(&slow, "#!/bin/sh\nsleep 3\nexec git-upload-pack \"$@\"\n").unwrap();
        Command::new("chmod").args(["+x", slow.to_str().unwrap()]).status().unwrap();
        let remote_name = git(&lib, &["remote"]);
        git(&lib, &["config", &format!("remote.{remote_name}.uploadpack"), slow.to_str().unwrap()]);
        lib
    }

    fn committer(root: &str, note: &str) -> std::thread::JoinHandle<(i32, String)> {
        // A grading-style UI commit that syncs after it commits.
        fs::write(Path::new(root).join("Bio/notes.md"), note).unwrap();
        let root = root.to_string();
        std::thread::spawn(move || {
            worker(&["commit-written", "--root", &root, "--message", "ui: grade", "--", "Bio/notes.md"])
        })
    }

    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_a_sync_already_running_finishes_before_the_job_starts() {
        let lib = synced_library_with_a_peer_edit_and_a_slow_remote("sync-first");
        let root = lib.to_string_lossy().into_owned();
        let course = lib.join("Bio/course.md");
        let ui = committer(&root, "my note\n");
        std::thread::sleep(Duration::from_millis(800)); // the committer's slow fetch is under way

        // The user presses Update: the hub admits the job and writes jobs-running, then the
        // launch waits for the committer's sync (launch_ticket's own first step).
        let hub = JobHub::new(3);
        let sink = Sink::default();
        let (ticket, spec) = job("a", &root);
        assert_eq!(hub.submit(ticket, spec, &sink), Admit::Started);
        assert!(jobs_running_marker_path(&lib).unwrap().exists());
        wait_for_repo_lock(&lib);

        let at_job_start = fs::read_to_string(&course).unwrap();
        let (code, out) = ui.join().unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("sync_done"), "the committer's sync ran: {out}");
        assert_eq!(
            fs::read_to_string(&course).unwrap(),
            at_job_start,
            "course.md changed while the job runs"
        );
        assert_eq!(at_job_start, "# Bio v2 from peer\n", "the sync landed before the job began");
        let _ = fs::remove_dir_all(lib.parent().unwrap());
    }

    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_a_committer_after_the_job_marker_defers_its_sync_to_the_jobs_end() {
        let lib = synced_library_with_a_peer_edit_and_a_slow_remote("job-first");
        let root = lib.to_string_lossy().into_owned();
        let course = lib.join("Bio/course.md");
        let hub = JobHub::new(3);
        let sink = Sink::default();
        let (ticket, spec) = job("a", &root);
        assert_eq!(hub.submit(ticket, spec, &sink), Admit::Started);
        wait_for_repo_lock(&lib);
        let at_job_start = fs::read_to_string(&course).unwrap();

        // A UI commit while the job runs: it commits, sees jobs-running and defers.
        let (code, out) = committer(&root, "my note\n").join().unwrap();

        assert_eq!(code, 0, "{out}");
        assert!(out.contains("sync_deferred"), "{out}");
        assert!(sync_owed_marker_exists(&lib));
        assert_eq!(fs::read_to_string(&course).unwrap(), at_job_start, "course.md changed under the job");
        // The job ends: the hub reads sync-owed and runs the owed sync.
        let next = hub.finish("a", &sink);
        assert_eq!(next.syncs, vec![(root, SyncKind::Commit)]);
        let _ = fs::remove_dir_all(lib.parent().unwrap());
    }
}

#[cfg(test)]
mod repo_lock_cancel_tests {
    use super::*;

    #[test]
    fn a_cancel_ends_the_wait_for_a_repo_lock_another_holder_keeps() {
        let root = std::env::temp_dir().join(format!("arbor-lock-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let path = repo_lock_path(&root).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();

        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cancelled.clone();
        let waiter_root = root.clone();
        let started = std::time::Instant::now();
        let waiter = std::thread::spawn(move || {
            wait_for_repo_lock_unless(&waiter_root, || flag.load(std::sync::atomic::Ordering::SeqCst))
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!waiter.is_finished(), "the wait must hold while another process has git.lock");
        cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        let got = waiter.join().unwrap();
        assert!(!got, "a cancelled wait reports that it gave up");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "the cancel ends the wait promptly");

        // Without a cancel, the wait goes on once the holder lets go.
        let waiter_root = root.clone();
        let waiter = std::thread::spawn(move || wait_for_repo_lock_unless(&waiter_root, || false));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!waiter.is_finished());
        drop(holder);
        assert!(waiter.join().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }
}
