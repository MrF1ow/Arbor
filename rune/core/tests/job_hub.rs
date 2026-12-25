//! The job hub: which jobs run and wait, the marker and sync states that go with them, the rows
//! and the events. Every library is made in the scratch folder; the hub's markers go in its `.git`.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use arbor_core::db::with_connection;
use arbor_core::events::{
    CoreEvent, EventSink, JobId, JobStatus, SyncState, SyncStateRow, WorkerEvent,
};
use arbor_core::job_hub::{
    operation_for, queue_reason, queued_line, started_event, CancelOutcome, JobHub, ManualSync,
    Next, QueueReason,
};
use arbor_core::job_rows::{JobSummary, RowStatus, Spared, ARBOR_CLOSED_SUMMARY};
use arbor_core::job_scheduler::{
    Admit, JobKind, JobScheduler, JobScope, JobTicket, LaunchSpec, RemoveOnDrop, Selection,
    SyncKind, SyncOutcome,
};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::repo_locks::{jobs_running_marker_path, sync_owed_marker_path};
use arbor_core::{ApiError, ErrorKind, SystemClock};
use common::write_lock::WriteLock;
use common::{capture_log, fixed_clock, library_in, CollectSink, LogLines, Scratch};

struct Fixture {
    scratch: Scratch,
    hub: Arc<JobHub>,
    sink: Arc<CollectSink>,
    log: LogLines,
}

impl Fixture {
    fn new(cap: usize) -> Fixture {
        let scratch = Scratch::new();
        let sink = Arc::new(CollectSink::default());
        let (log, lines) = capture_log();
        let hub = Arc::new(JobHub::new(cap, sink.clone(), log, fixed_clock()));
        Fixture {
            scratch,
            hub,
            sink,
            log: lines,
        }
    }

    /// A library that looks like a git repository (the markers live under `.git`).
    fn git_root(&self, name: &str) -> PathBuf {
        let root = library_in(&self.scratch, name);
        fs::create_dir_all(root.join(".git")).unwrap();
        root
    }

    /// A library that has a conflict session file on disk: a grading or card commit's sync
    /// conflicted, and nothing in the hub has seen it yet.
    fn conflicted_root(&self, name: &str) -> PathBuf {
        let root = self.git_root(name);
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor/sync-conflict.json"),
            "{\"files\":[\"B/course.md\"]}",
        )
        .unwrap();
        root
    }

    fn submit(&self, id: &str, root: &Path, course: &str, at: u128) -> Admit {
        self.hub
            .submit(ticket(id, root, course, at), update_spec(root, course))
    }

    fn events(&self) -> Vec<CoreEvent> {
        self.sink.events()
    }

    fn sync_states(&self) -> Vec<SyncStateRow> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::SyncState(row) => Some(row),
                _ => None,
            })
            .collect()
    }

    fn last_sync_state(&self) -> SyncStateRow {
        self.sync_states().pop().expect("a sync-state event")
    }

    fn queued_events(&self) -> Vec<CoreEvent> {
        self.events()
            .into_iter()
            .filter(|event| matches!(event, CoreEvent::JobQueued(_)))
            .collect()
    }

    fn finished_events(&self) -> Vec<CoreEvent> {
        self.events()
            .into_iter()
            .filter(|event| matches!(event, CoreEvent::JobFinished { .. }))
            .collect()
    }

    fn row(&self, root: &Path, id: &str) -> JobSummary {
        self.hub
            .rows()
            .list(root, 50)
            .unwrap()
            .into_iter()
            .find(|job| job.id == id)
            .unwrap()
    }

    /// A row for a job that starts now, and its submission.
    fn start_with_row(&self, root: &Path, course: &str, at: u128) -> (String, JobTicket) {
        let id = self
            .hub
            .rows()
            .create(root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
            .unwrap();
        assert_eq!(self.submit(id.as_str(), root, course, at), Admit::Started);
        let ticket = self
            .hub
            .read(|s| s.running_ticket(id.as_str()))
            .expect("it runs");
        (id.0, ticket)
    }
}

const PLAN: &str = r#"{"selections":[]}"#;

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
    }
}

fn marker(root: &Path) -> PathBuf {
    jobs_running_marker_path(root).unwrap()
}

fn ids(tickets: &[JobTicket]) -> Vec<&str> {
    tickets.iter().map(|t| t.id.as_str()).collect()
}

#[test]
fn hub_the_first_job_writes_the_jobs_running_marker_and_the_last_finish_removes_it() {
    let f = Fixture::new(3);
    let root = f.git_root("marker");
    assert!(!marker(&root).exists());

    assert_eq!(f.submit("a", &root, "A", 1), Admit::Started);
    assert_eq!(
        fs::read_to_string(marker(&root)).unwrap().trim(),
        std::process::id().to_string(),
        "the marker names this process"
    );
    assert_eq!(f.submit("b", &root, "B", 2), Admit::Started);

    f.hub.finish("a");
    assert!(marker(&root).exists(), "b still runs in the library");
    f.hub.finish("b");
    assert!(!marker(&root).exists());
}

#[test]
fn hub_a_reconcile_keeps_the_jobs_running_marker_while_a_job_runs() {
    let f = Fixture::new(3);
    let root = f.git_root("reconcile-running");
    f.submit("a", &root, "A", 1);

    f.hub.reconcile_library(&root).unwrap();
    f.hub.reconcile_library(&root).unwrap();

    assert!(
        marker(&root).exists(),
        "a Jobs refresh must not delete a running job's marker"
    );
}

#[test]
fn hub_the_first_reconcile_after_a_crash_removes_the_stale_marker_once() {
    let f = Fixture::new(3);
    let root = f.git_root("reconcile-crash");
    let path = marker(&root);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "4194300\n").unwrap();

    f.hub.reconcile_library(&root).unwrap();
    assert!(
        !path.exists(),
        "the crash left it; the first reconcile removes it"
    );

    // Cleanup is once per library per process: a later reconcile never touches the file.
    fs::write(&path, "4194300\n").unwrap();
    f.hub.reconcile_library(&root).unwrap();
    assert!(path.exists());
}

#[test]
fn hub_startup_removes_a_crash_marker_and_holds_a_library_with_a_conflict_session() {
    let f = Fixture::new(3);
    let root = f.git_root("startup");
    let path = marker(&root);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "4194300\n").unwrap();
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();

    f.hub.startup_library(&root_str(&root));

    assert!(!path.exists());
    assert!(f.hub.read(|s| s.is_conflicted(&root_str(&root))));
    assert_eq!(f.submit("a", &root, "A", 1), Admit::Queued { ahead: 0 });
    assert_eq!(f.last_sync_state().state, SyncState::Conflict);
}

#[test]
fn hub_startup_runs_the_commit_sync_a_quit_left_owed() {
    let f = Fixture::new(3);
    let root = f.git_root("startup-owed");
    let key = root_str(&root);
    let owed = sync_owed_marker_path(&root).unwrap();
    fs::create_dir_all(owed.parent().unwrap()).unwrap();
    // A UI commit deferred its sync during a job, then Arbor quit: both markers stay.
    fs::write(&owed, "1\n").unwrap();
    fs::write(marker(&root), "4194300\n").unwrap();

    let next = f.hub.startup_library(&key);

    assert_eq!(next.syncs, vec![(key.clone(), SyncKind::Commit)]);
    assert!(next.launch.is_empty());
    assert!(
        !marker(&root).exists(),
        "the dead job's marker goes before the sync starts"
    );
    assert_eq!(f.last_sync_state().state, SyncState::Syncing);
    // The library is held for that sync: a job waits until it ends.
    assert_eq!(f.submit("a", &root, "A", 1), Admit::Queued { ahead: 0 });
    let after = f.hub.sync_done(&key, SyncOutcome::Ok);
    assert_eq!(after.launch.len(), 1);
    assert_eq!(after.launch[0].id, "a");
}

#[test]
fn hub_startup_has_nothing_to_sync_without_the_marker_or_with_a_conflict_open() {
    let f = Fixture::new(3);
    let quiet = f.git_root("startup-quiet");
    let held = f.conflicted_root("startup-owed-conflict");
    let owed = sync_owed_marker_path(&held).unwrap();
    fs::create_dir_all(owed.parent().unwrap()).unwrap();
    fs::write(&owed, "1\n").unwrap();

    assert_eq!(f.hub.startup_library(&root_str(&quiet)), Next::default());
    // A conflict is open: Continue or Abort comes before any sync.
    assert_eq!(f.hub.startup_library(&root_str(&held)), Next::default());
    assert!(f.hub.read(|s| s.is_conflicted(&root_str(&held))));
}

#[test]
fn hub_refresh_conflict_hold_reads_the_session_file_but_not_during_a_running_sync() {
    let f = Fixture::new(3);
    let root = f.git_root("refresh");
    fs::create_dir_all(root.join(".arbor")).unwrap();
    let key = root_str(&root);

    f.hub.refresh_conflict_hold(&key);
    assert!(
        !f.hub.read(|s| s.is_conflicted(&key)),
        "no session file, no hold"
    );

    assert_eq!(f.hub.begin_manual_sync(&key), ManualSync::Begun);
    // The sync itself writes the session file when it conflicts.
    fs::write(root.join(".arbor/sync-conflict.json"), "{}").unwrap();
    f.hub.refresh_conflict_hold(&key);
    assert!(
        !f.hub.read(|s| s.is_conflicted(&key)),
        "the running sync reports its own outcome"
    );

    f.hub.sync_done(&key, SyncOutcome::Ok);
    f.hub.refresh_conflict_hold(&key);
    assert!(f.hub.read(|s| s.is_conflicted(&key)));
}

