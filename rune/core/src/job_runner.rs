//! Runs the jobs the hub releases: a worker for each, its lines stored and shown as they come,
//! what it wrote committed, the owed sync run when a library's last job ends, and a notification
//! when a job ends.
//!
//! # One job's run
//!
//! [`JobRunner::advance`] starts what a hub change released: each ticket on a thread of its own,
//! each owed sync on another. A job's thread takes the launch payload, waits for the library's
//! `git.lock` (a sync elsewhere may hold it; the wait ends when the job is cancelled), marks the
//! row running, says `JobStarted`, and runs the worker through the bridge. Every line the worker
//! prints is stored and shown: the thread that reads the output hands it to the job's
//! [`LineWriter`] and to [`JobHub::emit`] and goes on, so a database that is locked never slows
//! the worker. When the worker has exited, what it listed in `commit_paths` is committed with
//! `commit-written --no-sync`, whatever its exit code (a partly failed Update keeps its good
//! digests), and the exit line is stored. Only when every line is stored is the job's row
//! written, by [`JobHub::complete_job`].
//!
//! Every job that is launched ends exactly once, whatever happens: a payload that is missing, a
//! cancel before the start, a worker that can't be started, an early return, a panic or a thread
//! that can't be made all end it through [`RunningJob`], which ends a job that was not finished
//! as failed ("the job ended unexpectedly") when it is dropped. Only the call that
//! [`JobHub::complete_job`] answers `Some` to does what belongs to a job's end: removes the job's
//! files, starts what the end freed, and notifies.
//!
//! # Cancelling
//!
//! A waiting job leaves the queue and ends cancelled at once. A running job is stopped as v0.6.3
//! stops it: its cancel file is written and the worker ends by itself, so what it has written is
//! still committed. The file is written only if [`JobHub::cancel`] says the job runs, and under
//! the same lock the job's end takes to remove it, so a cancel that arrives as the job ends
//! leaves no file behind. The worker is never killed for a cancel; the bridge's own quit kills it.
//!
//! # Notifications
//!
//! A job's end, when this runner ended it, is a notification with the title `Arbor <operation>
//! finished`, `cancelled` or `failed` and the summary as its body (the status word without one).
//! The order of a job's end is: the hub's end (row, exit line, slot, `JobFinished`), the job's
//! files, what the end freed, then the notification. A notifier that panics is caught and logged,
//! and one that blocks holds only the thread of the job that ended: the end and what it freed are
//! done by then. A waiting job that is cancelled has no notification, as in v0.6.3.
//!
//! The jobs [`JobRunner::stop_for_quit`] cancels end without one. The operations are `update` and
//! `generate`; no job has any other name.
//!
//! # Quitting
//!
//! [`JobRunner::stop_for_quit`] tells the running jobs to stop and leaves the queue alone: it writes
//! to no database, so a locked one can't hold up the quit. After it a job that is released ends
//! cancelled without starting, on its own thread, and so does one that was released before and has
//! not been announced as started yet (it looks at the flag again once its row is marked started);
//! one that is never released keeps its waiting row, which the next start closes. The quit raises
//! that flag itself before it asks anything ([`JobRunner::refuse_starts`]), so a job that is
//! released while the asking is stuck on a lock ends the same way. And no owed sync starts: a sync
//! that is running goes on, one that has not begun is left for the next start. Its `sync-owed` file
//! in the library stays where it is and the hub is not told the
//! sync was done. The sync a commit owed only in the hub's memory is lost with the quit, as in
//! v0.6.3; the next commit or Sync now makes it up.
//!
//! The bridge's shutdown is the last step of a quit. A job it cuts short, by killing its worker
//! or by refusing or killing its `commit-written`, ends cancelled with no notification, whether
//! [`JobRunner::stop_for_quit`] came first or not: the app is leaving, and the cause is the quit.
//! The bridge says so ([`PythonBridge::is_shut_down`]); no message is compared. That includes a
//! job whose worker has just exited while something it started still holds its output: the bridge
//! is still reading, for at most a second, and the shutdown ends that too. A job that ended by its
//! own worker's doing before (it finished, it failed, a commit that ran and failed) keeps that end.
//!
//! # Events
//!
//! Every event about a job, and the lines and warnings of a sync, go through [`JobHub::emit`]. A
//! sync belongs to no job, but its events must keep their place among the hub's own `SyncState`
//! events, and an event given to the sink any other way could overtake one still in the outbox.

