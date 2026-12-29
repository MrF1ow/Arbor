//! The job runner, against stand-in workers: what it starts, what it stores and shows, how a job
//! ends (once, whatever happens), what a cancel does at each step, the sync a library owes, the
//! notification of an end, and the quit.
//!
//! A stand-in worker is a shell script that answers `update`, `generate`, `commit-written` and
//! `sync` with the body each test gives it. Nothing waits by sleeping: a stand-in reaches the
//! test through a named pipe, and the test reaches the runner through its events.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arbor_core::events::{CoreEvent, EventSink, JobStatus, SyncState, WorkerEvent};
use arbor_core::job_args::cancel_file_path;
use arbor_core::job_hub::{JobHub, Next};
use arbor_core::job_lines::Limits;
use arbor_core::job_rows::{JobSummary, RowStatus};
use arbor_core::job_runner::{JobRunner, RunnerConfig};
use arbor_core::job_scheduler::{
    Admit, JobKind, JobScope, JobTicket, LaunchSpec, Selection, SyncKind,
};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::python::{Links, PythonBridge};
use arbor_core::repo_locks::{acquire_repo_lock, sync_owed_marker_path, RepoLockWait};
use arbor_core::{AuthCache, LogWriter, MemorySecretStore, Notifier, SecretStore, Settings};
use common::real::{Home, CLIS};
use common::standin::{sh, with_sh_worker, Bridges, Fifo};
use common::write_lock::WriteLock;
use common::{capture_log, fixed_clock, library_in, LogLines, Scratch};
use serde_json::json;

/// For a wait that must end: long enough for a slow machine, short enough to fail a hang.
const WAIT: Duration = Duration::from_secs(90);
/// How long a test looks for something that must not happen. A stand-in that did start would
/// have written to its pipe long before.
const NOTHING: Duration = Duration::from_millis(250);
const KEY: &str = "sk-test-arbor-not-a-real-key";

// --- what the tests watch ----------------------------------------------------------------------

#[derive(Default)]
struct Watch {
    events: Mutex<Vec<CoreEvent>>,
    changed: Condvar,
}

impl EventSink for Watch {
    fn send(&self, event: CoreEvent) {
        self.events.lock().unwrap().push(event);
        self.changed.notify_all();
    }
}

impl Watch {
    fn events(&self) -> Vec<CoreEvent> {
        self.events.lock().unwrap().clone()
    }

    /// Blocks until `done` holds of the events so far.
    fn wait_until(&self, what: &str, done: impl Fn(&[CoreEvent]) -> bool) {
        let deadline = Instant::now() + WAIT;
        let mut events = self.events.lock().unwrap();
        while !done(&events) {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for {what}: {events:#?}"));
            events = self.changed.wait_timeout(events, left).unwrap().0;
        }
    }
}

#[derive(Default)]
struct Notes {
    shown: Mutex<Vec<(String, String)>>,
    changed: Condvar,
}

impl Notifier for Notes {
    fn notify(&self, title: &str, body: &str) {
        self.shown
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
        self.changed.notify_all();
    }
}

impl Notes {
    fn shown(&self) -> Vec<(String, String)> {
        self.shown.lock().unwrap().clone()
    }
}

/// A notifier that does nothing.
struct Silent;

impl Notifier for Silent {
    fn notify(&self, _: &str, _: &str) {}
}

/// A notifier that fails, and counts the calls it failed.
struct Panics(Arc<Mutex<usize>>);

impl Notifier for Panics {
    fn notify(&self, _: &str, _: &str) {
        *self.0.lock().unwrap() += 1;
        panic!("the notification service is gone");
    }
}

/// A notifier that blocks until the test lets it go, and tells the test it was called.
struct Blocks {
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl Notifier for Blocks {
    fn notify(&self, _: &str, _: &str) {
        self.entered.lock().unwrap().send(()).unwrap();
        let _ = self.release.lock().unwrap().recv_timeout(WAIT);
    }
}

// --- the stand-in worker -------------------------------------------------------------------------

/// A stand-in worker: every call is written down in `calls`, and the body of its command runs.
/// `cancel` holds the path of the cancel file the call was given, if any.
fn script(job: &str, commit: &str, sync: &str) -> String {
    format!(
        r#"
here=$(dirname "$0")
echo "$*" >> "$here/calls"
cmd=$1
cancel=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--cancel-file" ]; then cancel=$a; fi
  prev=$a
done
case "$cmd" in
  update|generate)
{job}
    ;;
  commit-written)
{commit}
    ;;
  sync)
{sync}
    ;;
esac
"#
    )
}

const RUNS_OK: &str = r#"    echo '{"type":"run_started"}'
    echo '{"type":"progress","message":"half"}'
    echo '{"type":"run_done"}'"#;
const COMMITS_OK: &str = "    exit 0";
const SYNCS_OK: &str = r#"    echo '{"ok":true,"action":"pushed"}'"#;
const WRITES_A_FILE: &str = r#"    echo '{"type":"run_started"}'
    echo '{"type":"commit_paths","paths":["Bio/digests/a.md","Bio/arbor-course.json"]}'
    echo '{"type":"run_done"}'"#;

/// The body of a stand-in command that tells the test it has started and waits to be let go.
fn pauses(started: &Fifo, go: &Fifo) -> String {
    format!(
        "    printf x > '{}'\n    read go < '{}' || true",
        started.path().display(),
        go.path().display()
    )
}

/// A body that waits until its cancel file is there.
const UNTIL_CANCELLED: &str = r#"    while [ ! -e "$cancel" ]; do sleep 0.02; done"#;

/// Reads the pipe in a thread of its own and says on the returned channel when a stand-in wrote
/// to it: a test that wants to see that a stand-in did not start looks at the channel for a
/// moment, and one that wants it to start waits on the same channel.
fn listen(fifo: &Fifo) -> Receiver<()> {
    let (tx, rx) = channel();
    let path = fifo.path().to_path_buf();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut byte = [0u8; 1];
        if let Ok(mut file) = fs::File::open(&path) {
            let _ = file.read(&mut byte);
        }
        let _ = tx.send(());
    });
    rx
}

// --- the fixture ---------------------------------------------------------------------------------

struct Fixture {
    scratch: Scratch,
    sink: Arc<Watch>,
    notes: Arc<Notes>,
    hub: Arc<JobHub>,
    runner: JobRunner,
    log: LogLines,
    auth: Arc<AuthCache>,
    bridge: PythonBridge,
    /// Stops the bridge when the test ends, so a worker that waits for a byte a failed test never
    /// sends is not left behind.
    _stops: Bridges,
}

impl Fixture {
    fn new(cap: usize, worker: &str) -> Fixture {
        let scratch = Scratch::new();
        let program = sh(&scratch.root, "worker", worker);
        let bridge =
            with_sh_worker(PythonBridge::for_test(&scratch.root), &program).without_serve();
        let notes = Arc::new(Notes::default());
        Fixture::build(
            scratch,
            cap,
            bridge,
            notes.clone(),
            notes,
            Limits::default(),
        )
    }

    fn with_bridge(cap: usize, scratch: Scratch, bridge: PythonBridge) -> Fixture {
        let notes = Arc::new(Notes::default());
        Fixture::build(
            scratch,
            cap,
            bridge,
            notes.clone(),
            notes,
            Limits::default(),
        )
    }

    fn with_notifier(cap: usize, worker: &str, notifier: Arc<dyn Notifier>) -> Fixture {
        let scratch = Scratch::new();
        let program = sh(&scratch.root, "worker", worker);
        let bridge =
            with_sh_worker(PythonBridge::for_test(&scratch.root), &program).without_serve();
        Fixture::build(
            scratch,
            cap,
            bridge,
            notifier,
            Arc::new(Notes::default()),
            Limits::default(),
        )
    }

    fn with_limits(cap: usize, worker: &str, limits: Limits) -> Fixture {
        let scratch = Scratch::new();
        let program = sh(&scratch.root, "worker", worker);
        let bridge =
            with_sh_worker(PythonBridge::for_test(&scratch.root), &program).without_serve();
        let notes = Arc::new(Notes::default());
        Fixture::build(scratch, cap, bridge, notes.clone(), notes, limits)
    }

    fn build(
        scratch: Scratch,
        cap: usize,
        bridge: PythonBridge,
        notifier: Arc<dyn Notifier>,
        notes: Arc<Notes>,
        lines: Limits,
    ) -> Fixture {
        let sink = Arc::new(Watch::default());
        let (log, log_lines) = capture_log();
        let hub = Arc::new(JobHub::new(cap, sink.clone(), log.clone(), fixed_clock()));
        let auth = Arc::new(AuthCache::new());
        let runner = JobRunner::new(RunnerConfig {
            hub: hub.clone(),
            bridge: bridge.clone(),
            notifier,
            log,
            auth: auth.clone(),
            files: scratch.dir.path().join("job-files"),
            lines,
        });
        Fixture {
            scratch,
            sink,
            notes,
            hub,
            runner,
            log: log_lines,
            auth,
            _stops: {
                let stops = Bridges::default();
                stops.keep(bridge.clone());
                stops
            },
            bridge,
        }
    }