#[test]
fn hub_finish_reads_the_workers_sync_owed_marker_and_syncs_the_idle_library() {
    let f = Fixture::new(3);
    let root = f.git_root("owed-marker");
    let owed = sync_owed_marker_path(&root).unwrap();
    fs::create_dir_all(owed.parent().unwrap()).unwrap();
    f.submit("a", &root, "A", 1);
    // A UI commit during the job deferred its sync and left the marker.
    fs::write(&owed, "1\n").unwrap();

    let next = f.hub.finish("a");

    assert_eq!(next.syncs, vec![(root_str(&root), SyncKind::Commit)]);
    assert!(
        !marker(&root).exists(),
        "the jobs marker is gone before the sync starts"
    );
    assert_eq!(f.last_sync_state().state, SyncState::Syncing);
    let after = f.hub.sync_done(&root_str(&root), SyncOutcome::Ok);
    assert_eq!(after, Next::default());
    assert_eq!(f.last_sync_state().state, SyncState::Idle);
}

/// The last job's end removes `jobs-running` first and reads `sync-owed` after. A worker that
/// puts a sync off writes `sync-owed` and then looks at `jobs-running` again: if the marker is
/// still there, it leaves the sync to the app. The app's removal of the marker comes after that
/// look, so its read of `sync-owed` comes after the worker's write. Read in the other order, a
/// `sync-owed` written between the read and the removal would be seen by no one.
///
/// Seen here with a `sync-owed` that is a link to `jobs-running`: it reads as there while the
/// marker is, and only then. Read after the marker is gone, nothing is owed.
#[test]
fn a_finish_removes_the_jobs_running_marker_before_it_reads_sync_owed() {
    let f = Fixture::new(3);
    let root = f.git_root("marker-then-owed");
    f.submit("a", &root, "A", 1);
    let owed = sync_owed_marker_path(&root).unwrap();
    std::os::unix::fs::symlink(marker(&root), &owed).unwrap();
    assert!(
        owed.is_file(),
        "the link reads as owed while the marker is there"
    );

    let next = f.hub.finish("a");

    assert!(!marker(&root).exists());
    assert_eq!(
        next.syncs,
        Vec::new(),
        "sync-owed was read while the jobs-running marker was still there"
    );
}

#[test]
fn hub_a_library_that_stays_busy_does_not_sync_on_the_owed_marker() {
    let f = Fixture::new(3);
    let root = f.git_root("owed-busy");
    let owed = sync_owed_marker_path(&root).unwrap();
    fs::create_dir_all(owed.parent().unwrap()).unwrap();
    f.submit("a", &root, "A", 1);
    assert_eq!(f.submit("a2", &root, "A", 2), Admit::Queued { ahead: 0 });
    fs::write(&owed, "1\n").unwrap();

    let next = f.hub.finish("a");

    assert_eq!(ids(&next.launch), vec!["a2"]);
    assert!(
        next.syncs.is_empty(),
        "a2 runs in the library: the sync waits for it"
    );
    assert!(marker(&root).exists());
}

#[test]
fn hub_sync_now_defers_while_jobs_run_and_runs_when_the_last_one_finishes() {
    let f = Fixture::new(3);
    let root = f.git_root("sync-now-defer");
    let key = root_str(&root);
    f.submit("a", &root, "A", 1);
    f.submit("b", &root, "B", 2);

    assert_eq!(
        f.hub.begin_manual_sync(&key),
        ManualSync::Deferred { running: 2 }
    );
    let state = f.last_sync_state();
    assert_eq!(state.root, root, "sync-state names its library");
    assert_eq!(state.state, SyncState::Queued);
    assert_eq!(state.running, 2);

    assert!(f.hub.finish("a").syncs.is_empty());
    let last = f.hub.finish("b");
    assert_eq!(last.syncs, vec![(key.clone(), SyncKind::Manual)]);
    assert_eq!(f.last_sync_state().state, SyncState::Syncing);
}

#[test]
fn hub_a_manual_sync_conflict_on_an_idle_library_holds_it_and_allows_continue_and_abort() {
    let f = Fixture::new(3);
    let root = f.git_root("sync-now-conflict");
    let key = root_str(&root);

    assert!(
        f.hub.check_conflict_action(&key).is_err(),
        "nothing to resolve yet"
    );
    assert_eq!(f.hub.begin_manual_sync(&key), ManualSync::Begun);
    assert_eq!(f.last_sync_state().state, SyncState::Syncing);

    assert_eq!(
        f.hub.sync_done(&key, SyncOutcome::Conflict),
        Next::default()
    );
    assert_eq!(f.last_sync_state().state, SyncState::Conflict);
    assert_eq!(f.last_sync_state().root, root);
    assert!(
        f.hub.check_conflict_action(&key).is_ok(),
        "Continue and Abort may run"
    );

    // A job started now waits for the conflict.
    assert_eq!(f.submit("a", &root, "A", 1), Admit::Queued { ahead: 0 });
    assert_eq!(f.queued_events().len(), 1);

    let next = f.hub.conflict_resolved(&key);
    assert_eq!(ids(&next.launch), vec!["a"]);
    assert_eq!(f.last_sync_state().running, 1);
    assert!(
        f.hub.check_conflict_action(&key).is_err(),
        "resolved: nothing to resolve"
    );
}

#[test]
fn hub_continue_and_abort_are_refused_while_the_librarys_jobs_still_run() {
    let f = Fixture::new(3);
    let root = f.git_root("conflict-running");
    let key = root_str(&root);
    f.submit("a", &root, "A", 1);
    f.hub.hold_for_conflict(&key);

    let error = f.hub.check_conflict_action(&key).unwrap_err();
    assert!(error.message.contains("1 job"), "{error}");
    assert_eq!(error.kind, ErrorKind::Busy);

    f.hub.finish("a");
    assert!(f.hub.check_conflict_action(&key).is_ok());
}

#[test]
fn hub_submit_queued_announces_the_job_with_its_root_class_kind_and_trigger() {
    let f = Fixture::new(3);
    let root = f.git_root("queued-event");
    f.submit("a1", &root, "Bio", 1);
    assert!(f.queued_events().is_empty(), "a started job is not queued");

    assert_eq!(f.submit("a2", &root, "Bio", 2), Admit::Queued { ahead: 0 });

    let queued = f.queued_events();
    assert_eq!(
        queued,
        vec![CoreEvent::JobQueued(arbor_core::events::JobStart {
            job: JobId("a2".to_string()),
            root: root.clone(),
            course: Some("Bio".to_string()),
            kind: "update".to_string(),
            trigger: arbor_core::events::JobTrigger::Manual,
        })]
    );
}

#[test]
fn hub_cancel_queued_job_ends_the_row_cancelled_and_emits_job_finished() {
    let f = Fixture::new(1);
    let root = f.git_root("hub-cancel-queued");
    f.submit("running", &root, "A", 1);
    let queued_id = f
        .hub
        .rows()
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Queued)
        .unwrap();
    assert_eq!(
        f.submit(queued_id.as_str(), &root, "A", 2),
        Admit::Queued { ahead: 0 }
    );

    let next = f
        .hub
        .cancel_queued_job(queued_id.as_str())
        .expect("it was waiting");

    assert_eq!(next, Next::default());
    let row = f.row(&root, queued_id.as_str());
    assert_eq!(row.status, "cancelled");
    assert_eq!(
        row.error_summary, None,
        "a job that never ran has no error to show"
    );
    // The event's summary is text; a job with none sends the empty text, where v0.6.3 sent null.
    assert_eq!(
        f.finished_events(),
        vec![CoreEvent::JobFinished {
            job: queued_id.clone(),
            status: JobStatus::Cancelled,
            summary: String::new(),
            operation: "update".to_string(),
            root: root.clone(),
            course: Some("A".to_string()),
        }]
    );
    assert!(
        f.hub.take_spec(queued_id.as_str()).is_none(),
        "the launch payload is dropped"
    );
    assert!(f.hub.queued_tickets().is_empty());
    assert!(
        f.hub.cancel_queued_job("running").is_none(),
        "a running job is not cancelled here"
    );
}

