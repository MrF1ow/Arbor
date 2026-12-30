//! A job the hub released before a quit began, and that is at its row being marked as started
//! when the quit begins, ends cancelled without starting: it is not announced as started, its
//! worker is never asked, nobody is notified, and its row is closed. The job's thread is held
//! inside the clock, at the first time it asks for, which is the stamp of its row, so the order is
//! made and not waited for.

mod common;
mod core_support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use arbor_core::api::jobs::{list_jobs, ListJobsArgs};
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::job_args::cancel_file_path;
use arbor_core::{Clock, How};
use common::files::StepClock;
use common::{assert_library_is_scratch, RecordingNotifier};
use core_support::{make_repository, submit_update, until, Setup, WAIT};

/// A clock that, once armed, holds the first thread whose name starts with `prefix` inside `now`
/// until it is opened.
struct GateClock {
    inner: StepClock,
    prefix: &'static str,
    armed: AtomicBool,
    /// Whether the thread is inside, and whether the gate is open.
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl GateClock {
    fn new(prefix: &'static str) -> Arc<GateClock> {
        Arc::new(GateClock {
            inner: StepClock::new(),
            prefix,
            armed: AtomicBool::new(false),
            state: Mutex::new((false, false)),
            changed: Condvar::new(),
        })
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Whether the thread has come into the clock.
    fn held(&self) -> bool {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, WAIT, |state| !state.0)
            .unwrap();
        state.0
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

impl Clock for GateClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        let mine = std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with(self.prefix));
        if mine && self.armed.swap(false, Ordering::SeqCst) {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            self.changed.notify_all();
            let _open = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(30), |state| !state.1)
                .unwrap();
        }
        self.inner.now()
    }
}

/// The job's thread goes to the job's gate, the thread that asks the jobs to stop to the other.
struct TwoGates {
    job: Arc<GateClock>,
    asks: Arc<GateClock>,
}

impl Clock for TwoGates {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        let asking = std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with("arbor-quit-asks"));
        if asking {
            self.asks.now()
        } else {
            self.job.now()
        }
    }
}

/// Makes a job whose thread is held at its row's stamp, begins the quit, and lets the job go on.
/// With `asking_held` the thread that asks the jobs to stop is held too, until the job has ended.
fn the_quit_begins_while_the_row_is_marked(asking_held: bool) {
    let job = GateClock::new("job-");
    let asks = GateClock::new("arbor-quit-asks");
    let (mut setup, root) = Setup::new().with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    make_repository(&root, Some("me@x.org"));
    std::fs::create_dir_all(root.join("Bio")).unwrap();
    std::fs::write(root.join("Bio/a.pdf"), "pdf").unwrap();
    let notes = Arc::new(RecordingNotifier::default());
    setup.quit_grace = Some(Duration::from_secs(3600));
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.notifier = Some(notes.clone());
    setup.clock = Some(Arc::new(TwoGates {
        job: job.clone(),
        asks: asks.clone(),
    }));
    let run = setup
        .with_worker(
            r#"echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  update) echo '{"type":"run_started"}'; echo '{"type":"run_done"}' ;;
  *) echo '{}' ;;
esac"#,
        )
        .start();
    // A held call keeps the grace open.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (began, began_rx) = std::sync::mpsc::channel::<()>();
    let held = run.core.call("held", How::own(), move || {
        began.send(()).unwrap();
        let _ = released.recv();
        Ok(())
    });
    began_rx.recv_timeout(WAIT).unwrap();
    job.arm();
    if asking_held {
        asks.arm();
    }
    let id = submit_update(&run.core, &root, "Bio", 1);
    assert!(job.held(), "the job's thread never asked the clock");
    let since = run.events.all().len();
    run.core.begin_quit();
    if asking_held {
        // The quit has refused starts when it makes the thread that asks the jobs to stop.
        assert!(asks.held(), "the thread that asks never asked the clock");
    } else {
        // The asking has told the running job to stop once its cancel file is there.
        let flag = cancel_file_path(run.core.runner().files(), &id);
        assert!(
            until(WAIT, || flag.exists()),
            "the job was never told to stop"
        );
    }
    job.open();
    let ended = |event: &CoreEvent| matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == id);
    assert!(
        until(WAIT, || run.events.all().iter().any(ended)),
        "the job never ended"
    );
    // The row is closed (the lookup still answers during the quit).
    let row_status = || {
        list_jobs(
            &run.core,
            ListJobsArgs {
                root: root.to_string_lossy().into_owned(),
                limit: None,
            },
        )
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .map(|row| row.status)
    };
    assert!(
        until(WAIT, || row_status().as_deref() == Some("cancelled")),
        "the job's row is {:?}",
        row_status()
    );
    asks.open();
    release.send(()).unwrap();
    held.wait().unwrap();
    run.core.shutdown();

    let after: Vec<CoreEvent> = run.events.all().into_iter().skip(since).collect();
    assert!(
        !after
            .iter()
            .any(|event| matches!(event, CoreEvent::JobStarted(_))),
        "a job was announced as started after the quit began: {after:?}"
    );
    let calls = std::fs::read_to_string(run.scratch.root.join("calls")).unwrap_or_default();
    assert!(
        !calls.lines().any(|call| call.starts_with("update")),
        "the worker was asked for the job after the quit began: {calls:?}"
    );
    let ends: Vec<&CoreEvent> = after.iter().filter(|event| ended(event)).collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    match ends[0] {
        CoreEvent::JobFinished {
            status, summary, ..
        } => {
            assert_eq!(*status, JobStatus::Cancelled);
            assert_eq!(summary, "Cancelled before it started");
        }
        other => panic!("{other:?}"),
    }
    assert!(notes.0.lock().unwrap().is_empty(), "{:?}", notes.0.lock());
}

#[test]
fn a_job_whose_row_is_being_marked_when_the_quit_begins_is_cancelled_without_starting() {
    the_quit_begins_while_the_row_is_marked(false);
}

#[test]
fn a_job_whose_row_is_being_marked_while_the_quit_is_slow_to_ask_is_cancelled_without_starting() {
    the_quit_begins_while_the_row_is_marked(true);
}