    /// A library that looks like a git repository (the markers live under `.git`).
    fn library(&self, name: &str) -> PathBuf {
        let root = library_in(&self.scratch, name);
        fs::create_dir_all(root.join(".git")).unwrap();
        root
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.scratch.root.join("calls"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn calls_to(&self, command: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| call.split(' ').next() == Some(command))
            .collect()
    }

    fn row_for(
        &self,
        root: &Path,
        class: &str,
        at: u128,
        study: bool,
        provider: &str,
    ) -> JobTicket {
        let (trigger, plan) = if study {
            (
                JobTrigger::Study,
                json!({"skill": "flashcards"}).to_string(),
            )
        } else {
            (
                JobTrigger::Manual,
                json!({"selections": [], "courses": [class]}).to_string(),
            )
        };
        let id = self
            .hub
            .rows()
            .create(root, trigger, "m", &plan, RowStatus::Queued)
            .unwrap();
        let _ = provider;
        JobTicket {
            id: id.0,
            scope: JobScope::Class {
                root: root.to_string_lossy().into_owned(),
                course: class.to_string(),
            },
            selected_at: at,
            kind: if study {
                JobKind::Study
            } else {
                JobKind::Update
            },
            trigger,
        }
    }

    fn update_spec(&self, root: &Path, class: &str, provider: &str) -> LaunchSpec {
        LaunchSpec::Update {
            root: root.to_string_lossy().into_owned(),
            model: "m".to_string(),
            provider: provider.to_string(),
            selections: vec![Selection {
                path: format!("{class}/a.pdf"),
                ranges: None,
            }],
            courses: vec![class.to_string()],
            trigger: JobTrigger::Manual,
        }
    }

    /// Makes an Update job's row and hands the job to the runner. Returns its id.
    fn update(&self, root: &Path, class: &str, at: u128) -> String {
        self.update_with(root, class, at, "claude")
    }

    fn update_with(&self, root: &Path, class: &str, at: u128, provider: &str) -> String {
        let ticket = self.row_for(root, class, at, false, provider);
        let id = ticket.id.clone();
        self.runner
            .submit(ticket, self.update_spec(root, class, provider), class);
        id
    }

    fn study(&self, root: &Path, class: &str, at: u128) -> String {
        let ticket = self.row_for(root, class, at, true, "claude");
        let id = ticket.id.clone();
        let spec = LaunchSpec::Study {
            root: root.to_string_lossy().into_owned(),
            course: class.to_string(),
            skill: "flashcards".to_string(),
            force: false,
            thorough: false,
            digests: Vec::new(),
            model: "m".to_string(),
            provider: "claude".to_string(),
            from_text_file: None,
        };
        self.runner.submit(ticket, spec, class);
        id
    }

    fn ended(&self, id: &str) -> bool {
        ended_in(&self.sink.events(), id)
    }

    /// Waits until the job's end was announced.
    fn wait_finished(&self, id: &str) {
        let id = id.to_string();
        self.sink
            .wait_until(&format!("job {id} to end"), move |events| {
                ended_in(events, &id)
            });
    }

    /// Waits until the job ended and nothing the runner started is still going.
    fn wait_ended(&self, id: &str) {
        self.wait_finished(id);
        self.settle();
    }

    fn settle(&self) {
        assert!(self.runner.wait_idle(WAIT), "the runner did not go idle");
    }

    /// What the job's end said: its status and summary. The job must have ended exactly once.
    fn end_of(&self, id: &str) -> (JobStatus, String) {
        let ends: Vec<_> = self
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::JobFinished {
                    job,
                    status,
                    summary,
                    ..
                } if job.as_str() == id => Some((status, summary)),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 1, "job {id} ended {} times", ends.len());
        ends.into_iter().next().unwrap()
    }

    fn row(&self, root: &Path, id: &str) -> JobSummary {
        self.hub
            .rows()
            .list(root, 100)
            .unwrap()
            .into_iter()
            .find(|job| job.id == id)
            .unwrap_or_else(|| panic!("no row for {id}"))
    }

    /// The lines stored for the job, in order.
    fn stored(&self, root: &Path, id: &str) -> Vec<String> {
        self.hub
            .rows()
            .events(root, id)
            .unwrap()
            .into_iter()
            .map(|row| row.line)
            .collect()
    }

    /// The lines of the job the UI was shown, in order.
    fn shown(&self, id: &str) -> Vec<WorkerEvent> {
        self.sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::Progress {
                    job: Some(job),
                    line,
                    ..
                } if job.as_str() == id => Some(line),
                _ => None,
            })
            .collect()
    }

    fn cancel_file(&self, id: &str) -> PathBuf {
        cancel_file_path(self.runner.files(), id)
    }

    /// Every file of the job folder.
    fn job_files(&self) -> Vec<String> {
        fs::read_dir(self.runner.files())
            .map(|dir| {
                dir.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn sync_states(&self, root: &Path) -> Vec<SyncState> {
        self.sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::SyncState(row) if row.root == root => Some(row.state),
                _ => None,
            })
            .collect()
    }
}

fn ended_in(events: &[CoreEvent], id: &str) -> bool {
    events
        .iter()
        .any(|event| matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == id))
}

fn texts(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

fn parsed(lines: &[&str]) -> Vec<WorkerEvent> {
    lines.iter().map(|line| WorkerEvent::parse(line)).collect()
}

// --- a job from its start to its end --------------------------------------------------------------

#[test]
fn a_job_runs_its_worker_stores_and_shows_every_line_in_order_and_ends_once() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);

    // The UI hears the start, the worker's lines in order, its exit, and the end.
    let events: Vec<_> = f
        .sink
        .events()
        .into_iter()
        .filter(|event| match event {
            CoreEvent::JobStarted(start) => start.job.as_str() == id,
            CoreEvent::Progress { job, .. } => job.as_ref().is_some_and(|job| job.as_str() == id),
            CoreEvent::JobFinished { job, .. } => job.as_str() == id,
            _ => false,
        })
        .collect();
    assert_eq!(events.len(), 6, "{events:#?}");
    let CoreEvent::JobStarted(start) = &events[0] else {
        panic!("{events:#?}")
    };
    assert_eq!(start.kind, "update");
    assert_eq!(start.course.as_deref(), Some("Bio"));
    assert_eq!(start.root, root);
    assert_eq!(
        serde_json::to_value(start.trigger).unwrap(),
        json!("manual")
    );
    let CoreEvent::JobFinished {
        status,
        summary,
        operation,
        root: ended_root,
        course,
        ..
    } = &events[5]
    else {
        panic!("{events:#?}")
    };
    assert_eq!(*status, JobStatus::Succeeded);
    assert_eq!(summary, "");
    assert_eq!(operation, "update");
    assert_eq!(ended_root, &root);
    assert_eq!(course.as_deref(), Some("Bio"));
    assert_eq!(
        f.shown(&id),
        parsed(&[
            r#"{"type":"run_started"}"#,
            r#"{"type":"progress","message":"half"}"#,
            r#"{"type":"run_done"}"#,
            r#"{"type":"worker_exit","code":0}"#,
        ])
    );

    // The same lines are in the library's database, and the row says how it ended.
    assert_eq!(
        f.stored(&root, &id),
        texts(&[
            r#"{"type":"run_started"}"#,
            r#"{"type":"progress","message":"half"}"#,
            r#"{"type":"run_done"}"#,
            r#"{"type":"worker_exit","code":0}"#,
        ])
    );
    let row = f.row(&root, &id);
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.exit_code, Some(0));
    assert_eq!(row.error_summary, None);
    // One notification, and no sync: nothing was committed.
    assert_eq!(
        f.notes.shown(),
        [("Arbor update finished".to_string(), "succeeded".to_string())]
    );
    assert!(f.calls_to("sync").is_empty(), "{:?}", f.calls());
    assert!(f.calls_to("commit-written").is_empty());
    // The job's own files are gone.
    assert_eq!(f.job_files(), Vec::<String>::new());
}

#[test]
fn a_study_job_runs_the_generate_call_and_says_generate() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let id = f.study(&root, "Bio", 1);
    f.wait_ended(&id);
    let calls = f.calls_to("generate");
    assert_eq!(calls.len(), 1, "{:?}", f.calls());
    assert!(
        calls[0].starts_with(&format!(
            "generate --root {} --course Bio --skill flashcards --no-commit",
            root.display()
        )),
        "{}",
        calls[0]
    );
    assert!(
        calls[0].contains(&format!("--cancel-file {}", f.cancel_file(&id).display())),
        "{}",
        calls[0]
    );
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor generate finished".to_string(),
            "succeeded".to_string()
        )]
    );
    let events = f.sink.events();
    let start = events
        .iter()
        .find_map(|event| match event {
            CoreEvent::JobStarted(start) if start.job.as_str() == id => Some(start),
            _ => None,
        })
        .unwrap();
    assert_eq!(start.kind, "study");
}

#[test]
fn a_job_that_waits_says_why_in_its_log_and_starts_when_the_one_before_it_ends() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(3, &script(&pauses(&started, &go), COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    // A class takes one job at a time: the second waits, and its log says for what.
    assert!(f
        .sink
        .events()
        .iter()
        .any(|event| matches!(event, CoreEvent::JobQueued(start) if start.job.as_str() == second)));
    assert_eq!(
        f.stored(&root, &second),
        texts(&["Queued: starts when Bio finishes."])
    );
    assert_eq!(
        f.shown(&second),
        vec![WorkerEvent::parse("Queued: starts when Bio finishes.")]
    );
    assert_eq!(f.calls_to("update").len(), 1);
    go.signal(WAIT);
    f.wait_finished(&first);
    started.wait(WAIT);
    go.signal(WAIT);
    f.wait_ended(&second);
    assert_eq!(f.end_of(&first).0, JobStatus::Succeeded);
    assert_eq!(f.end_of(&second).0, JobStatus::Succeeded);
    assert_eq!(f.calls_to("update").len(), 2);
}

// --- v0.6.3's tests of the job's process, rewritten against the runner ----------------------------

#[test]
fn a_nonzero_exit_after_commit_paths_still_commits_what_the_worker_listed() {
    let job = format!("{WRITES_A_FILE}\n    exit 1");
    let f = Fixture::new(
        3,
        &script(&job, "    echo '{\"type\":\"committed\"}'", SYNCS_OK),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    // The worker's own exit code is kept, and the commit ran with what the worker listed, as
    // v0.6.3 ran it: no sync of its own, the index too.
    let row = f.row(&root, &id);
    assert_eq!(row.status, "failed");
    assert_eq!(row.exit_code, Some(1));
    assert_eq!(
        row.error_summary.as_deref(),
        Some("worker exited with code 1")
    );
    assert_eq!(
        f.calls_to("commit-written"),
        [format!(
            "commit-written --root {} --message digest: Bio --no-sync --index -- Bio/digests/a.md Bio/arbor-course.json",
            root.display()
        )]
    );
    // Every worker line reaches the log, then the commit's own, then the exit.
    assert_eq!(
        f.stored(&root, &id),
        texts(&[
            r#"{"type":"run_started"}"#,
            r#"{"type":"commit_paths","paths":["Bio/digests/a.md","Bio/arbor-course.json"]}"#,
            r#"{"type":"run_done"}"#,
            r#"{"type":"committed"}"#,
            r#"{"type":"worker_exit","code":1}"#,
        ])
    );
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update failed".to_string(),
            "worker exited with code 1".to_string()
        )]
    );
    // What was committed makes the library owe a sync, run once the job is over.
    assert_eq!(
        f.calls_to("sync"),
        [format!("sync --root {} --if-enabled", root.display())]
    );
}