#[test]
fn hub_complete_job_ends_the_row_frees_the_slot_and_emits_the_exit_line_before_job_finished() {
    let f = Fixture::new(1);
    let root = f.git_root("complete-job");
    let (running_id, ticket) = f.start_with_row(&root, "A", 1);
    assert_eq!(
        f.submit("waiting", &root, "B", 2),
        Admit::Queued { ahead: 0 }
    );

    let exit = WorkerEvent::WorkerExit {
        ts: None,
        code: Some(1),
        extra: Default::default(),
    };
    let next = f
        .hub
        .complete_job(
            &ticket,
            JobStatus::Failed,
            1,
            Some("worker failed"),
            Some(exit.clone()),
        )
        .expect("this call ended the job");

    assert_eq!(f.row(&root, &running_id).status, "failed");
    assert!(
        f.hub.read(|s| s.running_ticket(&running_id)).is_none(),
        "the slot is free"
    );
    assert_eq!(
        ids(&next.launch),
        vec!["waiting"],
        "the waiting job is handed back to launch"
    );
    let events = f.events();
    let progress_at = events
        .iter()
        .position(|e| matches!(e, CoreEvent::Progress { .. }))
        .expect("the exit line is sent");
    let finished_at = events
        .iter()
        .position(|e| matches!(e, CoreEvent::JobFinished { .. }))
        .expect("job-finished is sent");
    assert!(progress_at < finished_at, "{events:?}");
    assert_eq!(
        events[progress_at],
        CoreEvent::Progress {
            job: Some(JobId(running_id.clone())),
            root: root.clone(),
            line: exit,
        }
    );
    assert_eq!(
        f.finished_events(),
        vec![CoreEvent::JobFinished {
            job: JobId(running_id),
            status: JobStatus::Failed,
            summary: "worker failed".to_string(),
            operation: "update".to_string(),
            root,
            course: Some("A".to_string()),
        }]
    );
}

#[test]
fn hub_cancel_reports_whether_a_job_waited_ran_or_is_unknown() {
    let f = Fixture::new(1);
    let root = f.git_root("cancel-outcome");
    f.submit("a", &root, "A", 1);
    f.submit("b", &root, "B", 2);

    assert!(matches!(f.hub.cancel("a").0, CancelOutcome::Running(t) if t.id == "a"));
    assert!(matches!(f.hub.cancel("b").0, CancelOutcome::Dequeued(t) if t.id == "b"));
    assert_eq!(f.hub.cancel("nope").0, CancelOutcome::Unknown);
}

#[test]
fn hub_sync_done_runs_the_sync_marked_owed_while_the_first_one_ran() {
    let f = Fixture::new(3);
    let root = f.git_root("cancel-releases");
    // A sync runs; a job queues behind it; Sync now is pressed again and the job is cancelled.
    f.hub.begin_manual_sync(&root_str(&root));
    f.submit("a", &root, "A", 1);
    f.hub.begin_manual_sync(&root_str(&root)); // marks another sync owed on the held library
    let (outcome, _) = f.hub.cancel("a");
    assert!(matches!(outcome, CancelOutcome::Dequeued(_)));
    // The first sync is still running; nothing is released until its sync_done.
    let done = f.hub.sync_done(&root_str(&root), SyncOutcome::Ok);
    assert_eq!(
        done.syncs,
        vec![(root_str(&root), SyncKind::Manual)],
        "the owed sync begins"
    );
}

#[test]
fn hub_raising_the_cap_starts_waiting_jobs() {
    let f = Fixture::new(1);
    let root = f.git_root("cap");
    f.submit("a", &root, "A", 1);
    assert_eq!(f.submit("b", &root, "B", 2), Admit::Queued { ahead: 0 });

    let next = f.hub.set_cap(2);

    assert_eq!(ids(&next.launch), vec!["b"]);
    assert!(marker(&root).exists());
}

#[test]
fn hub_a_job_released_by_a_finish_stays_queued_when_its_library_has_an_open_conflict() {
    let f = Fixture::new(1);
    let x = f.git_root("conflict-cap-x");
    let l = f.git_root("conflict-cap-l");
    let key = root_str(&l);
    assert_eq!(f.submit("x1", &x, "A", 1), Admit::Started);
    // l1 waits only for the cap. Its library has no job running, so no jobs-running marker: a
    // grading commit there syncs at once, conflicts, and leaves the session file.
    assert_eq!(f.submit("l1", &l, "B", 2), Admit::Queued { ahead: 0 });
    fs::create_dir_all(l.join(".arbor")).unwrap();
    fs::write(
        l.join(".arbor/sync-conflict.json"),
        "{\"files\":[\"B/course.md\"]}",
    )
    .unwrap();

    let next = f.hub.finish("x1");

    assert!(
        next.launch.is_empty(),
        "l1 must not start in a conflicted library: {next:?}"
    );
    assert!(f.hub.read(|s| s.is_conflicted(&key)), "the library is held");
    assert_eq!(ids(&f.hub.queued_tickets()), vec!["l1"]);
    assert!(
        f.sync_states()
            .iter()
            .any(|row| row.root == l && row.state == SyncState::Conflict),
        "the UI hears about the hold"
    );

    // Continue or Abort ends the conflict: the session file goes and l1 starts.
    fs::remove_file(l.join(".arbor/sync-conflict.json")).unwrap();
    let resolved = f.hub.conflict_resolved(&key);
    assert_eq!(ids(&resolved.launch), vec!["l1"]);
}

#[test]
fn hub_a_raised_cap_starts_no_job_in_a_library_with_an_open_conflict() {
    let f = Fixture::new(1);
    let x = f.git_root("conflict-setcap-x");
    let l = f.conflicted_root("conflict-setcap-l");
    assert_eq!(f.submit("x1", &x, "A", 1), Admit::Started);
    // The hub has not looked at l's session file yet when l1 is submitted behind the cap.
    assert!(matches!(
        f.hub.submit(ticket("l1", &l, "B", 2), update_spec(&l, "B")),
        Admit::Queued { .. }
    ));

    let next = f.hub.set_cap(3);

    assert!(next.launch.is_empty(), "{next:?}");
    assert!(f.hub.read(|s| s.is_conflicted(&root_str(&l))));
}

#[test]
fn hub_a_worker_result_that_reports_a_sync_conflict_holds_the_library() {
    let f = Fixture::new(3);
    let root = f.git_root("worker-result");
    let key = root_str(&root);

    // A clean result and one that is not a sync report hold nothing.
    f.hub.note_worker_result(&key, false);
    assert!(!f.hub.read(|s| s.is_conflicted(&key)));

    // An append-card or grading commit whose sync conflicted: the caller read it in the result.
    f.hub.note_worker_result(&key, true);
    assert!(f.hub.read(|s| s.is_conflicted(&key)));
    assert_eq!(f.last_sync_state().state, SyncState::Conflict);
    assert_eq!(f.last_sync_state().root, root);
    assert_eq!(f.submit("a", &root, "A", 1), Admit::Queued { ahead: 0 });

    // Resolved: a report holds it again.
    f.hub.conflict_resolved(&key);
    assert!(!f.hub.read(|s| s.is_conflicted(&key)));
    f.hub.finish("a");
    f.hub.note_worker_result(&key, true);
    assert!(f.hub.read(|s| s.is_conflicted(&key)));
}

#[test]
fn hub_a_worker_result_notices_a_conflict_session_the_result_did_not_carry() {
    // The worker prints its sync_conflict event on stderr for a UI commit, so the result is the
    // card or the grade; the session file is what is left.
    let f = Fixture::new(3);
    let root = f.conflicted_root("worker-result-file");
    let key = root_str(&root);

    f.hub.note_worker_result(&key, false);

    assert!(f.hub.read(|s| s.is_conflicted(&key)));
}

#[test]
fn hub_sync_now_during_a_conflict_is_refused_naming_the_conflict_and_leaves_nothing_owed() {
    let f = Fixture::new(3);
    let root = f.git_root("sync-now-refused");
    let key = root_str(&root);
    assert_eq!(f.hub.begin_manual_sync(&key), ManualSync::Begun);
    f.hub.sync_done(&key, SyncOutcome::Conflict);

    let ManualSync::Refused(message) = f.hub.begin_manual_sync(&key) else {
        panic!("Sync now on a library held for a conflict must be refused");
    };
    assert!(message.contains("conflict"), "{message}");
    assert!(
        message.contains("Continue") && message.contains("Abort"),
        "{message}"
    );
    assert_eq!(
        f.last_sync_state().state,
        SyncState::Conflict,
        "still held, not 'queued'"
    );

    // Abort or Continue ends the conflict. The refused Sync now left nothing owed.
    let next = f.hub.conflict_resolved(&key);
    assert!(next.syncs.is_empty(), "{next:?}");
    assert_eq!(f.hub.begin_manual_sync(&key), ManualSync::Begun);
}

#[test]
fn hub_sync_now_is_refused_for_a_conflict_the_hub_has_not_seen_and_while_jobs_run() {
    let f = Fixture::new(3);
    let root = f.conflicted_root("sync-now-refused-file");
    let key = root_str(&root);
    assert!(matches!(
        f.hub.begin_manual_sync(&key),
        ManualSync::Refused(_)
    ));
    assert!(
        f.hub.read(|s| s.is_conflicted(&key)),
        "the session file held the library"
    );

    let busy = f.git_root("sync-now-refused-busy");
    let busy_key = root_str(&busy);
    f.submit("a", &busy, "A", 1);
    f.hub.hold_for_conflict(&busy_key);
    assert!(
        matches!(f.hub.begin_manual_sync(&busy_key), ManualSync::Refused(_)),
        "a conflict is not 'deferred until the jobs finish'"
    );
}