use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::auth_cache::AuthCache;
use crate::config::Notifier;
use crate::error::{ApiError, ErrorKind};
use crate::events::{CoreEvent, JobId, JobStatus, WorkerEvent};
use crate::guard;
use crate::job_args::{
    cancel_file_path, commit_written_args, effective_provider_id, generate_sub_args,
    owed_sync_args, plan_file_path, update_plan_json, update_sub_args, GenerateArgs,
};
use crate::job_hub::{
    operation_for, queue_reason, queued_line, started_event, CancelOutcome, JobHub, ManualSync,
    Next, QueueReason,
};
use crate::job_lines::{Limits, LineWriter};
use crate::job_rows::RowStatus;
use crate::job_scheduler::{
    Admit, JobScheduler, JobTicket, LaunchSpec, RemoveOnDrop, Selection, SyncKind, SyncOutcome,
};
use crate::job_terminal::{parse_commit_paths, TerminalTracker};
use crate::job_trigger::JobTrigger;
use crate::log::{Level, LogWriter};
use crate::python::rules::worker_deadline;
use crate::python::PythonBridge;
use crate::repo_locks::wait_for_repo_lock_unless;
use crate::settings::provider_label;
use crate::sync_result::{classify_sync_result, reports_sync_conflict};

/// What a job's summary says when it was cancelled before its worker started.
const CANCELLED_BEFORE_START: &str = "Cancelled before it started";
/// What a job's summary says when the quit stopped it while it ran.
const STOPPED_BY_QUIT: &str = "Stopped when Arbor quit";
/// The same, for a job whose worker had listed files to commit. The shutdown can stop
/// `commit-written` after git has committed, while the search index is being brought up to date,
/// so this doesn't say that they were not.
const STOPPED_BY_QUIT_UNCOMMITTED: &str =
    "Stopped when Arbor quit; the files it wrote may not be committed";

/// Why a job's commit did not happen.
enum CommitFailure {
    /// The bridge's shutdown refused or killed it.
    Quit,
    /// The commit ran or could not start, and failed with this reason.
    Failed(String),
}

/// What the runner needs when it is made.
pub struct RunnerConfig {
    pub hub: Arc<JobHub>,
    pub bridge: PythonBridge,
    pub notifier: Arc<dyn Notifier>,
    pub log: Arc<LogWriter>,
    pub auth: Arc<AuthCache>,
    /// The folder a job's cancel file, plan and chat text go in. The runner makes it when it
    /// first needs it.
    pub files: PathBuf,
    /// How a job's output lines are stored when the database is slow.
    pub lines: Limits,
}

/// The handle for running jobs. Clones share one runner.
#[derive(Clone)]
pub struct JobRunner {
    inner: Arc<Inner>,
}

/// A library that left the settings: the name the settings gave it, and the name the disk gives
/// its folder (links resolved), which a job of it may go by as well, and the number of the save
/// that dropped it (see [`JobRunner::leave`]).
struct Gone {
    library: PathBuf,
    resolved: PathBuf,
    landed: u64,
}

struct Inner {
    hub: Arc<JobHub>,
    bridge: PythonBridge,
    notifier: Arc<dyn Notifier>,
    log: Arc<LogWriter>,
    auth: Arc<AuthCache>,
    files: PathBuf,
    lines: Limits,
    /// Held while a cancel decides whether to write a job's cancel file and while a job's end
    /// removes it, so the two take turns.
    gate: Mutex<()>,
    /// Set by [`JobRunner::stop_for_quit`]: a job released from now on ends cancelled at once.
    quitting: AtomicBool,
    /// The jobs the quit cancelled; their end is not notified.
    quit_cancelled: Mutex<HashSet<String>>,
    /// The libraries that left the settings, by the name their jobs go by (a `Path`, so that the
    /// spelling of a trailing separator does not matter), each with the name the settings gave
    /// the library that left, the name the disk gives its folder and the number of the save that
    /// dropped it: a job of one that is released ends cancelled without starting, and the owed
    /// sync of one is not run. Held for one read or one write of the map, never with another
    /// lock.
    left: Mutex<HashMap<PathBuf, Gone>>,
    /// How many job and sync threads this runner has started and not seen end.
    live: Mutex<usize>,
    /// Signalled when `live` falls to 0.
    idle: Condvar,
}

/// One thread of the runner. Dropped when the thread's work is over, whichever way it ended, and
/// also when the thread could not be made.
struct Live(JobRunner);