#[test]
fn nothing_is_committed_when_the_worker_listed_no_paths() {
    let f = Fixture::new(
        3,
        &script(
            "    echo '{\"type\":\"cancelled\"}'\n    exit 0",
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert!(f.calls_to("commit-written").is_empty(), "{:?}", f.calls());
    // No commit, no sync owed.
    assert!(f.calls_to("sync").is_empty(), "{:?}", f.calls());
    let row = f.row(&root, &id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.exit_code, Some(0));
    assert_eq!(f.end_of(&id), (JobStatus::Cancelled, String::new()));
}

#[test]
fn a_failed_commit_ends_the_job_failed_with_the_reason_and_keeps_the_exit_code() {
    let f = Fixture::new(
        3,
        &script(
            &format!("{WRITES_A_FILE}\n    exit 0"),
            "    echo 'index.lock exists' >&2\n    exit 1",
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    let row = f.row(&root, &id);
    assert_eq!(row.status, "failed");
    assert_eq!(row.exit_code, Some(0), "the worker's own code");
    assert_eq!(row.error_summary.as_deref(), Some("index.lock exists"));
    assert_eq!(
        f.end_of(&id),
        (JobStatus::Failed, "index.lock exists".to_string())
    );
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update failed".to_string(),
            "index.lock exists".to_string()
        )]
    );
    // The commit failed, so nothing is owed.
    assert!(f.calls_to("sync").is_empty(), "{:?}", f.calls());
    assert_eq!(
        f.stored(&root, &id).last().map(String::as_str),
        Some(r#"{"type":"worker_exit","code":0}"#)
    );
}

#[test]
fn a_failed_commit_names_the_message_of_the_workers_error_line_before_anything_else() {
    let f = Fixture::new(
        3,
        &script(
            &format!("{WRITES_A_FILE}\n    exit 0"),
            "    echo '{\"type\":\"error\",\"message\":\"git commit failed: the hook said no\"}'\n    echo 'noise on stderr' >&2\n    exit 1",
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Failed,
            "git commit failed: the hook said no".to_string()
        )
    );
    assert_eq!(
        f.row(&root, &id).error_summary.as_deref(),
        Some("git commit failed: the hook said no")
    );
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update failed".to_string(),
            "git commit failed: the hook said no".to_string()
        )]
    );
    // The error line is also one of the job's lines.
    assert!(f
        .stored(&root, &id)
        .iter()
        .any(|line| line.contains("the hook said no")));
}

#[test]
fn a_commit_that_fails_without_a_message_says_how_it_exited() {
    let f = Fixture::new(
        3,
        &script(
            &format!("{WRITES_A_FILE}\n    exit 0"),
            "    exit 7",
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Failed,
            "commit-written exited with 7".to_string()
        )
    );
}

#[test]
fn the_worker_is_started_with_the_bridges_environment() {
    let f = Fixture::new(
        3,
        &script(
            "    echo \"{\\\"type\\\":\\\"seen\\\",\\\"v\\\":\\\"$ARBOR_JOB_TEST_ENV\\\"}\"",
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let scratch_program = f.scratch.root.join("worker");
    let bridge = with_sh_worker(PythonBridge::for_test(&f.scratch.root), &scratch_program)
        .without_serve()
        .with_env("ARBOR_JOB_TEST_ENV", "42");
    let f = Fixture::with_bridge(3, f.scratch, bridge);
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.stored(&root, &id)[0],
        r#"{"type":"seen","v":"42"}"#,
        "{:?}",
        f.stored(&root, &id)
    );
}

#[test]
fn a_missing_python_project_ends_the_job_failed_with_the_reason_as_its_last_line() {
    let home = Home::new();
    let bridge = PythonBridge::for_test(&home.home)
        .with_repo_dir(home.scratch.dir.path().join("no-such-repo"))
        .without_serve();
    let f = Fixture::with_bridge(3, home.scratch, bridge);
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    let row = f.row(&root, &id);
    assert_eq!(row.status, "failed");
    assert_eq!(row.exit_code, Some(-1));
    let summary = row.error_summary.unwrap();
    assert!(summary.contains("ARBOR_REPO_DIR"), "{summary}");
    let stored = f.stored(&root, &id);
    assert_eq!(stored.len(), 2, "{stored:?}");
    let line: serde_json::Value = serde_json::from_str(&stored[0]).unwrap();
    assert_eq!(line["type"], "error");
    assert_eq!(line["message"], summary);
    assert!(
        stored[0].starts_with(r#"{"message":"#),
        "the keys in v0.6.3's order: {}",
        stored[0]
    );
    assert_eq!(stored[1], r#"{"type":"worker_exit","code":-1}"#);
    assert!(f.calls().is_empty());
    assert_eq!(
        f.notes.shown(),
        [("Arbor update failed".to_string(), summary)]
    );
}

#[test]
fn a_worker_that_cannot_start_ends_the_job_failed_with_the_reason() {
    let scratch = Scratch::new();
    let bridge = PythonBridge::for_test(&scratch.root)
        .with_worker_command(scratch.dir.path().join("no-such-program"), Vec::new())
        .without_serve();
    let f = Fixture::with_bridge(3, scratch, bridge);
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    let row = f.row(&root, &id);
    assert_eq!(row.status, "failed");
    assert_eq!(row.exit_code, Some(-1));
    assert!(
        row.error_summary
            .as_deref()
            .is_some_and(|text| text.starts_with("failed to launch worker")),
        "{row:?}"
    );
    assert_eq!(f.stored(&root, &id).len(), 2);
    assert_eq!(f.end_of(&id).0, JobStatus::Failed);
}

#[test]
fn a_job_the_hub_never_gave_its_details_ends_failed_instead_of_hanging() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    // The hub admits the job; its launch details are taken away before the runner reads them.
    let ticket = f.row_for(&root, "Bio", 1, false, "claude");
    let id = ticket.id.clone();
    assert_eq!(
        f.hub
            .submit(ticket.clone(), f.update_spec(&root, "Bio", "claude")),
        Admit::Started
    );
    assert!(f.hub.take_spec(&id).is_some());
    f.runner.launch(ticket);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Failed,
            "the job's launch details were lost".to_string()
        )
    );
    assert_eq!(f.row(&root, &id).status, "failed");
    assert!(f.calls().is_empty());
}

// --- the wait for git.lock, ported from v0.6.3 ----------------------------------------------------

/// Takes the library's `git.lock` as a sync does.
fn hold_the_lock(f: &Fixture, root: &Path) -> arbor_core::repo_locks::RepoLock {
    match acquire_repo_lock(root, &f.hub_log(), || false) {
        RepoLockWait::Held(lock) => lock,
        other => panic!("the lock was not taken: {other:?}"),
    }
}

impl Fixture {
    fn hub_log(&self) -> Arc<LogWriter> {
        capture_log().0
    }
}