/// The folder watch's dedupe, as the hub offers it. v0.6.3's test of this ran with a remote
/// (SSH) library, which this app does not have; the local library keeps the same claims: a class
/// with no waiting watch job gets one of its own, and new files of a class join its waiting job.
#[test]
fn hub_a_watch_trigger_adds_every_new_file_of_a_class_to_the_waiting_job_of_that_class() {
    let f = Fixture::new(1);
    let root = f.git_root("watch-merge");
    let key = root_str(&root);
    let files = |paths: &[&str]| -> Vec<Selection> {
        paths
            .iter()
            .map(|path| Selection {
                path: (*path).to_string(),
                ranges: None,
            })
            .collect()
    };
    let watch = |id: &str, course: &str, at: u128, paths: &[&str]| {
        (
            JobTicket {
                id: id.to_string(),
                scope: JobScope::Class {
                    root: key.clone(),
                    course: course.to_string(),
                },
                selected_at: at,
                kind: JobKind::Update,
                trigger: JobTrigger::Watch,
            },
            LaunchSpec::Update {
                root: key.clone(),
                model: "m".to_string(),
                provider: "claude".to_string(),
                selections: files(paths),
                courses: vec![course.to_string()],
                trigger: JobTrigger::Watch,
            },
        )
    };
    assert_eq!(f.submit("m1", &root, "A", 1), Admit::Started);
    // The first watch trigger (class A) finds no waiting job and queues one behind the running job.
    assert!(!f
        .hub
        .merge_into_queued_watch_job(&key, "A", &files(&["A/old.pdf"])));
    let (ticket_a, spec_a) = watch("wa", "A", 2, &["A/old.pdf"]);
    assert!(matches!(
        f.hub.submit(ticket_a, spec_a),
        Admit::Queued { .. }
    ));

    // Class B's trigger is not skipped: no watch job waits for B.
    assert!(
        !f.hub
            .merge_into_queued_watch_job(&key, "B", &files(&["B/new.pdf"])),
        "class B's files must get a job of their own"
    );
    let (ticket_b, spec_b) = watch("wb", "B", 3, &["B/new.pdf"]);
    assert!(matches!(
        f.hub.submit(ticket_b, spec_b),
        Admit::Queued { .. }
    ));

    // Class A fires again with a new file: it joins A's waiting job.
    assert!(f
        .hub
        .merge_into_queued_watch_job(&key, "A", &files(&["A/new.pdf", "A/old.pdf"])));

    let selections = |id: &str| match f.hub.take_spec(id) {
        Some(LaunchSpec::Update { selections, .. }) => {
            selections.into_iter().map(|s| s.path).collect::<Vec<_>>()
        }
        _ => panic!("{id} has no update spec"),
    };
    assert_eq!(selections("wa"), ["A/old.pdf", "A/new.pdf"]);
    assert_eq!(selections("wb"), ["B/new.pdf"]);
}

#[test]
fn hub_sync_states_answers_what_a_late_subscriber_missed_at_startup() {
    // A library with an open conflict is held in app setup, before the UI listens: the one
    // sync-state event is lost, and a refresh never sends an unchanged state again. The UI asks.
    let f = Fixture::new(3);
    let held = f.conflicted_root("states-held");
    let idle = f.git_root("states-idle");
    let busy = f.git_root("states-busy");
    let (held_key, idle_key, busy_key) = (root_str(&held), root_str(&idle), root_str(&busy));
    f.hub.startup_library(&held_key);
    assert_eq!(f.sync_states().len(), 1, "announced once, during setup");
    f.submit("b1", &busy, "A", 1);
    assert_eq!(
        f.hub.begin_manual_sync(&busy_key),
        ManualSync::Deferred { running: 1 }
    );

    let rows = f
        .hub
        .sync_states(&[held_key.clone(), idle_key.clone(), busy_key.clone()]);

    assert_eq!(
        rows,
        vec![
            SyncStateRow {
                root: held,
                state: SyncState::Conflict,
                running: 0
            },
            SyncStateRow {
                root: idle,
                state: SyncState::Idle,
                running: 0
            },
            SyncStateRow {
                root: busy,
                state: SyncState::Queued,
                running: 1
            },
        ]
    );
}

#[test]
fn hub_sync_states_reads_a_conflict_session_the_hub_has_not_seen_and_lists_unlisted_busy_libraries()
{
    let f = Fixture::new(3);
    let unseen = f.conflicted_root("states-unseen");
    let stray = f.git_root("states-stray");
    // A library no longer configured that still has a job running is still reported.
    f.submit("s1", &stray, "A", 1);

    let rows = f.hub.sync_states(&[root_str(&unseen)]);

    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        (rows[0].root.clone(), rows[0].state),
        (unseen, SyncState::Conflict)
    );
    assert_eq!(
        (rows[1].root.clone(), rows[1].state, rows[1].running),
        (stray, SyncState::Idle, 1)
    );
}

#[test]
fn hub_events_and_payload_helpers_carry_job_id_and_root() {
    let f = Fixture::new(3);
    let root = f.git_root("helpers");
    let started = started_event(&ticket("j", &root, "Bio", 1), Some("Bio"));
    assert_eq!(
        started,
        CoreEvent::JobStarted(arbor_core::events::JobStart {
            job: JobId("j".to_string()),
            root: root.clone(),
            course: Some("Bio".to_string()),
            kind: "update".to_string(),
            trigger: arbor_core::events::JobTrigger::Manual,
        })
    );
    assert_eq!(operation_for(JobKind::Study), "generate");
    assert_eq!(operation_for(JobKind::Update), "update");
}

#[test]
fn a_launch_spec_names_its_class_for_events() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "spec-class");
    let update = update_spec(&root, "Bio");
    assert_eq!(update.course(), Some("Bio"));
    let study = LaunchSpec::Study {
        root: root_str(&root),
        course: "Bio".into(),
        skill: "quiz".into(),
        force: false,
        thorough: false,
        digests: vec![],
        model: "m".into(),
        provider: "claude".into(),
        from_text_file: Some(RemoveOnDrop(root.join("arbor-from-text"))),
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
    let scratch = Scratch::new();
    let root = library_in(&scratch, "queue-reason");
    let key = root_str(&root);
    let clock = SystemClock;
    let mut s = JobScheduler::new(1, &clock);
    s.submit(ticket("a", &root, "A", 1));
    s.submit(ticket("a2", &root, "A", 2));
    s.submit(ticket("b", &root, "B", 3));
    assert_eq!(
        queue_reason(&s, &ticket("a2", &root, "A", 2)),
        QueueReason::Scope
    );
    assert_eq!(
        queue_reason(&s, &ticket("b", &root, "B", 3)),
        QueueReason::Capacity
    );

    s.hold_for_conflict(&key);
    assert_eq!(
        queue_reason(&s, &ticket("b", &root, "B", 3)),
        QueueReason::Conflict
    );

    let mut syncing = JobScheduler::new(3, &clock);
    assert!(syncing.begin_sync(&key, SyncKind::Manual));
    syncing.submit(ticket("c", &root, "C", 1));
    assert_eq!(
        queue_reason(&syncing, &ticket("c", &root, "C", 1)),
        QueueReason::Syncing
    );
}

// --- what the port adds: one end per job ------------------------------------------------------

/// Every `complete_job` outcome that wrote something: how many `JobFinished`, how many rows are
/// not running any more.
fn ended_once(f: &Fixture, root: &Path, id: &str) {
    assert_eq!(f.finished_events().len(), 1, "{:?}", f.events());
    assert!(f.hub.read(|s| s.running_ticket(id)).is_none());
    assert_ne!(f.row(root, id).status, "running");
}

#[test]
fn a_cancel_after_the_job_ended_does_nothing() {
    let f = Fixture::new(1);
    let root = f.git_root("cancel-after-end");
    let (id, ticket) = f.start_with_row(&root, "A", 1);
    assert_eq!(f.submit("next", &root, "A", 2), Admit::Queued { ahead: 0 });
    f.hub
        .complete_job(&ticket, JobStatus::Succeeded, 0, None, None);
    let before = (f.events(), f.row(&root, &id));
    let rows_before = f.hub.rows().list(&root, 50).unwrap();

    let (outcome, next) = f.hub.cancel(&id);

    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(next, Next::default());
    assert!(f.hub.cancel_queued_job(&id).is_none());
    assert_eq!((f.events(), f.row(&root, &id)), before, "something changed");
    assert_eq!(f.hub.rows().list(&root, 50).unwrap(), rows_before);
    assert_eq!(f.row(&root, &id).status, "succeeded");
    ended_once(&f, &root, &id);
}

#[test]
fn a_second_finish_does_nothing_no_second_row_write_no_second_event_no_slot_freed_twice() {
    let f = Fixture::new(1);
    let root = f.git_root("second-finish");
    let (id, ticket) = f.start_with_row(&root, "A", 1);
    assert_eq!(f.submit("next", &root, "A", 2), Admit::Queued { ahead: 0 });

    let first = f
        .hub
        .complete_job(&ticket, JobStatus::Failed, 1, Some("boom"), None)
        .expect("this call ended the job");
    assert_eq!(
        ids(&first.launch),
        vec!["next"],
        "the slot went to the next job"
    );
    let row = f.row(&root, &id);
    let events = f.events();

    let second = f
        .hub
        .complete_job(&ticket, JobStatus::Succeeded, 0, None, None);

    assert_eq!(second, None, "the second end says it ended the job");
    assert_eq!(
        f.hub.read(|s| s.running_ids()),
        ["next"],
        "the second end freed a slot again"
    );
    assert_eq!(f.row(&root, &id), row, "the second end rewrote the row");
    assert_eq!(f.events(), events, "the second end sent something");
    assert_eq!(f.row(&root, &id).status, "failed");
    assert_eq!(f.row(&root, &id).error_summary.as_deref(), Some("boom"));
    ended_once(&f, &root, &id);
}