impl Live {
    fn new(runner: &JobRunner) -> Live {
        *locked(&runner.inner.live) += 1;
        Live(runner.clone())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let inner = &self.0.inner;
        let mut live = locked(&inner.live);
        *live -= 1;
        if *live == 0 {
            inner.idle.notify_all();
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the log of a job that waits says it waits for. `label` is the job's own class; a job that
/// waits for a library-wide worker command (Replace, New lecture, the auto-names) does not wait
/// for its class, so the line names the library change.
pub fn queued_log_line(sched: &JobScheduler, ticket: &JobTicket, label: &str) -> String {
    match queue_reason(sched, ticket) {
        QueueReason::Scope if sched.command_running_in(ticket.scope.root()) => {
            queued_line(QueueReason::Scope, "the library change in progress")
        }
        reason => queued_line(reason, label),
    }
}

impl JobRunner {
    pub fn new(config: RunnerConfig) -> JobRunner {
        JobRunner {
            inner: Arc::new(Inner {
                hub: config.hub,
                bridge: config.bridge,
                notifier: config.notifier,
                log: config.log,
                auth: config.auth,
                files: config.files,
                lines: config.lines,
                gate: Mutex::new(()),
                quitting: AtomicBool::new(false),
                quit_cancelled: Mutex::new(HashSet::new()),
                left: Mutex::new(HashMap::new()),
                live: Mutex::new(0),
                idle: Condvar::new(),
            }),
        }
    }

    pub fn hub(&self) -> &Arc<JobHub> {
        &self.inner.hub
    }

    /// The folder of the job files.
    pub fn files(&self) -> &Path {
        &self.inner.files
    }

    /// Hands a created job to the hub: it starts at once, or waits and says why in its log.
    /// `label` is what a job that waits for its own class is said to wait for. The caller made
    /// the job's row (queued) first. The line of a job that waits is written on the caller's
    /// thread, which waits [`crate::db::BUSY_TIMEOUT`] for a locked database: not for the main
    /// thread.
    pub fn submit(&self, ticket: JobTicket, spec: LaunchSpec, label: &str) -> Admit {
        let hub = &self.inner.hub;
        let admit = hub.submit(ticket.clone(), spec);
        match admit {
            Admit::Started => self.launch(ticket),
            // Only a library-wide command is refused; a job waits in the queue instead.
            Admit::Refused => {}
            Admit::Queued { .. } => {
                let line = hub.read(|sched| queued_log_line(sched, &ticket, label));
                if let Err(error) =
                    hub.rows()
                        .append_event(Path::new(ticket.scope.root()), &ticket.id, &line)
                {
                    self.inner.log.log(
                        Level::Warn,
                        "jobs",
                        &format!(
                            "could not store the queued line of job {}: {error}",
                            ticket.id
                        ),
                    );
                }
                hub.emit(progress(&ticket, &line));
            }
        }
        admit
    }

    /// Starts what the scheduler let go: each released job and each owed sync, off the hub's
    /// lock, each on a thread of its own. After the quit a released job ends cancelled and an owed
    /// sync does not begin.
    pub fn advance(&self, next: Next) {
        for ticket in next.launch {
            self.launch(ticket);
        }
        for (root, kind) in next.syncs {
            self.spawn_owed_sync(root, kind);
        }
    }

    /// Starts a job the hub released. The wait for the library's lock is the job's own thread's,
    /// never the caller's: one library's sync must not hold up every other library's jobs.
    pub fn launch(&self, ticket: JobTicket) {
        let id = ticket.id.clone();
        let job = RunningJob::new(self.clone(), ticket);
        let live = Live::new(self);
        let runner = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("job-{id}"))
            .spawn(move || {
                let mut job = job;
                // A panic fails this job only, as `Io` "Internal error: <message>", and the thread
                // ends it as it would any other failure.
                let ran = guard::catch(
                    &runner.inner.log,
                    &format!("running job {}", job.ticket.id),
                    || {
                        runner.run(&mut job);
                    },
                );
                if let Err(panicked) = ran {
                    job.finish(
                        JobStatus::Failed,
                        -1,
                        Some(&panicked.into_error().message),
                        None,
                    );
                }
                drop(job);
                // After the job's end is done, and so after what it started.
                drop(live);
            });
        if let Err(error) = spawned {
            // The closure, and the job in it, was dropped: that ended the job as failed.
            self.inner.log.log(
                Level::Error,
                "jobs",
                &format!("could not start a thread for job {id}: {error}"),
            );
        }
    }

    /// Cancels one job. A waiting job is out of the queue and ends cancelled at once. A running
    /// one is told to stop and ends when its worker does. A job that has ended, or is ending, is
    /// left alone. Ending a waiting job writes its row on the caller's thread, which waits
    /// [`crate::db::BUSY_TIMEOUT`] for a locked database: not for the main thread.
    pub fn cancel(&self, job_id: &str) {
        if let Some(next) = self.inner.hub.cancel_queued_job(job_id) {
            self.advance(next);
            return;
        }
        let _gate = locked(&self.inner.gate);
        match self.inner.hub.cancel(job_id) {
            (CancelOutcome::Running(_), _) => self.write_cancel_file(job_id),
            // The job was not waiting a moment ago, and a job never goes back to waiting.
            (CancelOutcome::Dequeued(_), _) | (CancelOutcome::Unknown, _) => {}
        }
    }

    /// Waits until every job and every owed sync this runner started has ended, and what each
    /// started has too (a job's end starts the jobs it frees, and they are counted before it
    /// ends). False when `limit` passed first. A job or a sync that is started after this call
    /// returns is not waited for.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        let inner = &self.inner;
        let deadline = Instant::now() + limit;
        let mut live = locked(&inner.live);
        while *live > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = inner
                .idle
                .wait_timeout(live, left)
                .unwrap_or_else(PoisonError::into_inner);
            live = guard;
        }
        true
    }

    /// Cancels every waiting and every running job.
    pub fn cancel_all(&self) {
        for ticket in self.inner.hub.queued_tickets() {
            self.cancel(&ticket.id);
        }
        for id in self.inner.hub.read(JobScheduler::running_ids) {
            self.cancel(&id);
        }
    }