#[test]
fn launch_ticket_runs_the_lock_wait_off_the_callers_thread() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let f = Fixture::new(
        3,
        &script(
            &format!("    printf x > '{}'\n{RUNS_OK}", started.path().display()),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let lock = hold_the_lock(&f, &root);
    let heard = listen(&started);
    // A sync holds the lock: handing the job over still returns.
    let id = f.update(&root, "Bio", 1);
    assert!(
        heard.recv_timeout(NOTHING).is_err(),
        "the worker started while a sync held the lock"
    );
    assert!(!f.ended(&id));
    // The job holds its place in the library meanwhile.
    assert_eq!(
        f.hub
            .read(|sched| sched.running_in_library(root.to_str().unwrap())),
        1
    );
    drop(lock);
    heard
        .recv_timeout(WAIT)
        .expect("the worker started once the lock was free");
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
}

#[test]
fn launch_ticket_waits_out_a_running_sync_before_it_starts_the_job() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let f = Fixture::new(
        3,
        &script(
            &format!("    printf x > '{}'\n{RUNS_OK}", started.path().display()),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let lock = hold_the_lock(&f, &root);
    let heard = listen(&started);
    let id = f.update(&root, "Bio", 1);
    // A job that did not wait would have started its worker, and so written to the pipe, long
    // before this bound ends.
    assert!(
        heard.recv_timeout(NOTHING).is_err(),
        "the worker started while a sync held the lock"
    );
    // The job is running in the hub, but its row says it has not started, and nobody told the
    // UI it did.
    assert_eq!(f.row(&root, &id).status, "queued");
    assert!(!f
        .sink
        .events()
        .iter()
        .any(|event| matches!(event, CoreEvent::JobStarted(_))));
    assert!(f.calls().is_empty());
    drop(lock);
    f.wait_ended(&id);
    assert_eq!(f.row(&root, &id).status, "succeeded");
    // The start came before every line and the end.
    let events = f.sink.events();
    let started = events
        .iter()
        .position(|event| matches!(event, CoreEvent::JobStarted(_)))
        .unwrap();
    let first_line = events
        .iter()
        .position(|event| matches!(event, CoreEvent::Progress { job: Some(_), .. }))
        .unwrap();
    assert!(started < first_line);
}

// --- a key the worker echoes is never shown ----------------------------------------------------------

#[test]
fn a_key_in_a_worker_line_an_error_or_its_stderr_reaches_no_row_event_summary_or_notification() {
    let scratch = Scratch::new();
    let program = sh(
        &scratch.root,
        "worker",
        &script(
            r#"    echo "{\"type\":\"progress\",\"message\":\"using $ARBOR_OPENAI_API_KEY\"}"
    echo "{\"type\":\"error\",\"message\":\"OpenAI rejected $ARBOR_OPENAI_API_KEY (HTTP 401)\"}"
    echo "stderr says $ARBOR_OPENAI_API_KEY" >&2
    exit 1"#,
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let bridge = with_sh_worker(PythonBridge::for_test(&scratch.root), &program).without_serve();
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    let f = Fixture::with_bridge(3, scratch, bridge.clone());
    let settings = Settings::default();
    bridge.connect(Links {
        secrets: Arc::new(store),
        log: capture_log().0,
        settings: Arc::new(move || settings.clone()),
        clock: fixed_clock(),
        block_remote_api: false,
    });
    let root = f.library("bio");
    let id = f.update_with(&root, "Bio", 1, "openai_api");
    f.wait_ended(&id);
    assert_eq!(f.calls_to("update").len(), 1);
    let row = f.row(&root, &id);
    let everything = format!(
        "{:?} {:?} {:?} {:?} {:?} {:?}",
        row,
        f.stored(&root, &id),
        f.sink.events(),
        f.notes.shown(),
        f.log.lines(),
        fs::read_to_string(f.scratch.root.join("calls")).unwrap_or_default(),
    );
    assert!(!everything.contains(KEY), "the key was shown: {everything}");
    // The worker did get it, and its lines show where it was.
    assert_eq!(
        row.error_summary.as_deref(),
        Some("OpenAI rejected *** (HTTP 401)")
    );
    assert_eq!(
        f.stored(&root, &id)[0],
        r#"{"type":"progress","message":"using ***"}"#
    );
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update failed".to_string(),
            "OpenAI rejected *** (HTTP 401)".to_string()
        )]
    );
}

// --- cancelling a job, at each step ------------------------------------------------------------------

#[test]
fn cancelling_a_waiting_job_takes_it_out_of_the_queue_and_ends_it_without_a_notification() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(3, &script(&pauses(&started, &go), COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    f.runner.cancel(&second);
    // It ended at once: no worker was ever started for it, and its row and event say so.
    assert!(f.ended(&second));
    assert_eq!(f.end_of(&second), (JobStatus::Cancelled, String::new()));
    assert_eq!(f.row(&root, &second).status, "cancelled");
    assert_eq!(f.calls_to("update").len(), 1);
    assert!(f.notes.shown().is_empty(), "{:?}", f.notes.shown());
    // The job before it is not touched.
    assert!(!f.ended(&first));
    assert!(!f.cancel_file(&second).exists());
    go.signal(WAIT);
    f.wait_ended(&first);
    assert_eq!(f.end_of(&first).0, JobStatus::Succeeded);
    assert_eq!(f.notes.shown().len(), 1);
}

#[test]
fn cancelling_while_the_job_waits_for_the_lock_ends_it_cancelled_before_a_worker_exists() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let lock = hold_the_lock(&f, &root);
    let id = f.update(&root, "Bio", 1);
    f.runner.cancel(&id);
    f.wait_ended(&id);
    drop(lock);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Cancelled,
            "Cancelled before it started".to_string()
        )
    );
    let row = f.row(&root, &id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.exit_code, Some(-1));
    assert!(f.calls().is_empty(), "a worker ran: {:?}", f.calls());
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update cancelled".to_string(),
            "Cancelled before it started".to_string()
        )]
    );
    assert!(!f
        .sink
        .events()
        .iter()
        .any(|e| matches!(e, CoreEvent::JobStarted(_))));
    assert_eq!(f.job_files(), Vec::<String>::new());
    // The library is free again.
    assert_eq!(
        f.hub
            .read(|sched| sched.running_in_library(root.to_str().unwrap())),
        0
    );
}

/// A home with a stand-in `uv` that holds `uv sync` until the test lets it go.
fn uv_world(started: &Fifo, go: &Fifo) -> (Scratch, PythonBridge) {
    let scratch = Scratch::new();
    let home = scratch.dir.path().join("home");
    let repo = scratch.dir.path().join("repo");
    fs::create_dir_all(repo.join("python")).unwrap();
    fs::write(
        repo.join("python/pyproject.toml"),
        "[project]\nname = \"w\"\n",
    )
    .unwrap();
    for name in CLIS {
        sh(&home.join(".local/bin"), name, "exit 1");
    }
    sh(
        &home.join(".local/bin"),
        "uv",
        &format!(
            r#"
here="$(dirname "$0")"
echo "$*" >> "$here/uv-calls"
case "$1" in
  sync)
    printf x > '{}'
    read go < '{}' || true
    exit 0 ;;
  run)
    echo '{{"type":"run_done"}}'
    exit 0 ;;
esac
exit 99
"#,
            started.path().display(),
            go.path().display()
        ),
    );
    let bridge = PythonBridge::for_test(&home)
        .with_repo_dir(&repo)
        .without_serve();
    (scratch, bridge)
}

#[test]
fn cancelling_during_uv_sync_ends_the_job_cancelled_without_a_worker_and_the_sync_goes_on() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "sync-started");
    let go = Fifo::new(pipes.dir.path(), "sync-go");
    let (scratch, bridge) = uv_world(&started, &go);
    let uv_calls = scratch.dir.path().join("home/.local/bin/uv-calls");
    let f = Fixture::with_bridge(3, scratch, bridge);
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.cancel(&id);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Cancelled,
            "Cancelled before it started".to_string()
        )
    );
    assert_eq!(f.row(&root, &id).exit_code, Some(-1));
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update cancelled".to_string(),
            "Cancelled before it started".to_string()
        )]
    );
    // Only the sync was started; the worker never was.
    let calls = fs::read_to_string(&uv_calls).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
    assert!(calls.starts_with("sync "), "{calls}");
    assert_eq!(f.job_files(), Vec::<String>::new());
    // The sync the job stopped waiting for finishes for the others.
    go.signal(WAIT);
    f.bridge.shutdown();
}

#[test]
fn cancelling_a_running_job_tells_its_worker_and_what_it_wrote_is_still_committed() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let job = format!(
        "    echo '{{\"type\":\"run_started\"}}'\n    printf x > '{}'\n{UNTIL_CANCELLED}\n    echo '{{\"type\":\"commit_paths\",\"paths\":[\"Bio/digests/a.md\"]}}'\n    echo '{{\"type\":\"cancelled\"}}'",
        started.path().display()
    );
    let f = Fixture::new(3, &script(&job, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    assert!(!f.cancel_file(&id).exists(), "nothing cancelled it yet");
    f.runner.cancel(&id);
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id), (JobStatus::Cancelled, String::new()));
    let row = f.row(&root, &id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.exit_code, Some(0));
    // The worker ended by itself and what it wrote was committed.
    assert_eq!(f.calls_to("commit-written").len(), 1, "{:?}", f.calls());
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update cancelled".to_string(),
            "cancelled".to_string()
        )]
    );
    // No cancel file is left behind.
    assert_eq!(f.job_files(), Vec::<String>::new());
    // A second cancel of a job that has ended does nothing, and writes no file.
    f.runner.cancel(&id);
    assert_eq!(f.job_files(), Vec::<String>::new());
    assert_eq!(f.notes.shown().len(), 1);
}