/// The end of a job is claimed before its row is written, and the row's write can wait for the
/// database. A cancel that comes in meanwhile finds a job that is ending, not one that runs: it
/// has nothing to signal, and it changes nothing.
#[test]
fn a_cancel_while_the_end_is_being_recorded_finds_the_job_ended() {
    let f = Fixture::new(1);
    let root = f.git_root("cancel-during-end");
    let (id, ticket) = f.start_with_row(&root, "A", 1);
    let (held_tx, held_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    // Another connection holds the database's write lock, as a reindex does, so the end's row
    // write waits.
    let locker = {
        let (root, log) = (root.clone(), capture_log().0);
        std::thread::spawn(move || {
            with_connection(&root, &log, |conn| {
                let io = |e: rusqlite::Error| ApiError::io(e.to_string());
                conn.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
                held_tx.send(()).unwrap();
                // Released by the test, or when the test fails and drops its end.
                let _ = go_rx.recv_timeout(Duration::from_secs(30));
                conn.execute_batch("COMMIT").map_err(io)
            })
        })
    };
    held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let ender = {
        let (hub, ticket) = (f.hub.clone(), ticket.clone());
        std::thread::spawn(move || hub.complete_job(&ticket, JobStatus::Cancelled, 0, None, None))
    };

    // The cancel answers `Running` until the ender has claimed the end.
    let start = Instant::now();
    let mut outcome = f.hub.cancel(&id).0;
    while matches!(outcome, CancelOutcome::Running(_)) && start.elapsed() < Duration::from_secs(4) {
        std::thread::yield_now();
        outcome = f.hub.cancel(&id).0;
    }

    assert_eq!(
        outcome,
        CancelOutcome::Unknown,
        "a cancel found a job whose end is being recorded"
    );
    // Nothing of the end has happened yet: the row waits for the database.
    assert!(f.hub.read(|s| s.running_ticket(&id)).is_some());
    assert_eq!(f.row(&root, &id).status, "running");
    assert!(f.finished_events().is_empty());
    go_tx.send(()).unwrap();
    locker.join().unwrap().unwrap();
    assert!(ender.join().unwrap().is_some(), "the end that was recorded");
    assert_eq!(f.row(&root, &id).status, "cancelled");
    ended_once(&f, &root, &id);
}

#[test]
fn a_cancel_before_the_finish_lets_the_finish_end_the_job_once() {
    let f = Fixture::new(1);
    let root = f.git_root("cancel-then-finish");
    let (id, ticket) = f.start_with_row(&root, "A", 1);

    // The cancel is only a signal for the worker: the row is untouched and the slot is kept.
    let (outcome, next) = f.hub.cancel(&id);
    assert!(matches!(outcome, CancelOutcome::Running(t) if t.id == id));
    assert_eq!(next, Next::default());
    assert_eq!(f.row(&root, &id).status, "running");
    assert!(f.finished_events().is_empty());

    f.hub
        .complete_job(&ticket, JobStatus::Cancelled, 0, None, None);

    assert_eq!(f.row(&root, &id).status, "cancelled");
    ended_once(&f, &root, &id);
    // A second cancel (the user pressed it twice) finds nothing.
    assert_eq!(f.hub.cancel(&id).0, CancelOutcome::Unknown);
    ended_once(&f, &root, &id);
}

#[test]
fn many_threads_cancelling_and_finishing_one_job_end_it_once() {
    for round in 0..20 {
        let f = Fixture::new(1);
        let root = f.git_root("storm");
        let (id, ticket) = f.start_with_row(&root, "A", 1);
        assert_eq!(f.submit("next", &root, "A", 2), Admit::Queued { ahead: 0 });
        let started = Arc::new(std::sync::Barrier::new(9));
        let launched: Arc<Mutex<Vec<String>>> = Arc::default();
        let ended = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for n in 0..8 {
            let (hub, ticket, id) = (f.hub.clone(), ticket.clone(), id.clone());
            let (started, launched) = (started.clone(), launched.clone());
            let ended = ended.clone();
            threads.push(std::thread::spawn(move || {
                started.wait();
                if n % 2 == 0 {
                    let status = if n % 4 == 0 {
                        JobStatus::Failed
                    } else {
                        JobStatus::Succeeded
                    };
                    if let Some(next) = hub.complete_job(&ticket, status, 0, Some("end"), None) {
                        ended.fetch_add(1, Ordering::SeqCst);
                        launched
                            .lock()
                            .unwrap()
                            .extend(next.launch.into_iter().map(|t| t.id));
                    }
                } else {
                    let _ = hub.cancel(&id);
                }
            }));
        }
        started.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            f.finished_events().len(),
            1,
            "round {round}: {:?}",
            f.events()
        );
        assert_eq!(
            ended.load(Ordering::SeqCst),
            1,
            "round {round}: exactly one caller is told that it ended the job"
        );
        assert_eq!(
            *launched.lock().unwrap(),
            ["next"],
            "round {round}: the slot was freed more than once or not at all"
        );
        assert_ne!(f.row(&root, &id).status, "running");
        assert_eq!(f.row(&root, &id).error_summary.as_deref(), Some("end"));
    }
}

/// A `finish` for a job that waits ends nothing: it still waits, and the event of its real end
/// names its class.
#[test]
fn a_finish_of_a_waiting_job_leaves_it_and_its_class_alone() {
    let f = Fixture::new(1);
    let root = f.git_root("finish-waiting");
    assert_eq!(f.submit("runs", &root, "A", 1), Admit::Started);
    assert_eq!(f.submit("waits", &root, "B", 2), Admit::Queued { ahead: 0 });

    assert_eq!(f.hub.finish("waits"), Next::default());

    assert_eq!(f.hub.read(|s| s.running_ids()), ["runs"]);
    assert!(f.hub.cancel_queued_job("waits").is_some());
    assert!(
        matches!(
            f.finished_events().as_slice(),
            [CoreEvent::JobFinished { course: Some(course), .. }] if course == "B"
        ),
        "{:?}",
        f.finished_events()
    );
}

/// A conflict that only its session file tells of holds a job submitted into that library, and
/// no other library's.
#[test]
fn a_job_submitted_into_a_library_with_an_unseen_conflict_waits() {
    let f = Fixture::new(3);
    let conflicted = f.conflicted_root("submit-conflict");
    let other = f.git_root("submit-no-conflict");

    assert_eq!(
        f.submit("held", &conflicted, "A", 1),
        Admit::Queued { ahead: 0 }
    );
    assert!(f.hub.read(|s| s.is_conflicted(&root_str(&conflicted))));
    assert_eq!(f.submit("free", &other, "A", 2), Admit::Started);
}

#[test]
fn a_job_that_is_not_running_cannot_be_ended_by_complete_job() {
    let f = Fixture::new(1);
    let root = f.git_root("not-running");
    f.submit("busy", &root, "A", 1);
    assert_eq!(f.submit("waits", &root, "A", 2), Admit::Queued { ahead: 0 });
    let waiting = f.hub.queued_tickets().remove(0);
    let events = f.events();

    let next = f
        .hub
        .complete_job(&waiting, JobStatus::Failed, 1, Some("x"), None);

    assert_eq!(next, None);
    assert_eq!(f.events(), events);
    assert_eq!(ids(&f.hub.queued_tickets()), vec!["waits"]);
}

/// Another Arbor on the same library ends every running row older than itself as "closed" when its
/// Jobs list refreshes, this process's job included. The job's real end, written after it, is the
/// one the row keeps, as in v0.6.3.
#[test]
fn a_job_the_other_app_ended_as_closed_takes_its_real_end() {
    let f = Fixture::new(1);
    let root = f.git_root("other-app-closed");
    let (id, ticket) = f.start_with_row(&root, "A", 1);
    let other_app = Spared {
        running: &[],
        queued: &[],
        app_started_at: i64::MAX,
    };
    assert_eq!(f.hub.rows().reconcile(&root, &other_app).unwrap(), 1);
    assert_eq!(f.row(&root, &id).status, "failed");
    assert_eq!(
        f.row(&root, &id).error_summary.as_deref(),
        Some(ARBOR_CLOSED_SUMMARY)
    );

    f.hub
        .complete_job(&ticket, JobStatus::Succeeded, 0, None, None);

    let row = f.row(&root, &id);
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.error_summary, None);
    assert_eq!(row.exit_code, Some(0));
    ended_once(&f, &root, &id);
}