    /// The library the settings name `library`, whose folder the disk names `resolved`, left the
    /// settings in the save numbered `landed` (the order in which saves landed), and its jobs go
    /// by the name `root`: no job of it starts and no owed sync of it runs from now on, until
    /// [`JobRunner::rejoin`]. A name that is marked already keeps the mark of the higher number,
    /// with that save's own names: a save that marks late, after a newer one has marked the same
    /// name, leaves the newer mark as it is.
    pub fn leave(&self, root: &Path, library: &Path, resolved: &Path, landed: u64) {
        let mut left = locked(&self.inner.left);
        if left.get(root).is_some_and(|there| there.landed > landed) {
            return;
        }
        left.insert(
            root.to_path_buf(),
            Gone {
                library: library.to_path_buf(),
                resolved: resolved.to_path_buf(),
                landed,
            },
        );
    }

    /// The library `name` names is in the settings: every mark that goes by that name, and every
    /// mark made for a library the settings named that, or whose folder the disk names that, is
    /// taken back, and its jobs and its syncs go on as any library's do. Only the marks of the
    /// save numbered `up_to` and of the ones before it are taken back: a newer save may have
    /// dropped the library again, and what it marked stands. It asks the disk nothing, as the
    /// settings are locked while it runs.
    pub fn rejoin(&self, name: &Path, up_to: u64) {
        locked(&self.inner.left).retain(|root, gone| {
            gone.landed > up_to || (root != name && gone.library != name && gone.resolved != name)
        });
    }

    /// Whether any library is marked as left.
    pub fn has_left(&self) -> bool {
        !locked(&self.inner.left).is_empty()
    }

    fn is_left(&self, root: &Path) -> bool {
        locked(&self.inner.left).contains_key(root)
    }

    /// Cancels every job, waiting or running, of the libraries `is_it` says are gone (it answers
    /// with the name the settings gave the library that left and the name the disk gives its
    /// folder, or `None`), and marks each name those jobs go by as left (see
    /// [`JobRunner::leave`]). Returns how many jobs it told to end. A waiting job ends cancelled
    /// at once; a running one is told to stop as [`JobRunner::cancel`] tells it: its worker looks
    /// at the cancel file between sources, so a commit that has begun is finished and the job then
    /// ends cancelled. `is_it` may ask the disk: no lock is held while it runs. Asked once more
    /// just before each cancel with the name the settings gave the library, `still_gone` keeps a
    /// library that came back in the meantime from losing a job: the marks this made for it, and
    /// the older ones, are taken back, and a newer save's stand. `landed` is the number of the
    /// save that dropped the libraries.
    ///
    /// The names the jobs of a library go by that the caller knows (the settings' own and the
    /// disk's) are marked by the caller before this lists the tickets, so that a job made after the
    /// list is read is already marked. What this marks is a job's name that the caller does not
    /// know, which only an existing ticket shows.
    pub fn cancel_left(
        &self,
        is_it: &dyn Fn(&Path) -> Option<(PathBuf, PathBuf)>,
        still_gone: &dyn Fn(&Path) -> bool,
        landed: u64,
    ) -> usize {
        let hub = &self.inner.hub;
        let mut tickets = hub.queued_tickets();
        tickets.extend(hub.read(|sched| {
            sched
                .running_ids()
                .iter()
                .filter_map(|id| sched.running_ticket(id))
                .collect::<Vec<_>>()
        }));
        let mut told = 0;
        for ticket in tickets {
            let root = Path::new(ticket.scope.root());
            let Some((library, resolved)) = is_it(root) else {
                continue;
            };
            self.leave(root, &library, &resolved, landed);
            if !still_gone(&library) {
                self.rejoin(&library, landed);
                continue;
            }
            self.cancel(&ticket.id);
            told += 1;
        }
        told
    }

    /// Tells every running job to stop because the app is quitting. A job released after this ends
    /// cancelled without starting, and one that still waits when the app has gone is closed at the
    /// next start. None of them is notified. Writes to no database.
    pub fn stop_for_quit(&self) {
        self.inner.quitting.store(true, Ordering::SeqCst);
        let running = self.inner.hub.read(JobScheduler::running_ids);
        locked(&self.inner.quit_cancelled).extend(running.iter().cloned());
        for id in running {
            self.cancel(&id);
        }
    }

    /// Makes a job that is released from now on end cancelled without starting, as
    /// [`JobRunner::stop_for_quit`] does, and nothing else: it takes no lock and writes no file,
    /// so a quit that must return at once can call it whatever the hub and the gate are doing.
    pub fn refuse_starts(&self) {
        self.inner.quitting.store(true, Ordering::SeqCst);
    }

    fn write_cancel_file(&self, job_id: &str) {
        let path = cancel_file_path(&self.inner.files, job_id);
        let written = std::fs::create_dir_all(&self.inner.files)
            .and_then(|()| std::fs::write(&path, b"stop"));
        if let Err(error) = written {
            self.inner.log.log(
                Level::Warn,
                "jobs",
                &format!("could not write the cancel file of job {job_id}: {error}"),
            );
        }
    }