#[test]
fn a_cancel_during_the_commit_does_not_stop_it_and_leaves_no_file() {
    let pipes = Scratch::new();
    let committing = Fifo::new(pipes.dir.path(), "committing");
    let go = Fifo::new(pipes.dir.path(), "commit-go");
    let f = Fixture::new(
        3,
        &script(
            &format!("{WRITES_A_FILE}\n    exit 0"),
            &pauses(&committing, &go),
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    committing.wait(WAIT);
    f.runner.cancel(&id);
    assert!(
        f.cancel_file(&id).exists(),
        "the job still runs: the cancel is written"
    );
    go.signal(WAIT);
    f.wait_ended(&id);
    // The commit finished, and the job ended as its worker said.
    assert_eq!(f.end_of(&id), (JobStatus::Succeeded, String::new()));
    assert_eq!(f.job_files(), Vec::<String>::new());
    assert_eq!(
        f.calls_to("sync").len(),
        1,
        "the commit made the library owe a sync"
    );
}

#[test]
fn a_cancel_that_races_the_end_of_a_job_leaves_no_file_and_no_second_end() {
    let f = Fixture::new(8, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let mut ids = Vec::new();
    for n in 0..24 {
        let class = format!("C{n}");
        let id = f.update(&root, &class, n as u128);
        let runner = f.runner.clone();
        let target = id.clone();
        // A cancel from another thread, as the job runs and ends.
        std::thread::spawn(move || runner.cancel(&target));
        ids.push(id);
    }
    f.settle();
    for id in &ids {
        f.wait_finished(id);
    }
    f.settle();
    for id in &ids {
        // Cancelled or finished, each job ended once.
        f.end_of(id);
    }
    assert_eq!(
        f.job_files(),
        Vec::<String>::new(),
        "a cancel file was left behind"
    );
    // A job that was cancelled while it waited in the queue ended cancelled with an empty
    // summary and has no notification; every other one has one, a job that was cancelled just
    // after its launch included (it never said it started).
    let dequeued = ids
        .iter()
        .filter(|id| f.end_of(id) == (JobStatus::Cancelled, String::new()))
        .count();
    assert_eq!(f.notes.shown().len(), ids.len() - dequeued);
}

#[test]
fn a_job_that_waits_for_a_library_change_says_so() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    // A library-wide worker command (Replace, New lecture) runs in the library.
    let (ticket, spec) = arbor_core::job_scheduler::library_command(
        "command-1".to_string(),
        root.to_str().unwrap(),
        1,
    );
    assert_eq!(f.hub.submit(ticket, spec), Admit::Started);
    let id = f.update(&root, "Bio", 2);
    assert_eq!(
        f.stored(&root, &id),
        texts(&["Queued: starts when the library change in progress finishes."])
    );
    // The command ends, and the job starts.
    f.runner.advance(f.hub.finish("command-1"));
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
}

// --- several jobs at once -----------------------------------------------------------------------------

#[test]
fn jobs_of_several_libraries_run_at_once_and_each_ends_once() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    // The three workers wait for the same file: a pipe would let go of one reader at a time.
    let body = format!(
        "    printf x > '{}'\n    while [ ! -e \"$here/go\" ]; do sleep 0.02; done\n{RUNS_OK}",
        started.path().display()
    );
    let f = Fixture::new(3, &script(&body, COMMITS_OK, SYNCS_OK));
    let libraries: Vec<PathBuf> = ["a", "b", "c"].iter().map(|name| f.library(name)).collect();
    let ids: Vec<String> = libraries
        .iter()
        .enumerate()
        .map(|(n, root)| f.update(root, "Bio", n as u128))
        .collect();
    // All three workers run together: each is waiting for the same signal.
    started.wait_for(3, WAIT);
    fs::write(f.scratch.root.join("go"), "").unwrap();
    f.settle();
    for (root, id) in libraries.iter().zip(&ids) {
        assert_eq!(f.end_of(id), (JobStatus::Succeeded, String::new()));
        assert_eq!(f.row(root, id).status, "succeeded");
        assert_eq!(f.stored(root, id).len(), 4);
        // Each library's lines are its own.
        assert_eq!(f.shown(id).len(), 4);
    }
    assert_eq!(f.notes.shown().len(), 3);
    assert_eq!(f.job_files(), Vec::<String>::new());
}

// --- the sync a library owes --------------------------------------------------------------------------

/// A library whose first job commits and whose second waits behind it in the same class.
struct Owed {
    f: Fixture,
    root: PathBuf,
    first: String,
    second: String,
    started: Fifo,
    go: Fifo,
    _pipes: Scratch,
}

const COMMITS_ONCE: &str = r#"    if [ -e "$here/ran" ]; then
      echo '{"type":"run_done"}'
    else
      : > "$here/ran"
      echo '{"type":"commit_paths","paths":["Bio/digests/a.md"]}'
      echo '{"type":"run_done"}'
    fi"#;

fn owed(sync: &str) -> Owed {
    owed_in(sync, |_| {})
}

/// [`owed`] for a library that `prepare` has changed before its first job starts.
fn owed_in(sync: &str, prepare: impl FnOnce(&Path)) -> Owed {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let body = format!("{}\n{COMMITS_ONCE}", pauses(&started, &go));
    let scratch = Scratch::new();
    let program = sh(&scratch.root, "worker", &script(&body, COMMITS_OK, sync));
    // No system-wide git configuration reaches the check the bridge makes of a library's remote.
    let bridge = with_sh_worker(
        PythonBridge::for_test(&scratch.root).with_env("GIT_CONFIG_NOSYSTEM", "1"),
        &program,
    )
    .without_serve();
    let f = Fixture::with_bridge(3, scratch, bridge);
    let root = f.library("bio");
    prepare(&root);
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    Owed {
        f,
        root,
        first,
        second,
        started,
        go,
        _pipes: pipes,
    }
}

impl Owed {
    /// The lines of a sync, as the UI got them: the ones that belong to no job.
    fn sync_lines(&self) -> Vec<WorkerEvent> {
        self.f
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::Progress {
                    job: None, line, ..
                } => Some(line),
                _ => None,
            })
            .collect()
    }

    fn warnings(&self) -> Vec<String> {
        self.f
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::SyncWarning { message, .. } => Some(message),
                _ => None,
            })
            .collect()
    }

    /// Lets the first job end and the sync run, then lets the second job through if it starts.
    fn run_to_the_end(&self) {
        self.go.signal(WAIT);
        self.started.wait(WAIT);
        self.go.signal(WAIT);
        self.f.wait_ended(&self.second);
    }
}

/// A library that is a real git repository whose sync remote is a relative path, which is refused.
fn refuse_the_remote(root: &Path) {
    fs::remove_dir_all(root.join(".git")).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "remote.arbor.url", "remotes/library.git"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success());
    }
}

#[test]
fn a_sync_owed_for_a_refused_remote_starts_no_worker_says_why_and_keeps_its_marker() {
    let o = owed_in(SYNCS_OK, refuse_the_remote);
    let marker = sync_owed_marker_path(&o.root).expect("a git library has a lock folder");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"1").unwrap();
    o.run_to_the_end();
    let said = "This library's remote isn't allowed: remotes/library.git";
    // No worker: no `sync`, so nothing was fetched or pushed. Each try is shown as a failed sync
    // is: the commit of the first job owed one, and the file left in the library makes the end of
    // the second job try once more. Nothing tries after that.
    assert_eq!(o.f.calls_to("sync"), Vec::<String>::new());
    assert_eq!(o.warnings(), [said, said]);
    let logged = o.f.log.lines().iter().filter(|l| l.contains(said)).count();
    assert_eq!(logged, 2, "{:?}", o.f.log.lines());
    // The file that says a sync is owed stays, for the next start to find.
    assert!(marker.is_file());
    // The failed sync released the library: both jobs ran.
    assert_eq!(o.f.calls_to("update").len(), 2);
    assert_eq!(o.f.end_of(&o.second).0, JobStatus::Succeeded);
    assert_eq!(o.f.sync_states(&o.root).last(), Some(&SyncState::Idle));
}

#[test]
fn a_clean_sync_owed_by_a_commit_runs_before_the_next_job_and_says_nothing() {
    let o = owed(SYNCS_OK);
    o.run_to_the_end();
    assert_eq!(
        o.f.calls_to("sync"),
        [format!("sync --root {} --if-enabled", o.root.display())]
    );
    assert_eq!(o.sync_lines(), Vec::<WorkerEvent>::new());
    assert_eq!(o.warnings(), Vec::<String>::new());
    // The library was held for the sync and released: the second job started after it.
    let events = o.f.sink.events();
    let syncing = events
        .iter()
        .position(
            |event| matches!(event, CoreEvent::SyncState(row) if row.state == SyncState::Syncing),
        )
        .expect("the library was held for its sync");
    let released = syncing
        + events[syncing..]
            .iter()
            .position(
                |event| matches!(event, CoreEvent::SyncState(row) if row.state == SyncState::Idle),
            )
            .expect("and let go");
    let second_started = events
        .iter()
        .position(
            |event| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == o.second),
        )
        .unwrap();
    assert!(syncing < released && released < second_started);
    assert_eq!(o.f.end_of(&o.first).0, JobStatus::Succeeded);
    assert_eq!(o.f.end_of(&o.second).0, JobStatus::Succeeded);
    assert_eq!(
        o.f.calls_to("sync").len(),
        1,
        "the second job wrote nothing"
    );
}

#[test]
fn a_sync_that_changed_head_tells_the_ui_to_reload_the_library() {
    let o = owed(
        r#"    echo '{"ok":true,"action":"integrated","commit":"55f96fc","head_changed":true}'"#,
    );
    o.run_to_the_end();
    assert_eq!(
        o.sync_lines(),
        parsed(&[r#"{"type":"sync_done","action":"integrated","commit":"55f96fc"}"#])
    );
    assert_eq!(o.warnings(), Vec::<String>::new());
}

#[test]
fn a_sync_that_stops_on_a_conflict_holds_the_library_until_it_is_resolved() {
    let o = owed(
        "    echo '{\"type\":\"sync_conflict\",\"files\":[\"Bio/course.md\"],\"message\":\"m\"}'\n    exit 2",
    );
    let second_started = listen(&o.started);
    o.go.signal(WAIT);
    o.f.wait_finished(&o.first);
    o.f.sink.wait_until("the conflict", |events| {
        events.iter().any(
            |event| matches!(event, CoreEvent::SyncState(row) if row.state == SyncState::Conflict),
        )
    });
    o.f.settle();
    // The conflict reached the UI as a line of its own, and the next job did not start.
    let lines = o.sync_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0],
        WorkerEvent::parse(r#"{"type":"sync_conflict","files":["Bio/course.md"],"message":"m"}"#)
    );
    // The library is held for the conflict before the line that opens the dialog is shown.
    let events = o.f.sink.events();
    let held = events
        .iter()
        .position(
            |event| matches!(event, CoreEvent::SyncState(row) if row.state == SyncState::Conflict),
        )
        .unwrap();
    let said = events
        .iter()
        .position(|event| matches!(event, CoreEvent::Progress { job: None, .. }))
        .unwrap();
    assert!(held < said, "the line came before the hold: {events:#?}");
    assert!(
        second_started.recv_timeout(NOTHING).is_err(),
        "the next job started while the library was held for a conflict"
    );
    assert_eq!(o.f.row(&o.root, &o.second).status, "queued");
    assert_eq!(o.f.sync_states(&o.root).last(), Some(&SyncState::Conflict));
    // Resolving it lets the library go on.
    o.f.runner
        .advance(o.f.hub.conflict_resolved(o.root.to_str().unwrap()));
    second_started
        .recv_timeout(WAIT)
        .expect("the second job started");
    o.go.signal(WAIT);
    o.f.wait_ended(&o.second);
    assert_eq!(o.f.end_of(&o.second).0, JobStatus::Succeeded);
    assert_eq!(o.f.calls_to("sync").len(), 1);
}

#[test]
fn a_sync_that_fails_is_a_warning_and_never_a_job_failure() {
    let o = owed("    echo 'network down' >&2\n    exit 1");
    o.run_to_the_end();
    let warnings = o.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("network down"), "{warnings:?}");
    assert_eq!(o.f.end_of(&o.first).0, JobStatus::Succeeded);
    assert_eq!(o.f.end_of(&o.second).0, JobStatus::Succeeded);
    assert_eq!(o.f.row(&o.root, &o.first).status, "succeeded");
    // The library was released: the second job ran.
    assert_eq!(o.f.calls_to("update").len(), 2);
}