/// The claim on a job's end is the only thing that keeps a second end out: the row takes any end
/// written to it. A second end that comes while the first waits for the database finds the job
/// ended.
#[test]
fn a_second_end_that_comes_while_the_first_is_being_recorded_does_nothing() {
    let f = Fixture::new(1);
    let root = f.git_root("second-end-during-end");
    let (id, ticket) = f.start_with_row(&root, "A", 1);
    assert_eq!(f.submit("next", &root, "A", 2), Admit::Queued { ahead: 0 });
    let lock = WriteLock::take(&f.scratch, &root);
    let first = {
        let (hub, ticket) = (f.hub.clone(), ticket.clone());
        std::thread::spawn(move || {
            hub.complete_job(&ticket, JobStatus::Failed, 1, Some("first"), None)
        })
    };
    // A cancel answers `Unknown` once the first end has claimed the job.
    let start = Instant::now();
    let mut outcome = f.hub.cancel(&id).0;
    while matches!(outcome, CancelOutcome::Running(_)) && start.elapsed() < Duration::from_secs(4) {
        std::thread::yield_now();
        outcome = f.hub.cancel(&id).0;
    }
    assert_eq!(outcome, CancelOutcome::Unknown, "the first end never began");

    let second = f
        .hub
        .complete_job(&ticket, JobStatus::Succeeded, 0, None, None);

    assert_eq!(second, None, "the second end says it ended the job");
    assert_eq!(
        ids(&f.hub.queued_tickets()),
        ["next"],
        "the second end freed the slot"
    );
    assert!(f.finished_events().is_empty(), "{:?}", f.events());
    lock.release();
    let first = first.join().unwrap().expect("this call ended the job");
    assert_eq!(ids(&first.launch), vec!["next"]);
    assert_eq!(f.row(&root, &id).status, "failed");
    assert_eq!(f.row(&root, &id).error_summary.as_deref(), Some("first"));
    ended_once(&f, &root, &id);
}

// --- the events and the lock ------------------------------------------------------------------

/// A sink that calls the hub from inside `send`.
struct CallsBack {
    /// The library the sink holds for a conflict, from inside `send`.
    held: String,
    hub: Mutex<Option<Arc<JobHub>>>,
    seen: Mutex<Vec<CoreEvent>>,
    answers: Mutex<Vec<usize>>,
}

impl EventSink for CallsBack {
    fn send(&self, event: CoreEvent) {
        self.seen.lock().unwrap().push(event.clone());
        let hub = self.hub.lock().unwrap().clone();
        if let (Some(hub), CoreEvent::SyncState(_)) = (hub, &event) {
            // A read, and a change that makes events of its own.
            let running = hub.read(|s| s.running_ids().len());
            self.answers.lock().unwrap().push(running);
            hub.hold_for_conflict(&self.held);
        }
    }
}

#[test]
fn a_sink_that_calls_the_hub_back_gets_its_answer_and_its_events_follow_in_order() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "calls-back");
    fs::create_dir_all(root.join(".git")).unwrap();
    let held = root.join("held");
    let sink = Arc::new(CallsBack {
        held: root_str(&held),
        hub: Mutex::new(None),
        seen: Mutex::default(),
        answers: Mutex::default(),
    });
    let (log, _lines) = capture_log();
    let hub = Arc::new(JobHub::new(3, sink.clone(), log, fixed_clock()));
    *sink.hub.lock().unwrap() = Some(hub.clone());
    let (done_tx, done_rx) = mpsc::channel();
    let worker = {
        let hub = hub.clone();
        let root = root.clone();
        std::thread::spawn(move || {
            hub.submit(ticket("a", &root, "A", 1), update_spec(&root, "A"));
            done_tx.send(()).unwrap();
        })
    };
    done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("a sink that calls the hub back must not hang it");
    worker.join().unwrap();

    let seen = sink.seen.lock().unwrap().clone();
    let states: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            CoreEvent::SyncState(row) => Some((row.root.clone(), row.state, row.running)),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![(root, SyncState::Idle, 1), (held, SyncState::Conflict, 0),],
        "the event the sink's own call made comes after the one it was handling"
    );
    assert_eq!(*sink.answers.lock().unwrap(), vec![1, 1]);
}

#[test]
fn events_from_many_threads_reach_the_sink_in_the_order_of_the_changes() {
    let f = Fixture::new(6);
    let roots: Vec<PathBuf> = (0..6).map(|n| f.git_root(&format!("order-{n}"))).collect();
    let mut threads = Vec::new();
    for (n, root) in roots.iter().enumerate() {
        let (hub, root) = (f.hub.clone(), root.clone());
        threads.push(std::thread::spawn(move || {
            let id = format!("job-{n}");
            hub.submit(ticket(&id, &root, "A", n as u128), update_spec(&root, "A"));
            hub.finish(&id);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    // Per library the states go busy, then idle: never idle before busy.
    for root in &roots {
        let mine: Vec<(SyncState, usize)> = f
            .sync_states()
            .into_iter()
            .filter(|row| &row.root == root)
            .map(|row| (row.state, row.running))
            .collect();
        assert_eq!(
            mine,
            vec![(SyncState::Idle, 1), (SyncState::Idle, 0)],
            "{root:?}"
        );
    }
}

#[test]
fn a_sink_that_panics_does_not_stop_later_events_from_being_sent() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "panics");
    fs::create_dir_all(root.join(".git")).unwrap();
    // The first event, the sync state of the new job's library, is refused.
    let sink = Arc::new(Panics::new(|_| true, 1));
    let (log, _lines) = capture_log();
    let hub = Arc::new(JobHub::new(3, sink.clone(), log, fixed_clock()));
    assert_eq!(
        hub.submit(ticket("a", &root, "A", 1), update_spec(&root, "A")),
        Admit::Started
    );

    hub.finish("a");

    assert_eq!(
        sink.seen().len(),
        1,
        "an event sent after the panic was lost: {:?}",
        sink.seen()
    );
}

/// A sink that panics on the events `panics_on` picks, the first `times` times it is asked, and
/// keeps every other event it is sent.
struct Panics {
    panics_on: fn(&CoreEvent) -> bool,
    times: Mutex<usize>,
    attempts: AtomicUsize,
    seen: Mutex<Vec<CoreEvent>>,
}

impl Panics {
    fn new(panics_on: fn(&CoreEvent) -> bool, times: usize) -> Panics {
        Panics {
            panics_on,
            times: Mutex::new(times),
            attempts: AtomicUsize::new(0),
            seen: Mutex::default(),
        }
    }

    fn seen(&self) -> Vec<CoreEvent> {
        self.seen.lock().unwrap().clone()
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
}

impl EventSink for Panics {
    fn send(&self, event: CoreEvent) {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let refused = (self.panics_on)(&event) && {
            let mut left = self.times.lock().unwrap();
            let refuse = *left > 0;
            *left = left.saturating_sub(1);
            refuse
        };
        if refused {
            panic!("the sink refuses {event:?}");
        }
        self.seen.lock().unwrap().push(event);
    }
}

fn panic_lines(lines: &LogLines) -> Vec<String> {
    lines
        .lines()
        .into_iter()
        .filter(|line| line.contains("event sink panicked"))
        .collect()
}

/// A sink that panics while a job's end is sent takes nothing from the call: the job it released
/// is handed back to launch, and what comes later still reaches the sink.
#[test]
fn a_sink_that_panics_on_a_job_finished_still_hands_the_released_job_to_its_caller() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "panic-on-finished");
    fs::create_dir_all(root.join(".git")).unwrap();
    let sink = Arc::new(Panics::new(
        |event| matches!(event, CoreEvent::JobFinished { .. }),
        1,
    ));
    let (log, lines) = capture_log();
    let hub = Arc::new(JobHub::new(1, sink.clone(), log, fixed_clock()));
    hub.submit(ticket("r", &root, "A", 1), update_spec(&root, "A"));
    hub.submit(ticket("q", &root, "A", 2), update_spec(&root, "A"));
    let r = hub.read(|s| s.running_ticket("r")).expect("r runs");

    let next = hub
        .complete_job(&r, JobStatus::Succeeded, 0, None, None)
        .expect("this call ended the job");

    assert_eq!(ids(&next.launch), vec!["q"], "the released job is lost");
    assert!(hub.read(|s| s.running_ticket("r")).is_none());
    // The launcher starts q and q ends: both events are sent, though the sink refused r's.
    hub.emit(started_event(&next.launch[0], Some("A")));
    let q = hub.read(|s| s.running_ticket("q")).expect("q runs");
    hub.complete_job(&q, JobStatus::Succeeded, 0, None, None);
    let finished: Vec<JobId> = sink
        .seen()
        .into_iter()
        .filter_map(|event| match event {
            CoreEvent::JobFinished { job, .. } => Some(job),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![JobId("q".to_string())]);
    assert!(sink
        .seen()
        .iter()
        .any(|event| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == "q")));
    // The log says it once, without what the sink said or what the event carried.
    let logged = panic_lines(&lines);
    assert_eq!(logged.len(), 1, "{logged:?}");
    for text in ["refuses", "JobFinished", "panic-on-finished", "\"r\""] {
        assert!(!logged[0].contains(text), "{text} in {:?}", logged[0]);
    }
}

#[test]
fn a_sink_that_panics_on_every_event_costs_no_call_its_answer() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "panic-always");
    fs::create_dir_all(root.join(".git")).unwrap();
    let sink = Arc::new(Panics::new(|_| true, usize::MAX));
    let (log, lines) = capture_log();
    let hub = Arc::new(JobHub::new(1, sink.clone(), log, fixed_clock()));

    assert_eq!(
        hub.submit(ticket("r", &root, "A", 1), update_spec(&root, "A")),
        Admit::Started
    );
    assert_eq!(
        hub.submit(ticket("q", &root, "A", 2), update_spec(&root, "A")),
        Admit::Queued { ahead: 0 }
    );
    let r = hub.read(|s| s.running_ticket("r")).expect("r runs");
    let next = hub
        .complete_job(&r, JobStatus::Failed, 1, Some("x"), None)
        .expect("this call ended the job");
    assert_eq!(ids(&next.launch), vec!["q"]);
    let after_r = sink.attempts();
    let q = hub.read(|s| s.running_ticket("q")).expect("q runs");
    let next = hub.complete_job(&q, JobStatus::Succeeded, 0, None, None);

    assert_eq!(next, Some(Next::default()));
    assert!(hub.read(|s| s.running_ids().is_empty()));
    assert!(sink.seen().is_empty());
    assert!(
        sink.attempts() > after_r,
        "a later call sent nothing: the hub thinks a thread is still sending"
    );
    let logged = panic_lines(&lines);
    assert_eq!(
        logged.len(),
        sink.attempts(),
        "one line for each event lost"
    );
    assert!(logged.iter().all(|line| !line.contains("refuses")));
}