    /// The job's own files, removed when its end is done. Takes the gate: a cancel that is
    /// writing the cancel file finishes first.
    fn remove_job_files(&self, job_id: &str) {
        let _gate = locked(&self.inner.gate);
        let _ = std::fs::remove_file(cancel_file_path(&self.inner.files, job_id));
        let _ = std::fs::remove_file(plan_file_path(&self.inner.files, job_id));
    }

    fn notify(&self, ticket: &JobTicket, status: JobStatus, summary: Option<&str>) {
        let by_quit = locked(&self.inner.quit_cancelled).remove(&ticket.id);
        if by_quit && status == JobStatus::Cancelled {
            return;
        }
        let operation = operation_for(ticket.kind);
        let title = match status {
            JobStatus::Succeeded => format!("Arbor {operation} finished"),
            JobStatus::Cancelled => format!("Arbor {operation} cancelled"),
            JobStatus::Failed => format!("Arbor {operation} failed"),
        };
        let body = summary.unwrap_or_else(|| RowStatus::from(status).as_str());
        let shown = catch_unwind(AssertUnwindSafe(|| {
            self.inner.notifier.notify(&title, body);
        }));
        if shown.is_err() {
            self.inner.log.log(
                Level::Warn,
                "jobs",
                &format!("the notifier panicked on the end of job {}", ticket.id),
            );
        }
    }

    // --- one job ---------------------------------------------------------------------------

    /// Ends `job` cancelled without starting, and says so, when a quit has begun.
    fn ended_by_quit(&self, job: &mut RunningJob) -> bool {
        if !self.inner.quitting.load(Ordering::SeqCst) {
            return false;
        }
        locked(&self.inner.quit_cancelled).insert(job.ticket.id.clone());
        job.finish(JobStatus::Cancelled, -1, Some(CANCELLED_BEFORE_START), None);
        true
    }