#[test]
fn a_sync_that_cannot_start_still_releases_the_library() {
    let scratch = Scratch::new();
    let started_dir = Scratch::new();
    let started = Fifo::new(started_dir.dir.path(), "started");
    let go = Fifo::new(started_dir.dir.path(), "go");
    let body = format!("{}\n{COMMITS_ONCE}", pauses(&started, &go));
    let program = sh(
        &scratch.root,
        "worker",
        &script(&body, COMMITS_OK, SYNCS_OK),
    );
    // The sync is the only call that goes to a worker that is gone after the first job.
    let bridge = with_sh_worker(PythonBridge::for_test(&scratch.root), &program).without_serve();
    let f = Fixture::with_bridge(3, scratch, bridge);
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    fs::write(&program, "#!/bin/sh\nexit 1\n").unwrap();
    go.signal(WAIT);
    f.wait_finished(&first);
    // The commit and the sync both failed for want of a worker; the second job still ran its turn.
    f.wait_finished(&second);
    f.settle();
    assert_eq!(f.end_of(&first).0, JobStatus::Failed);
    assert_eq!(f.end_of(&second).0, JobStatus::Failed);
    assert_eq!(
        f.hub
            .read(|sched| sched.running_in_library(root.to_str().unwrap())),
        0
    );
}

#[test]
fn a_sync_that_panics_still_releases_the_library() {
    let o = owed(SYNCS_OK);
    // The bridge reads the settings on the thread of the call it makes. The first read from here
    // is the commit's, on the first job's thread; the second is the sync's, on its own.
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    o.f.bridge.connect(Links {
        secrets: Arc::new(MemorySecretStore::new()),
        log: capture_log().0,
        settings: Arc::new(move || {
            if counted.fetch_add(1, Ordering::SeqCst) == 1 {
                panic!("the settings could not be read");
            }
            Settings::default()
        }),
        clock: fixed_clock(),
        block_remote_api: true,
    });
    o.run_to_the_end();
    // The commit's, the sync's (the one that panicked) and the second job's own.
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    assert_eq!(
        o.f.calls_to("sync"),
        Vec::<String>::new(),
        "the sync never reached a worker"
    );
    // The library was let go when the sync's thread was unwound: the second job ran its turn.
    assert_eq!(o.f.end_of(&o.second).0, JobStatus::Succeeded);
    assert_eq!(
        o.f.hub
            .read(|sched| sched.running_in_library(o.root.to_str().unwrap())),
        0
    );
    assert_eq!(o.f.sync_states(&o.root).last(), Some(&SyncState::Idle));
}

#[test]
fn cancelling_a_waiting_job_starts_the_jobs_that_waited_behind_it() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    // Only the first worker waits to be let go; the one that comes after it tells the test it
    // started and ends.
    let body = format!(
        "    if mkdir \"$here/first\" 2>/dev/null; then\n{}\n    else\n    printf x > '{}'\n    fi",
        pauses(&started, &go),
        started.path().display()
    );
    let f = Fixture::new(3, &script(&body, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    // A job that takes the whole library waits for the class that runs, and the later job of
    // another class waits behind it.
    let mut whole = f.row_for(&root, "Bio", 2, false, "claude");
    whole.scope = JobScope::Library {
        root: root.to_string_lossy().into_owned(),
    };
    let blocker = whole.id.clone();
    f.runner
        .submit(whole, f.update_spec(&root, "Bio", "claude"), "Bio");
    let behind = f.update(&root, "Chem", 3);
    assert_eq!(f.row(&root, &behind).status, "queued");
    // Cancelling the one in front lets it go, though the first job still runs.
    f.runner.cancel(&blocker);
    started.wait(WAIT);
    f.wait_finished(&behind);
    assert_eq!(f.row(&root, &first).status, "running");
    go.signal(WAIT);
    f.wait_ended(&first);
    f.wait_ended(&behind);
    assert_eq!(f.row(&root, &blocker).status, "cancelled");
    assert_eq!(f.end_of(&behind).0, JobStatus::Succeeded);
}

// --- notifications ------------------------------------------------------------------------------------

#[test]
fn every_end_of_every_operation_is_a_notification_with_the_title_and_body_of_v063() {
    let cases: [(&str, &str, &str, &str); 3] = [
        (RUNS_OK, "finished", "succeeded", "succeeded"),
        (
            "    echo '{\"type\":\"error\",\"message\":\"the provider said no\"}'\n    exit 1",
            "failed",
            "failed",
            "the provider said no",
        ),
        (
            "    echo '{\"type\":\"cancelled\"}'",
            "cancelled",
            "cancelled",
            "cancelled",
        ),
    ];
    for study in [false, true] {
        let operation = if study { "generate" } else { "update" };
        for (job, word, status, body) in cases {
            let f = Fixture::new(3, &script(job, COMMITS_OK, SYNCS_OK));
            let root = f.library("bio");
            let id = if study {
                f.study(&root, "Bio", 1)
            } else {
                f.update(&root, "Bio", 1)
            };
            f.wait_ended(&id);
            assert_eq!(
                f.notes.shown(),
                [(format!("Arbor {operation} {word}"), body.to_string())],
                "{operation} {status}"
            );
            let (ended, summary) = f.end_of(&id);
            assert_eq!(RowStatusWord::of(ended), status);
            // The event's summary is the row's, and the body is the summary or the status word.
            assert_eq!(summary == body, status == "failed");
        }
    }
}

struct RowStatusWord;

impl RowStatusWord {
    fn of(status: JobStatus) -> &'static str {
        RowStatus::from(status).as_str()
    }
}

#[test]
fn a_notifier_that_panics_loses_neither_the_end_of_a_job_nor_the_start_of_the_next() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let calls = Arc::new(Mutex::new(0));
    let f = Fixture::with_notifier(
        3,
        &script(
            &format!("{}\n{RUNS_OK}", pauses(&started, &go)),
            COMMITS_OK,
            SYNCS_OK,
        ),
        Arc::new(Panics(calls.clone())),
    );
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    go.signal(WAIT);
    // The first job's end was recorded, and the second was started, though the notifier failed.
    started.wait(WAIT);
    go.signal(WAIT);
    f.wait_ended(&second);
    assert_eq!(f.end_of(&first).0, JobStatus::Succeeded);
    assert_eq!(f.end_of(&second).0, JobStatus::Succeeded);
    assert_eq!(f.row(&root, &first).status, "succeeded");
    assert_eq!(f.row(&root, &second).status, "succeeded");
    assert_eq!(*calls.lock().unwrap(), 2);
    assert!(
        f.log
            .lines()
            .iter()
            .any(|line| line.contains("the notifier panicked")),
        "{:?}",
        f.log.lines()
    );
}

#[test]
fn a_notifier_that_blocks_holds_only_the_thread_of_the_job_that_ended() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    let f = Fixture::with_notifier(
        3,
        &script(
            &format!("{}\n{RUNS_OK}", pauses(&started, &go)),
            COMMITS_OK,
            SYNCS_OK,
        ),
        Arc::new(Blocks {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        }),
    );
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    go.signal(WAIT);
    // The notification of the first end is stuck, and the job after it still starts and ends.
    entered.recv_timeout(WAIT).expect("the notifier was called");
    f.wait_finished(&first);
    started.wait(WAIT);
    go.signal(WAIT);
    f.wait_finished(&second);
    assert_eq!(f.row(&root, &first).status, "succeeded");
    assert_eq!(f.row(&root, &second).status, "succeeded");
    // Waiting for the runner to go idle ends only when the notifier lets go.
    assert!(!f.runner.wait_idle(NOTHING));
    release.send(()).unwrap();
    release.send(()).unwrap();
    f.settle();
}

/// How one job's row ended: status, exit code and error summary.
type Ended = (String, Option<i32>, Option<String>);