/// The launcher's own events go through the hub's outbox as the hub's do. While another thread is
/// inside a slow sink, a job is queued, the job before it ends and the launcher starts it: the
/// sink hears of the queue first, then the end, then the start.
#[test]
fn the_launchers_started_event_comes_after_the_queued_event_it_follows() {
    struct Gate {
        seen: Mutex<Vec<CoreEvent>>,
        held: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl EventSink for Gate {
        fn send(&self, event: CoreEvent) {
            self.seen.lock().unwrap().push(event);
            // The first event holds the thread that sends it until the test lets it go.
            if let Some(held) = self.held.lock().unwrap().take() {
                held.send(()).unwrap();
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30));
            }
        }
    }
    fn label(event: &CoreEvent) -> String {
        match event {
            CoreEvent::SyncState(_) => "sync state".to_string(),
            CoreEvent::JobQueued(start) => format!("queued {}", start.job.as_str()),
            CoreEvent::JobStarted(start) => format!("started {}", start.job.as_str()),
            CoreEvent::JobFinished { job, .. } => format!("finished {}", job.as_str()),
            other => format!("{other:?}"),
        }
    }
    let scratch = Scratch::new();
    let root = library_in(&scratch, "started-order");
    fs::create_dir_all(root.join(".git")).unwrap();
    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let sink = Arc::new(Gate {
        seen: Mutex::default(),
        held: Mutex::new(Some(held_tx)),
        release: Mutex::new(release_rx),
    });
    let (log, _lines) = capture_log();
    let hub = Arc::new(JobHub::new(1, sink.clone(), log, fixed_clock()));
    let r_id = hub
        .rows()
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    let sender = {
        let (hub, root, r_id) = (hub.clone(), root.clone(), r_id.0.clone());
        std::thread::spawn(move || {
            hub.submit(ticket(&r_id, &root, "A", 1), update_spec(&root, "A"));
        })
    };
    held_rx.recv_timeout(Duration::from_secs(30)).unwrap();

    assert_eq!(
        hub.submit(ticket("q", &root, "A", 2), update_spec(&root, "A")),
        Admit::Queued { ahead: 0 }
    );
    let r = hub
        .read(|s| s.running_ticket(r_id.as_str()))
        .expect("r runs");
    let next = hub
        .complete_job(&r, JobStatus::Succeeded, 0, None, None)
        .expect("this call ended the job");
    assert_eq!(ids(&next.launch), vec!["q"]);
    hub.emit(started_event(&next.launch[0], Some("A")));

    assert_eq!(
        sink.seen.lock().unwrap().len(),
        1,
        "an event got past the one the sink holds"
    );
    release_tx.send(()).unwrap();
    sender.join().unwrap();
    let order: Vec<String> = sink.seen.lock().unwrap().iter().map(label).collect();
    assert_eq!(
        order,
        [
            "sync state".to_string(),
            "queued q".to_string(),
            format!("finished {}", r_id.as_str()),
            "started q".to_string(),
        ]
    );
}

/// A sink that hands every event to a channel.
struct ToChannel(Mutex<mpsc::Sender<CoreEvent>>);

impl EventSink for ToChannel {
    fn send(&self, event: CoreEvent) {
        let _ = self.0.lock().unwrap().send(event);
    }
}

/// A line of `job`'s worker, which carries `code` so that a test can tell the lines apart.
fn worker_line(job: &str, root: &Path, code: i64) -> CoreEvent {
    CoreEvent::Progress {
        job: Some(JobId(job.to_string())),
        root: root.to_path_buf(),
        line: WorkerEvent::WorkerExit {
            ts: None,
            code: Some(code),
            extra: Default::default(),
        },
    }
}

#[test]
fn a_worker_line_reaches_the_sink_while_a_reconcile_holds_the_hub() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "line-during-reconcile");
    fs::create_dir_all(root.join(".git")).unwrap();
    let (line_tx, line_rx) = mpsc::channel();
    let (log, _lines) = capture_log();
    let hub = Arc::new(JobHub::new(
        3,
        Arc::new(ToChannel(Mutex::new(line_tx))),
        log,
        fixed_clock(),
    ));
    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    let (let_go_tx, let_go_rx) = mpsc::channel::<()>();
    let reconciler = {
        let (hub, root) = (hub.clone(), root.clone());
        std::thread::spawn(move || {
            hub.reconcile_library_with(&root, |_spared| {
                inside_tx.send(()).unwrap();
                // The hub is this thread's until the test lets it go.
                let _ = let_go_rx.recv_timeout(Duration::from_secs(30));
                Ok(0)
            })
        })
    };
    inside_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let emitter = {
        let (hub, root) = (hub.clone(), root.clone());
        std::thread::spawn(move || hub.emit(worker_line("w", &root, 7)))
    };

    let arrived = line_rx.recv_timeout(Duration::from_secs(5));
    let_go_tx.send(()).unwrap();
    reconciler.join().unwrap().unwrap();
    emitter.join().unwrap();

    assert_eq!(
        arrived,
        Ok(worker_line("w", &root, 7)),
        "the worker's line waited for a reconcile that held the hub"
    );
}

/// A sink that keeps every event, and counts the ones that are not sync states.
#[derive(Default)]
struct Tally {
    seen: Mutex<Vec<CoreEvent>>,
    counted: AtomicUsize,
}