    fn run(&self, job: &mut RunningJob) {
        let inner = &self.inner;
        let ticket = job.ticket.clone();
        let Some(spec) = inner.hub.take_spec(&ticket.id) else {
            job.finish(
                JobStatus::Failed,
                -1,
                Some("the job's launch details were lost"),
                None,
            );
            return;
        };
        if self.ended_by_quit(job) {
            return;
        }
        // A job the hub released after its library left the settings never begins.
        if self.is_left(Path::new(job.root())) {
            job.finish(JobStatus::Cancelled, -1, Some(CANCELLED_BEFORE_START), None);
            return;
        }
        // The hub wrote this library's jobs-running marker when it admitted the job. A commit's
        // sync that began before the marker still holds git.lock and would rebase under the job,
        // so wait for it; one that comes later sees the marker and defers. The lock is not kept
        // across the job. Polled so a cancel during the wait ends the job here: no worker exists
        // yet to read the cancel file.
        let cancel_file = cancel_file_path(&inner.files, &ticket.id);
        let cancelled = || cancel_file.exists();
        if !wait_for_repo_lock_unless(Path::new(job.root()), &inner.log, cancelled) {
            job.finish(JobStatus::Cancelled, -1, Some(CANCELLED_BEFORE_START), None);
            return;
        }
        // The answer is ignored, as in v0.6.3: another app's clean-up may have ended our queued
        // row, and the job still runs.
        if let Err(error) = inner
            .hub
            .rows()
            .mark_started(Path::new(job.root()), &ticket.id)
        {
            inner.log.log(
                Level::Warn,
                "jobs",
                &format!("could not mark job {} started: {error}", ticket.id),
            );
        }
        // The row's mark may have waited for a database another connection held, and a quit can
        // have begun in that time.
        if self.ended_by_quit(job) {
            return;
        }
        inner.hub.emit(started_event(&ticket, spec.course()));
        match spec {
            LaunchSpec::Update {
                root,
                model,
                provider,
                selections,
                courses,
                trigger,
            } => self.run_update(
                job,
                &root,
                &model,
                &provider,
                &selections,
                &courses,
                trigger,
            ),
            LaunchSpec::Study {
                root,
                course,
                skill,
                force,
                thorough,
                digests,
                model,
                provider,
                from_text_file,
            } => self.run_study(
                job,
                StudyJob {
                    root,
                    course,
                    skill,
                    force,
                    thorough,
                    digests,
                    model,
                    provider,
                    from_text_file,
                },
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_update(
        &self,
        job: &mut RunningJob,
        root: &str,
        model: &str,
        provider: &str,
        selections: &[Selection],
        courses: &[String],
        trigger: JobTrigger,
    ) {
        let files = &self.inner.files;
        let id = &job.ticket.id;
        let plan_json = update_plan_json(selections, courses, trigger == JobTrigger::Watch);
        let plan_path = plan_file_path(files, id);
        let written =
            std::fs::create_dir_all(files).and_then(|()| std::fs::write(&plan_path, plan_json));
        if let Err(error) = written {
            job.finish(
                JobStatus::Failed,
                -1,
                Some(&format!("could not write the update plan: {error}")),
                None,
            );
            return;
        }
        let sub_args = update_sub_args(
            root,
            model,
            provider,
            &cancel_file_path(files, id).to_string_lossy(),
            &plan_path.to_string_lossy(),
        );
        let message = format!("digest: {}", courses.join(", "));
        self.run_worker_job(job, &sub_args, effective_provider_id(provider), &message);
    }

    fn run_study(&self, job: &mut RunningJob, study: StudyJob) {
        // Holds the chat text's file until the job's run is over: dropping it removes the file.
        let _from_text = &study.from_text_file;
        let cancel = cancel_file_path(&self.inner.files, &job.ticket.id);
        let from_text_arg = study
            .from_text_file
            .as_ref()
            .map(|file| file.0.to_string_lossy().into_owned());
        let digests = (!study.digests.is_empty()).then_some(study.digests.as_slice());
        let model = (!study.model.trim().is_empty()).then(|| study.model.clone());
        let message = if from_text_arg.is_some() {
            format!("study: {} {} from chat", study.course, study.skill)
        } else {
            format!("study: {} {}", study.course, study.skill)
        };
        let sub_args = generate_sub_args(&GenerateArgs {
            root: &study.root,
            course: &study.course,
            skill: &study.skill,
            force: study.force,
            thorough: study.thorough,
            model,
            provider_id: &study.provider,
            digests,
            from_text_file: from_text_arg.as_deref(),
            cancel_file: Some(&cancel.to_string_lossy()),
        });
        self.run_worker_job(
            job,
            &sub_args,
            effective_provider_id(&study.provider),
            &message,
        );
    }

    /// Runs one job's worker to its end, commits what it wrote, and ends the job.
    fn run_worker_job(
        &self,
        job: &mut RunningJob,
        sub_args: &[String],
        provider_id: &str,
        commit_message: &str,
    ) {
        let inner = &self.inner;
        let ticket = job.ticket.clone();
        let root = ticket.scope.root().to_string();
        let label = provider_label(provider_id);
        let cancel_file = cancel_file_path(&inner.files, &ticket.id);
        let cancelled = || cancel_file.exists();
        let writer = LineWriter::start(
            inner.hub.rows().clone(),
            PathBuf::from(&root),
            ticket.id.clone(),
            inner.log.clone(),
            inner.lines,
        );
        let mut tracker = TerminalTracker::default();
        let mut commit_paths = Vec::new();
        let ended = inner
            .bridge
            .run_job_stream(sub_args, &cancelled, &mut |line| {
                if tracker.see(line, &label) {
                    inner.auth.invalidate(provider_id);
                }
                parse_commit_paths(line, &mut commit_paths);
                self.show(&ticket, &writer, line);
            });
        let (exit_code, terminal_line) = match ended {
            Ok(end) => (end.code.unwrap_or(-1), end.last_line),
            Err(error) if error.kind == ErrorKind::Cancelled => {
                // Cancelled while the bridge waited for `uv sync`: no worker ran.
                writer.finish();
                job.finish(JobStatus::Cancelled, -1, Some(CANCELLED_BEFORE_START), None);
                return;
            }
            Err(_) if inner.bridge.is_shut_down() => {
                // The quit's last step killed the worker, or stopped it from starting.
                self.end_by_the_quit(job, writer, -1, !commit_paths.is_empty());
                return;
            }
            Err(error) => {
                // A worker that couldn't start still ends the job, with its reason as its last
                // line.
                let line = json!({ "message": error.message, "type": "error" }).to_string();
                tracker.see(&line, &label);
                self.show(&ticket, &writer, &line);
                (-1, line)
            }
        };
        let mut commit_error = None;
        if !commit_paths.is_empty() {
            match self.commit_written(&ticket, &writer, commit_message, &commit_paths) {
                Ok(()) => inner.hub.note_commit(&root),
                Err(CommitFailure::Quit) => {
                    self.end_by_the_quit(job, writer, exit_code, true);
                    return;
                }
                Err(CommitFailure::Failed(error)) => commit_error = Some(error),
            }
        }
        let exit_line = format!("{{\"type\":\"worker_exit\",\"code\":{exit_code}}}");
        writer.push(&exit_line);
        // Every line is stored before the row is written.
        writer.finish();
        let (status, summary) = tracker.resolve(&terminal_line, exit_code, &label, commit_error);
        inner
            .auth
            .invalidate_if_auth_failure(summary.as_deref(), provider_id);
        job.finish(
            status,
            exit_code,
            summary.as_deref(),
            Some(WorkerEvent::parse(&exit_line)),
        );
    }

    /// Commits what a job wrote: `commit-written --no-sync`. A job never syncs: the library syncs
    /// once when its last job ends. Its output lines join the job's. A clean commit prints
    /// nothing. It has no deadline and a cancel does not stop it.
    ///
    /// A commit that fails says why with the text of the worker's `error` line (the worker
    /// prints git's own message there and exits 1), else with what it wrote to its standard
    /// error, else with its exit code. A commit the bridge's shutdown refused or killed is no
    /// failure of the commit: it says so with [`CommitFailure::Quit`].
    fn commit_written(
        &self,
        ticket: &JobTicket,
        writer: &LineWriter,
        message: &str,
        paths: &[String],
    ) -> Result<(), CommitFailure> {
        let args = commit_written_args(ticket.scope.root(), message, true, paths);
        let mut reason: Option<String> = None;
        let ended = self
            .inner
            .bridge
            .run_job_stream(&args, &|| false, &mut |line| {
                let line = line.trim();
                if line.is_empty() {
                    return;
                }
                if let Some(text) = error_line_message(line) {
                    reason = Some(text);
                }
                self.show(ticket, writer, line);
            });
        match ended {
            Ok(end) if end.code == Some(0) => Ok(()),
            Ok(end) => {
                let stderr = end.stderr.trim();
                Err(CommitFailure::Failed(
                    reason
                        .or_else(|| (!stderr.is_empty()).then(|| stderr.to_string()))
                        .unwrap_or_else(|| {
                            format!("commit-written exited with {}", end.code.unwrap_or(-1))
                        }),
                ))
            }
            Err(_) if self.inner.bridge.is_shut_down() => Err(CommitFailure::Quit),
            Err(error) => Err(CommitFailure::Failed(error.message)),
        }
    }

    /// Ends a job the bridge's shutdown cut short: cancelled, with every line stored first, and
    /// without a notification. `written` is whether the worker had listed files, which may
    /// then not be committed.
    fn end_by_the_quit(&self, job: &mut RunningJob, writer: LineWriter, code: i32, written: bool) {
        let exit_line = format!("{{\"type\":\"worker_exit\",\"code\":{code}}}");
        writer.push(&exit_line);
        writer.finish();
        locked(&self.inner.quit_cancelled).insert(job.ticket.id.clone());
        let summary = if written {
            STOPPED_BY_QUIT_UNCOMMITTED
        } else {
            STOPPED_BY_QUIT
        };
        job.finish(
            JobStatus::Cancelled,
            code,
            Some(summary),
            Some(WorkerEvent::parse(&exit_line)),
        );
    }

    /// One line of a job's output: queued to be stored, and sent to the UI at once.
    fn show(&self, ticket: &JobTicket, writer: &LineWriter, line: &str) {
        writer.push(line);
        self.inner.hub.emit(progress(ticket, line));
    }

    // --- an owed sync -----------------------------------------------------------------------

    /// One owed sync, on its own thread.
    fn spawn_owed_sync(&self, root: String, kind: SyncKind) {
        let held = HeldSync::new(self.clone(), root.clone());
        let live = Live::new(self);
        let runner = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("sync-{root}"))
            .spawn(move || {
                // A panic ends the sync as failed (the held library is let go as its drop ends it).
                let _ = guard::catch(&runner.inner.log, "running a library's owed sync", || {
                    held.run(kind);
                });
                drop(live);
            });
        if let Err(error) = spawned {
            // The closure, and the sync in it, was dropped: that released the library.
            self.inner.log.log(
                Level::Error,
                "jobs",
                &format!("could not start a thread for the sync of {root}: {error}"),
            );
        }
    }
}

/// What Sync now did.
#[derive(Debug)]
pub enum ManualRun {
    /// Jobs run or wait in the library, or it is held: the sync is owed and runs when they end.
    Deferred { running: usize },
    /// The library was held for the sync and the worker was asked: its answer, as the bridge gave
    /// it. The hub has been told how the sync ended, whatever it was.
    Ran(Result<Value, ApiError>),
}

impl JobRunner {
    /// Sync now of the library `root` (the key the hub knows it by): an idle library is held for the
    /// sync, the worker syncs it, and the hub is told how that ended before the answer is given, so
    /// that what waited for the sync starts. A worker that fails, is cancelled by the quit or can't
    /// be started ends the sync as failed, and a sync that panics does too (the held library lets
    /// itself go when it is dropped), so the library is never left held.
    ///
    /// Errors: `Busy` while the library is held for a conflict (Continue or Abort comes first).
    pub fn sync_now(&self, root: &str) -> Result<ManualRun, ApiError> {
        match self.inner.hub.begin_manual_sync(root) {
            ManualSync::Deferred { running } => Ok(ManualRun::Deferred { running }),
            ManualSync::Refused(message) => Err(ApiError::busy(message)),
            ManualSync::Begun => {
                let held = HeldSync::new(self.clone(), root.to_string());
                Ok(ManualRun::Ran(held.run_manual()))
            }
        }
    }
}

struct StudyJob {
    root: String,
    course: String,
    skill: String,
    force: bool,
    thorough: bool,
    digests: Vec<String>,
    model: String,
    provider: String,
    from_text_file: Option<RemoveOnDrop>,
}

/// The `message` of a line that is a worker `error` event.
fn error_line_message(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("error") {
        return None;
    }
    value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// A line of a job's output as the event the UI gets.
fn progress(ticket: &JobTicket, line: &str) -> CoreEvent {
    CoreEvent::Progress {
        job: Some(JobId(ticket.id.clone())),
        root: PathBuf::from(ticket.scope.root()),
        line: WorkerEvent::parse(line),
    }
}

/// A job that was launched. It ends the job when it is finished, and as failed when it is dropped
/// unfinished, so no slot leaks and the UI never waits on a job that is gone.
struct RunningJob {
    runner: JobRunner,
    ticket: JobTicket,
    finished: bool,
}

impl RunningJob {
    fn new(runner: JobRunner, ticket: JobTicket) -> RunningJob {
        RunningJob {
            runner,
            ticket,
            finished: false,
        }
    }

    fn root(&self) -> &str {
        self.ticket.scope.root()
    }

    fn finish(
        &mut self,
        status: JobStatus,
        exit_code: i32,
        summary: Option<&str>,
        exit_line: Option<WorkerEvent>,
    ) {
        if self.finished {
            return;
        }
        self.finished = true;
        let runner = &self.runner;
        let Some(next) =
            runner
                .inner
                .hub
                .complete_job(&self.ticket, status, exit_code, summary, exit_line)
        else {
            // Another call ended the job: what belongs to its end is that call's.
            return;
        };
        runner.remove_job_files(&self.ticket.id);
        runner.advance(next);
        runner.notify(&self.ticket, status, summary);
    }
}

impl Drop for RunningJob {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(
                JobStatus::Failed,
                -1,
                Some("the job ended unexpectedly"),
                None,
            );
        }
    }
}

/// A library held for its sync. It ends the sync with the hub when it is finished, and as failed
/// when it is dropped unfinished, so the library is never held for ever.
struct HeldSync {
    runner: JobRunner,
    root: String,
    ended: bool,
}

impl HeldSync {
    fn new(runner: JobRunner, root: String) -> HeldSync {
        HeldSync {
            runner,
            root,
            ended: false,
        }
    }