/// What a scenario leaves behind that a notifier must not change: the events, with the job and
/// library names replaced, the rows, and the stored lines.
fn trace(notifier: Arc<dyn Notifier>) -> (Vec<String>, Vec<Ended>, Vec<Vec<String>>) {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let body = format!("{}\n{COMMITS_ONCE}", pauses(&started, &go));
    let f = Fixture::with_notifier(3, &script(&body, COMMITS_OK, SYNCS_OK), notifier);
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let second = f.update(&root, "Bio", 2);
    go.signal(WAIT);
    started.wait(WAIT);
    go.signal(WAIT);
    f.wait_ended(&second);
    f.settle();
    let names = [
        (first.clone(), "FIRST".to_string()),
        (second.clone(), "SECOND".to_string()),
        (root.to_string_lossy().into_owned(), "ROOT".to_string()),
    ];
    let events = f
        .sink
        .events()
        .iter()
        .map(|event| {
            let mut text = format!("{event:?}");
            for (from, to) in &names {
                text = text.replace(from.as_str(), to);
            }
            text
        })
        .collect();
    let rows = [&first, &second]
        .iter()
        .map(|id| {
            let row = f.row(&root, id);
            (row.status, row.exit_code, row.error_summary)
        })
        .collect();
    let stored = [&first, &second]
        .iter()
        .map(|id| f.stored(&root, id))
        .collect();
    (events, rows, stored)
}

#[test]
fn a_notifier_that_does_nothing_changes_nothing_else() {
    let recording = trace(Arc::new(Notes::default()));
    let silent = trace(Arc::new(Silent));
    let failing = trace(Arc::new(Panics(Arc::new(Mutex::new(0)))));
    assert!(recording.0.len() > 10, "{:#?}", recording.0);
    assert_eq!(silent, recording);
    assert_eq!(failing, recording);
}

// --- the quit ------------------------------------------------------------------------------------------

#[test]
fn quitting_cancels_every_job_and_none_of_them_is_notified() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let job = format!(
        "    printf x > '{}'\n{UNTIL_CANCELLED}\n    echo '{{\"type\":\"cancelled\"}}'",
        started.path().display()
    );
    let f = Fixture::new(3, &script(&job, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let running = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let waiting = f.update(&root, "Bio", 2);
    f.runner.stop_for_quit();
    f.settle();
    assert_eq!(f.end_of(&running), (JobStatus::Cancelled, String::new()));
    // The running job's end let the waiting one go, and it saw the quit.
    assert_eq!(
        f.end_of(&waiting),
        (
            JobStatus::Cancelled,
            "Cancelled before it started".to_string()
        )
    );
    assert_eq!(f.row(&root, &running).status, "cancelled");
    assert_eq!(f.row(&root, &waiting).status, "cancelled");
    assert!(f.notes.shown().is_empty(), "{:?}", f.notes.shown());
    assert_eq!(f.job_files(), Vec::<String>::new());
    assert_eq!(f.calls_to("update").len(), 1, "the waiting job never ran");
}

#[test]
fn a_job_released_after_the_quit_ends_cancelled_without_starting_and_without_a_notification() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    f.runner.stop_for_quit();
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Cancelled,
            "Cancelled before it started".to_string()
        )
    );
    assert!(f.calls().is_empty());
    assert!(f.notes.shown().is_empty());
}

#[test]
fn a_job_that_ends_another_way_while_the_app_quits_is_still_notified() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    // This worker ignores the cancel file and finishes its work.
    let f = Fixture::new(
        3,
        &script(
            &format!("{}\n{RUNS_OK}", pauses(&started, &go)),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    go.signal(WAIT);
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
    assert_eq!(f.notes.shown().len(), 1);
}

#[test]
fn a_cancel_by_the_user_is_notified_and_a_cancel_by_the_quit_is_not() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let job = format!(
        "    printf x > '{}'\n{UNTIL_CANCELLED}\n    echo '{{\"type\":\"cancelled\"}}'",
        started.path().display()
    );
    let f = Fixture::new(3, &script(&job, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let by_user = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.cancel(&by_user);
    f.wait_ended(&by_user);
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update cancelled".to_string(),
            "cancelled".to_string()
        )]
    );
    let by_quit = f.update(&root, "Chem", 2);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    f.wait_ended(&by_quit);
    assert_eq!(f.notes.shown().len(), 1, "{:?}", f.notes.shown());
}

// --- a quit that kills the work -----------------------------------------------------------------------

const STOPPED_BY_THE_QUIT: &str = "Stopped when Arbor quit";
const STOPPED_WITH_FILES: &str = "Stopped when Arbor quit; the files it wrote may not be committed";

/// A worker that lists a digest it wrote and then waits, as a provider call that takes a while
/// does: it never looks at its cancel file, so only the bridge's shutdown ends it.
fn writes_then_waits(started: &Fifo, go: &Fifo) -> String {
    format!(
        "    echo '{{\"type\":\"commit_paths\",\"paths\":[\"Bio/digests/a.md\"]}}'\n{}",
        pauses(started, go)
    )
}