impl EventSink for Tally {
    fn send(&self, event: CoreEvent) {
        // Gives another thread the processor now and then, so that the threads' calls overlap.
        std::thread::yield_now();
        let counts = !matches!(event, CoreEvent::SyncState(_));
        self.seen.lock().unwrap().push(event);
        if counts {
            self.counted.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Threads that emit worker lines and change the hub at the same moment, wave after wave, as
/// the readers of several workers do: each thread emits a line of its own, submits a job, and
/// starts and ends what it is handed (a job it queued is started by whoever ends the job in front
/// of it). When every call of a wave has returned, every event of the wave has arrived. In the
/// end each job's events came once and in the order queued, started, line, finished, and each
/// thread's own lines came in the order it emitted them.
#[test]
fn events_of_threads_that_emit_and_change_the_hub_at_once_arrive_once_each_in_its_threads_order() {
    const THREADS: usize = 6;
    const WAVES: usize = 1500;
    // A job ends through `complete_job` in every this many waves: it writes the job's row and
    // sends `JobFinished`. The other waves end jobs through `finish`, which is quick, so that
    // there are many waves.
    const ROW_EVERY: usize = 50;
    let scratch = Scratch::new();
    let root = library_in(&scratch, "burst");
    fs::create_dir_all(root.join(".git")).unwrap();
    let sink = Arc::new(Tally::default());
    let (log, _lines) = capture_log();
    let hub = Arc::new(JobHub::new(2, sink.clone(), log, fixed_clock()));
    let barrier = Arc::new(Barrier::new(THREADS));
    // The events the threads have made so far, which the sink has all of once a wave is over.
    let made = Arc::new(AtomicUsize::new(0));
    let wrong = Arc::new(Mutex::new(Vec::<String>::new()));
    let threads: Vec<_> = (0..THREADS)
        .map(|n| {
            let (hub, sink, root) = (hub.clone(), sink.clone(), root.clone());
            let (barrier, made, wrong) = (barrier.clone(), made.clone(), wrong.clone());
            std::thread::spawn(move || {
                let course = format!("c{n}");
                for wave in 0..WAVES {
                    barrier.wait();
                    hub.emit(worker_line(&format!("own-{n}"), &root, wave as i64));
                    made.fetch_add(1, Ordering::SeqCst);
                    let id = format!("job-{wave:04}-{n}");
                    let job = ticket(&id, &root, &course, (wave * THREADS + n) as u128);
                    let mut to_start = Vec::new();
                    match hub.submit(job.clone(), update_spec(&root, &course)) {
                        Admit::Started => to_start.push(job),
                        Admit::Queued { .. } => {
                            made.fetch_add(1, Ordering::SeqCst);
                        }
                        refused => wrong.lock().unwrap().push(format!("{id}: {refused:?}")),
                    }
                    while let Some(job) = to_start.pop() {
                        hub.emit(started_event(&job, None));
                        hub.emit(worker_line(&job.id, &root, 0));
                        made.fetch_add(2, Ordering::SeqCst);
                        let next = if wave.is_multiple_of(ROW_EVERY) {
                            made.fetch_add(1, Ordering::SeqCst);
                            hub.complete_job(&job, JobStatus::Succeeded, 0, None, None)
                                .expect("this call ended the job")
                        } else {
                            hub.finish(&job.id)
                        };
                        to_start.extend(next.launch);
                    }
                    barrier.wait();
                    if n == 0 {
                        let (made, arrived) = (
                            made.load(Ordering::SeqCst),
                            sink.counted.load(Ordering::SeqCst),
                        );
                        if arrived != made {
                            wrong.lock().unwrap().push(format!(
                                "wave {wave}: {made} events made, {arrived} arrived"
                            ));
                        }
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let wrong = wrong.lock().unwrap();
    assert_eq!(wrong.len(), 0, "{:?}", &wrong[..wrong.len().min(5)]);

    // What each job's events were, in the order they arrived.
    let mut by_job: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for event in sink.seen.lock().unwrap().iter() {
        let (job, what) = match event {
            CoreEvent::JobQueued(start) => (&start.job, "queued".to_string()),
            CoreEvent::JobStarted(start) => (&start.job, "started".to_string()),
            CoreEvent::JobFinished { job, .. } => (job, "finished".to_string()),
            CoreEvent::Progress {
                job: Some(job),
                line: WorkerEvent::WorkerExit { code, .. },
                ..
            } => (job, format!("line {}", code.unwrap())),
            _ => continue,
        };
        by_job.entry(job.0.clone()).or_default().push(what);
    }
    assert_eq!(by_job.len(), THREADS * (WAVES + 1));
    for (job, seen) in by_job {
        if let Some(n) = job.strip_prefix("own-") {
            let sent: Vec<String> = (0..WAVES).map(|wave| format!("line {wave}")).collect();
            assert_eq!(seen, sent, "the lines of thread {n} came out of order");
        } else {
            let wave: usize = job[4..8].parse().unwrap();
            let mut ordered = vec!["started", "line 0"];
            if wave.is_multiple_of(ROW_EVERY) {
                ordered.push("finished");
            }
            if seen.first().is_some_and(|first| first == "queued") {
                ordered.insert(0, "queued");
            }
            assert_eq!(seen, ordered, "{job}");
        }
    }
}

#[test]
fn reconcile_holds_the_hub_while_it_decides_which_rows_are_stale() {
    let f = Fixture::new(3);
    let root = f.git_root("reconcile-lock");
    let other = f.git_root("reconcile-lock-other");
    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    let (b_tx, b_rx) = mpsc::channel::<()>();
    let b_rx = Arc::new(Mutex::new(b_rx));
    let reconciler = {
        let (hub, root, b_rx) = (f.hub.clone(), root.clone(), b_rx.clone());
        std::thread::spawn(move || {
            hub.reconcile_library_with(&root, |_spared| {
                inside_tx.send(()).unwrap();
                // Another thread tries to admit a job now. The hub is ours until this returns, so
                // it must not get as far as finishing: if it does, it tells us.
                let finished_inside = b_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_millis(300))
                    .is_ok();
                Ok(usize::from(finished_inside))
            })
        })
    };
    inside_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let admitter = {
        let (hub, other) = (f.hub.clone(), other.clone());
        std::thread::spawn(move || {
            let admit = hub.submit(ticket("b", &other, "A", 1), update_spec(&other, "A"));
            let _ = b_tx.send(());
            admit
        })
    };
    let ended_inside = reconciler.join().unwrap().unwrap();
    assert_eq!(
        admit_after(admitter),
        Admit::Started,
        "the job is admitted once the reconcile is done"
    );
    assert_eq!(
        ended_inside, 0,
        "a job was admitted while a reconcile held the hub"
    );
}

fn admit_after(thread: std::thread::JoinHandle<Admit>) -> Admit {
    thread.join().unwrap()
}

/// Another connection holds the database's write lock, as the Python worker's reindex does, and
/// the library has stale rows to end. The reconcile asks for the lock once, not once for each row:
/// it fails as `Io` after one busy timeout, nothing is ended, and the hub is free again then.
///
/// The bound is two busy timeouts. A reconcile that waits for each of the 3 rows takes 3 and one
/// that waits twice takes at least 2, so neither can pass; one wait leaves a whole busy timeout
/// for a loaded machine to be slow in.
#[test]
fn a_reconcile_that_finds_the_database_locked_waits_once_and_fails_as_io() {
    let f = Fixture::new(3);
    let root = f.git_root("reconcile-locked");
    let other = f.git_root("reconcile-locked-other");
    let stale: Vec<JobId> = (0..3)
        .map(|_| {
            f.hub
                .rows()
                .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
                .unwrap()
        })
        .collect();
    let lock = WriteLock::take(&f.scratch, &root);
    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    let reconciler = {
        let (hub, root) = (f.hub.clone(), root.clone());
        std::thread::spawn(move || {
            let started = Instant::now();
            // What `reconcile_library` does for the rows, with a signal that the hub is held.
            let answer = hub.reconcile_library_with(&root, |spared| {
                inside_tx.send(()).unwrap();
                hub.rows().reconcile(
                    &root,
                    &Spared {
                        app_started_at: i64::MAX,
                        ..*spared
                    },
                )
            });
            (answer, started.elapsed())
        })
    };
    inside_rx.recv_timeout(Duration::from_secs(30)).unwrap();

    // The hub is the reconcile's until it fails; then a job in another library is admitted.
    let admit = f.submit("b", &other, "A", 1);

    let (answer, took) = reconciler.join().unwrap();
    let error = answer.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("database is locked"), "{error}");
    assert!(
        took < 2 * arbor_core::db::BUSY_TIMEOUT,
        "the reconcile waited {took:?}"
    );
    assert_eq!(admit, Admit::Started);
    lock.release();
    for id in stale {
        assert_eq!(f.row(&root, id.as_str()).status, "running");
    }
}

#[test]
fn reconcile_spares_a_job_that_began_before_this_process_and_ends_the_stale_rows_around_it() {
    // Rows from an earlier process look the same as a live job's row when the clock moved back:
    // what tells them apart is the hub's own list of jobs.
    let f = Fixture::new(3);
    let root = f.git_root("reconcile-spare");
    let live = f
        .hub
        .rows()
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    let stale = f
        .hub
        .rows()
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    assert_eq!(f.submit(live.as_str(), &root, "A", 1), Admit::Started);
    // The scheduler's start time is the clock's: both rows began at that same second, so none is
    // older. A reconcile at a later time, as a restart would make, finds both older.
    let later = f
        .hub
        .reconcile_library_with(&root, |spared| {
            assert_eq!(spared.running, std::slice::from_ref(&live.0));
            assert!(spared.queued.is_empty());
            f.hub.rows().reconcile(
                &root,
                &arbor_core::job_rows::Spared {
                    running: spared.running,
                    queued: spared.queued,
                    app_started_at: spared.app_started_at + 1000,
                },
            )
        })
        .unwrap();
    assert_eq!(later, 1);
    assert_eq!(f.row(&root, live.as_str()).status, "running");
    assert_eq!(f.row(&root, stale.as_str()).status, "failed");
}

// --- a job ended with git's error -------------------------------------------------------------

#[test]
fn a_job_ended_with_gits_error_keeps_that_text_in_its_row_and_its_event() {
    use arbor_core::Git;
    let f = Fixture::new(1);
    let root = f.git_root("git-error");
    // A real git, in the scratch library, with a scratch identity and no global configuration.
    let git = Git::for_test(f.scratch.dir.path(), Duration::from_secs(60));
    let run = |args: &[&str]| git.run(Some(&root), args, &[]).unwrap();
    // `.git` here is a bare folder: make it a repository, then commit with nothing staged.
    assert!(run(&["init", "-q"]).success());
    let failed = run(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-q",
        "-m",
        "nothing to commit",
    ]);
    assert!(!failed.success(), "the commit has to fail for this test");
    let text = format!("git commit failed: {}", failed.stdout_lossy().trim());
    assert!(text.contains("nothing"), "git's own words: {text}");

    let (id, ticket) = f.start_with_row(&root, "A", 1);
    f.hub
        .complete_job(&ticket, JobStatus::Failed, 1, Some(&text), None);

    assert_eq!(f.row(&root, &id).status, "failed");
    assert_eq!(
        f.row(&root, &id).error_summary.as_deref(),
        Some(text.as_str())
    );
    assert_eq!(f.row(&root, &id).exit_code, Some(1));
    assert_eq!(
        f.finished_events(),
        vec![CoreEvent::JobFinished {
            job: JobId(id),
            status: JobStatus::Failed,
            summary: text,
            operation: "update".to_string(),
            root,
            course: Some("A".to_string()),
        }]
    );
}

#[test]
fn a_job_whose_row_cannot_be_written_still_frees_its_slot_and_says_why_in_the_log() {
    let f = Fixture::new(1);
    let root = f.git_root("row-fails");
    let (_id, ticket) = f.start_with_row(&root, "A", 1);
    assert_eq!(f.submit("next", &root, "A", 2), Admit::Queued { ahead: 0 });
    // The library folder goes away while the job runs.
    fs::remove_dir_all(&root).unwrap();

    let next = f
        .hub
        .complete_job(&ticket, JobStatus::Succeeded, 0, None, None)
        .expect("this call ended the job");

    assert_eq!(
        ids(&next.launch),
        vec!["next"],
        "the slot is freed all the same"
    );
    assert_eq!(f.finished_events().len(), 1);
    assert!(
        f.log
            .lines()
            .iter()
            .any(|line| line.contains("could not record the end of job")),
        "{:?}",
        f.log.lines()
    );
}