    /// Runs the sync, tells the UI what it found, and starts what the end of it frees: a conflict
    /// keeps the library held, any other end releases it.
    fn run(mut self, kind: SyncKind) {
        let runner = self.runner.clone();
        let hub = &runner.inner.hub;
        if runner.inner.quitting.load(Ordering::SeqCst) {
            // Not begun, so not ended either: the hub keeps the library held for it, and what the
            // sync would have cleared stays for the next start.
            self.ended = true;
            return;
        }
        // The library left the settings: nothing of it runs. The sync is left owed, and the hold
        // is let go as this is dropped.
        if runner.is_left(Path::new(&self.root)) {
            return;
        }
        let args = owed_sync_args(&self.root, kind);
        let result = runner.inner.bridge.run_json(&args, worker_deadline(&args));
        if let Err(error) = &result {
            // A sync the bridge refused (the library's remote isn't an allowed address) never
            // started a worker, so the library keeps its `sync-owed` marker. The reason is put in
            // the log here; the address in it has its user name and password hidden.
            if error.kind == ErrorKind::Invalid {
                runner.inner.log.log(Level::Warn, "sync", &error.message);
            }
        }
        let result = result.map_err(|error: ApiError| error.message);
        hub.note_worker_result(&self.root, result.as_ref().is_ok_and(reports_sync_conflict));
        let run = classify_sync_result(result);
        let root = PathBuf::from(&self.root);
        for line in run.conflict_line.iter().chain(run.done_line.iter()) {
            hub.emit(CoreEvent::Progress {
                job: None,
                root: root.clone(),
                line: WorkerEvent::parse(line),
            });
        }
        if run.outcome == SyncOutcome::Failed {
            hub.emit(CoreEvent::SyncWarning {
                root,
                message: run.warning.unwrap_or_else(|| "sync failed".to_string()),
            });
        }
        self.end(run.outcome);
    }

    /// Runs the sync the user asked for and gives the worker's answer. The UI is told by that
    /// answer, so no line is shown for it; a conflict holds the library and any other end releases
    /// it, as for an owed sync.
    fn run_manual(mut self) -> Result<Value, ApiError> {
        let runner = self.runner.clone();
        let args = owed_sync_args(&self.root, SyncKind::Manual);
        let result = runner.inner.bridge.run_json(&args, worker_deadline(&args));
        let run = classify_sync_result(result.clone().map_err(|error| error.message));
        self.end(run.outcome);
        result
    }

    fn end(&mut self, outcome: SyncOutcome) {
        if self.ended {
            return;
        }
        self.ended = true;
        let next = self.runner.inner.hub.sync_done(&self.root, outcome);
        self.runner.advance(next);
    }
}

impl Drop for HeldSync {
    fn drop(&mut self) {
        self.end(SyncOutcome::Failed);
    }
}