fn assert_cut_short_by_the_quit(f: &Fixture, root: &Path, id: &str, summary: &str) {
    assert_eq!(
        f.end_of(id),
        (JobStatus::Cancelled, summary.to_string()),
        "{:?}",
        f.notes.shown()
    );
    let row = f.row(root, id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.error_summary.as_deref(), Some(summary));
    assert!(f.notes.shown().is_empty(), "{:?}", f.notes.shown());
    assert_eq!(f.job_files(), Vec::<String>::new());
    let stored = f.stored(root, id);
    assert!(
        stored
            .last()
            .is_some_and(|line| line.starts_with(r#"{"type":"worker_exit""#)),
        "{stored:?}"
    );
}

#[test]
fn a_job_the_quit_stops_by_killing_its_worker_ends_cancelled_and_is_not_notified() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(
        3,
        &script(&writes_then_waits(&started, &go), COMMITS_OK, SYNCS_OK),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    // The worker printed the line before it said that it started, but the runner reads it in its
    // own time, and a stopped call passes no more lines.
    f.sink.wait_until("the file the worker listed", |events| {
        events.iter().any(|event| {
            matches!(
                event,
                CoreEvent::Progress {
                    line: WorkerEvent::CommitPaths { .. },
                    ..
                }
            )
        })
    });
    f.runner.stop_for_quit();
    f.bridge.shutdown();
    f.wait_ended(&id);
    assert_cut_short_by_the_quit(&f, &root, &id, STOPPED_WITH_FILES);
    assert!(f.calls_to("commit-written").is_empty(), "{:?}", f.calls());
}

#[test]
fn a_worker_the_quit_kills_before_it_listed_any_file_says_only_that_it_was_stopped() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(3, &script(&pauses(&started, &go), COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    f.bridge.shutdown();
    f.wait_ended(&id);
    assert_cut_short_by_the_quit(&f, &root, &id, STOPPED_BY_THE_QUIT);
}

#[test]
fn a_commit_the_quit_kills_after_the_worker_ended_by_itself_ends_cancelled_and_is_not_notified() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(
        3,
        &script(
            &format!("{WRITES_A_FILE}\n    exit 0"),
            &pauses(&started, &go),
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    f.bridge.shutdown();
    f.wait_ended(&id);
    assert_cut_short_by_the_quit(&f, &root, &id, STOPPED_WITH_FILES);
    assert_eq!(f.calls_to("commit-written").len(), 1);
    assert!(f.calls_to("sync").is_empty(), "{:?}", f.calls());
}

#[test]
fn a_shutdown_that_kills_a_job_without_the_quit_before_it_is_a_quit_cancel_too() {
    // The shutdown is the last step of a quit: nobody is left to read the notification.
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(3, &script(&pauses(&started, &go), COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.bridge.shutdown();
    f.wait_ended(&id);
    assert_cut_short_by_the_quit(&f, &root, &id, STOPPED_BY_THE_QUIT);
}

#[test]
fn a_job_the_quit_told_to_cancel_whose_worker_fails_by_itself_stays_failed_and_notified() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(
        3,
        &script(
            &format!(
                "{}\n    echo '{{\"type\":\"error\",\"message\":\"the provider said no\"}}'\n    exit 1",
                pauses(&started, &go)
            ),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    go.signal(WAIT);
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id).0, JobStatus::Failed);
    assert_eq!(
        f.notes.shown(),
        [(
            "Arbor update failed".to_string(),
            "the provider said no".to_string()
        )]
    );
}

// --- no sync starts after the quit --------------------------------------------------------------------------

#[test]
fn a_sync_a_job_end_owes_is_not_started_after_the_quit_and_everything_is_left_for_the_next_start() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let f = Fixture::new(
        3,
        &script(
            &format!("{}\n{WRITES_A_FILE}", pauses(&started, &go)),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let marker = sync_owed_marker_path(&root).expect("a git library has a lock folder");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"1").unwrap();
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    f.runner.stop_for_quit();
    go.signal(WAIT);
    // `wait_ended` also returns: no thread is left waiting for a sync that never began.
    f.wait_ended(&id);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
    assert!(f.calls_to("sync").is_empty(), "{:?}", f.calls());
    assert!(marker.is_file(), "the owed sync's file was taken");
    // The hub was never told that the sync was done: the library is still held for it.
    assert!(f.hub.read(|sched| sched.is_held(root.to_str().unwrap())));
    assert_eq!(f.sync_states(&root).last(), Some(&SyncState::Syncing));
}

#[test]
fn a_sync_handed_to_the_runner_after_the_quit_is_not_started() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    f.runner.stop_for_quit();
    f.runner.advance(Next {
        launch: Vec::new(),
        syncs: vec![(root.to_string_lossy().into_owned(), SyncKind::Commit)],
    });
    f.settle();
    assert!(f.calls().is_empty(), "{:?}", f.calls());
    assert!(f.sync_states(&root).is_empty());
}

// --- a panic in a job's thread -----------------------------------------------------------------------------

#[test]
fn a_job_whose_thread_panics_is_ended_as_failed_and_the_next_job_still_starts() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    // The bridge reads the settings on the job's thread to make the worker's environment: a
    // reader that panics is a panic where a bug of the runner's own would be.
    f.bridge.connect(Links {
        secrets: Arc::new(MemorySecretStore::new()),
        log: capture_log().0,
        settings: Arc::new(|| panic!("the settings could not be read")),
        clock: fixed_clock(),
        block_remote_api: true,
    });
    let root = f.library("bio");
    let first = f.update(&root, "Bio", 1);
    let second = f.update(&root, "Bio", 2);
    f.wait_ended(&second);
    f.settle();
    for id in [&first, &second] {
        assert_eq!(
            f.end_of(id),
            (
                JobStatus::Failed,
                "Internal error: the settings could not be read".to_string()
            )
        );
        let row = f.row(&root, id);
        assert_eq!(row.status, "failed");
        assert_eq!(row.exit_code, Some(-1));
    }
    // The second one only started because the first one's end freed its class.
    assert_eq!(
        f.notes.shown(),
        [
            (
                "Arbor update failed".to_string(),
                "Internal error: the settings could not be read".to_string()
            ),
            (
                "Arbor update failed".to_string(),
                "Internal error: the settings could not be read".to_string()
            ),
        ]
    );
    assert!(f.calls().is_empty());
    assert_eq!(f.job_files(), Vec::<String>::new());
    assert_eq!(
        f.hub
            .read(|sched| sched.running_in_library(root.to_str().unwrap())),
        0
    );
}

// --- the sign-in answer ----------------------------------------------------------------------------------------

#[test]
fn a_provider_that_says_it_is_not_signed_in_loses_its_cached_answer() {
    let f = Fixture::new(
        3,
        &script(
            "    echo '{\"type\":\"auth_failed\"}'\n    exit 3",
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let now = Instant::now();
    f.auth
        .check("claude")
        .finish(now, json!({"authenticated": true}));
    f.auth
        .check("grok")
        .finish(now, json!({"authenticated": true}));
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    let (status, summary) = f.end_of(&id);
    assert_eq!(status, JobStatus::Failed);
    assert!(summary.ends_with("is not authenticated"), "{summary}");
    assert_eq!(f.auth.get("claude", now, false), None);
    assert!(f.auth.get("grok", now, false).is_some());
}

#[test]
fn a_sign_in_the_worker_words_itself_still_loses_the_cached_answer_as_its_line_streams_by() {
    // The reason holds none of the words the summary of a missing sign-in has, so the job's
    // summary alone would not tell the cache; the line does.
    let f = Fixture::new(
        3,
        &script(
            "    echo '{\"type\":\"auth_failed\",\"reason\":\"run claude login first\"}'\n    exit 3",
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let now = Instant::now();
    f.auth
        .check("claude")
        .finish(now, json!({"authenticated": true}));
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (JobStatus::Failed, "run claude login first".to_string())
    );
    assert_eq!(f.auth.get("claude", now, false), None);
}

// --- the database is locked while lines stream --------------------------------------------------------------------

#[test]
fn a_locked_database_does_not_slow_the_worker_and_every_line_is_stored_in_order_after() {
    const LINES: usize = 20_000;
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let wrote = Fifo::new(pipes.dir.path(), "wrote");
    let body = format!(
        r#"{}
    i=0
    while [ $i -lt {LINES} ]; do
      echo "{{\"type\":\"progress\",\"message\":\"line $i of padding padding padding padding\"}}"
      i=$((i+1))
    done
    printf x > '{}'"#,
        pauses(&started, &go),
        wrote.path().display()
    );
    let f = Fixture::with_limits(
        3,
        &script(&body, COMMITS_OK, SYNCS_OK),
        Limits {
            retry_pause: Duration::from_millis(10),
            ..Limits::default()
        },
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let lock = WriteLock::take(&f.scratch, &root);
    go.signal(WAIT);
    // The worker prints about two megabytes, and reaches its end while nothing can be stored: the
    // runner kept reading its output.
    wrote.wait(WAIT);
    assert!(
        !f.ended(&id),
        "the job ended while its lines could not be stored"
    );
    // The runner goes on reading what the worker printed, and the UI gets every line.
    let job = id.clone();
    f.sink.wait_until("every line to be shown", move |events| {
        events
            .iter()
            .filter(|event| {
                matches!(event, CoreEvent::Progress { job: Some(j), .. } if j.as_str() == job)
            })
            .count()
            >= LINES
    });
    assert!(
        !f.ended(&id),
        "the job ended while its lines could not be stored"
    );
    lock.release();
    // Looked at when the end is announced, not when the runner has gone idle: every line is there
    // by then.
    f.wait_finished(&id);
    let stored = f.stored(&root, &id);
    f.settle();
    assert_eq!(stored.len(), LINES + 1);
    for (n, line) in stored[..LINES].iter().enumerate() {
        assert!(
            line.starts_with(&format!(
                "{{\"type\":\"progress\",\"message\":\"line {n} of"
            )),
            "line {n}: {line}"
        );
    }
    assert_eq!(stored[LINES], r#"{"type":"worker_exit","code":0}"#);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
}

#[test]
fn the_files_of_a_job_are_removed_when_it_ends_whatever_way_it_ends() {
    for (job, status) in [
        (RUNS_OK, JobStatus::Succeeded),
        ("    exit 1", JobStatus::Failed),
        ("    echo '{\"type\":\"cancelled\"}'", JobStatus::Cancelled),
    ] {
        let f = Fixture::new(3, &script(job, COMMITS_OK, SYNCS_OK));
        let root = f.library("bio");
        let id = f.update(&root, "Bio", 1);
        f.wait_ended(&id);
        assert_eq!(f.end_of(&id).0, status);
        assert_eq!(f.job_files(), Vec::<String>::new(), "{status:?}");
    }
    // The plan the worker read was written for it, in the job folder.
    let f = Fixture::new(
        3,
        &script(
            r#"    plan=""
    for a in "$@"; do if [ "$prev" = "--plan" ]; then plan=$a; fi; prev=$a; done
    cp "$plan" "$here/plan-seen.json"
    echo '{"type":"run_done"}'"#,
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    let plan: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.scratch.root.join("plan-seen.json")).unwrap())
            .unwrap();
    assert_eq!(plan["courses"], json!(["Bio"]));
    assert_eq!(plan["selections"][0]["path"], "Bio/a.pdf");
    assert_eq!(f.job_files(), Vec::<String>::new());
}

// --- a worker or a commit that dies, and a job whose row can't be written ------------------------------------

#[test]
fn a_worker_killed_by_a_signal_is_a_failure() {
    let f = Fixture::new(
        3,
        &script(
            "    echo '{\"type\":\"run_started\"}'\n    kill -9 $$",
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (JobStatus::Failed, "worker exited with code -1".to_string())
    );
    assert_eq!(f.row(&root, &id).exit_code, Some(-1));
}

#[test]
fn a_commit_killed_by_a_signal_is_a_failure() {
    let f = Fixture::new(3, &script(WRITES_A_FILE, "    kill -9 $$", SYNCS_OK));
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(
        f.end_of(&id),
        (
            JobStatus::Failed,
            "commit-written exited with -1".to_string()
        )
    );
}

#[test]
fn a_worker_that_failed_keeps_its_own_message_when_its_commit_fails_too() {
    let f = Fixture::new(
        3,
        &script(
            r#"    echo '{"type":"commit_paths","paths":["Bio/digests/a.md"]}'
    echo '{"type":"error","message":"the model refused"}'
    exit 1"#,
            "    echo 'index.lock exists' >&2\n    exit 1",
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let id = f.update(&root, "Bio", 1);
    f.wait_ended(&id);
    assert_eq!(f.calls_to("commit-written").len(), 1);
    assert_eq!(
        f.end_of(&id),
        (JobStatus::Failed, "the model refused".to_string())
    );
}

#[test]
fn a_job_whose_row_cannot_be_marked_started_still_runs() {
    let f = Fixture::new(3, &script(RUNS_OK, COMMITS_OK, SYNCS_OK));
    let root = f.library("bio");
    let ticket = f.row_for(&root, "Bio", 1, false, "claude");
    let id = ticket.id.clone();
    let lock = WriteLock::take(&f.scratch, &root);
    f.runner
        .submit(ticket, f.update_spec(&root, "Bio", "claude"), "Bio");
    // Said after the row's write has given up.
    let job = id.clone();
    f.sink.wait_until("the job to start", move |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == job))
    });
    lock.release();
    f.wait_ended(&id);
    assert!(
        f.log
            .lines()
            .iter()
            .any(|line| line.contains("could not mark job")),
        "{:?}",
        f.log.lines()
    );
    assert_eq!(f.calls_to("update").len(), 1);
    assert_eq!(f.end_of(&id).0, JobStatus::Succeeded);
}

#[test]
fn a_quit_does_not_wait_for_a_locked_database_whatever_waits_in_the_queue() {
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let f = Fixture::new(
        3,
        &script(
            &format!(
                "    printf x > '{}'\n{UNTIL_CANCELLED}\n    echo '{{\"type\":\"cancelled\"}}'",
                started.path().display()
            ),
            COMMITS_OK,
            SYNCS_OK,
        ),
    );
    let root = f.library("bio");
    let running = f.update(&root, "Bio", 1);
    started.wait(WAIT);
    let waiting = [2, 3].map(|at| f.update(&root, "Bio", at));
    let lock = WriteLock::take(&f.scratch, &root);
    let start = Instant::now();
    f.runner.stop_for_quit();
    let took = start.elapsed();
    lock.release();
    // One write would have waited out the busy timeout.
    assert!(took < arbor_core::db::BUSY_TIMEOUT, "{took:?}");
    f.settle();
    for id in waiting.iter().chain([&running]) {
        assert_eq!(f.end_of(id).0, JobStatus::Cancelled);
    }
    assert!(f.notes.shown().is_empty(), "{:?}", f.notes.shown());
}
