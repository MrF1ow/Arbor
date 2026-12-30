//! The quit: new work refused, jobs cancelled, children ended except a commit or sync under way,
//! and `quit_now` back within two seconds whatever Core is stuck on.
//!
//! Core runs with `Timings::fast()` and a grace of 150 ms. The workers are stand-in scripts that
//! write their ids and markers into the scratch folder; a test waits for a marker, never for a
//! time, and a process id read from a file is checked to be the test's own child (or in that
//! child's group) before the test takes it for one. The only signals are the fleet's own.

mod common;
mod core_support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::backend::{JOB_END_WAIT, THREAD_WAIT};
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::job_args::cancel_file_path;
use arbor_core::process::{Fleet, StartStage};
use arbor_core::{ApiError, ErrorKind, How, MainThread, Timings};
use common::dictation::{parts, FakeMain, ManualTimers, Standin};
use common::log_pipe::{make_pipe, LogPipe};
use common::standin::{is_in_group, is_own_child, pid_in, wait_until_dead, Fifo};
use common::write_lock::WriteLock;
use common::{RecordingNotifier, Scratch};
use core_support::{
    hold_the_watch_thread_of, job_ended, make_repository, submit_update, until, FakeWatch, Running,
    Setup, WAIT,
};

const GRACE: Duration = Duration::from_millis(150);
const BUSY: &str = "Arbor is quitting.";
/// A ceiling no test waits for: a quit that returns has not used it.
const AN_HOUR: Duration = Duration::from_secs(3600);

// --- the stand-in worker -------------------------------------------------------------------------

/// A job that ignores everything but a kill: it makes a child of its own that ignores SIGTERM
/// too, and writes both ids.
const HANGS: &str = r#"    echo $$ > "$here/hang-pid"
    ( trap '' TERM; sleep 300 ) &
    echo $! > "$here/hang-child"
    trap '' TERM
    while true; do sleep 0.05; done"#;

/// A job that writes 10,000 progress lines and then hangs.
const FLOODS: &str = r#"    echo $$ > "$here/hang-pid"
    ( trap '' TERM; sleep 300 ) &
    echo $! > "$here/hang-child"
    trap '' TERM
    n=0
    while [ $n -lt 10000 ]; do echo '{"type":"progress","message":"line"}'; n=$((n+1)); done
    echo x > "$here/lines-written"
    while true; do sleep 0.05; done"#;

/// A job that writes one file and ends well, so the runner goes on to `commit-written`.
const WRITES_ONE_FILE: &str = r#"    echo '{"type":"run_started"}'
    echo '{"type":"commit_paths","paths":["Bio/digests/a.md"]}'
    echo '{"type":"run_done"}'"#;

/// A worker for jobs and commits. The job whose library is named `hangme-lib` runs `hangs`, any
/// other `WRITES_ONE_FILE`; `commit-written` writes its id and the file `commit-began`, waits for
/// a byte on `go` (or for ever when `go` is `None`), writes `commit-done` and ends.
fn worker(hangs: &str, commit: &str) -> String {
    format!(
        r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{{"authenticated":true}}' ;;
  update|generate)
    case "$*" in
      *hangme-lib*)
{hangs}
        ;;
      *)
{WRITES_ONE_FILE}
        ;;
    esac
    ;;
  commit-written)
{commit}
    ;;
  sync) echo '{{"ok":true,"action":"pushed"}}' ;;
esac
"#
    )
}

/// A commit that finishes when it is let go: writes its id, says it began, waits for `go`.
fn commit_waiting_for(began: &Fifo, go: &Fifo) -> String {
    format!(
        r#"    echo $$ > "$here/commit-pid"
    printf x > '{}'
    read go < '{}' || true
    echo done > "$here/commit-done"
    exit 0"#,
        began.path().display(),
        go.path().display()
    )
}

/// A commit that never ends and ignores SIGTERM.
const COMMIT_FOR_EVER: &str = r#"    echo $$ > "$here/commit-pid"
    trap '' TERM
    echo x > "$here/commit-began"
    while true; do sleep 0.05; done"#;

// --- a Core with jobs ----------------------------------------------------------------------------

struct Jobs {
    run: Running,
    /// The library whose job writes a file and commits it.
    alpha: PathBuf,
    /// The library whose job hangs.
    hangme: PathBuf,
}

impl Jobs {
    fn start(worker: &str) -> Jobs {
        Jobs::start_with(Setup::new(), worker)
    }

    fn start_with(setup: Setup, worker: &str) -> Jobs {
        let (setup, alpha) = setup.with_library("alpha", true);
        let (setup, hangme) = setup.with_library("hangme-lib", false);
        let mut setup = setup.with_worker(worker);
        setup.quit_grace = Some(GRACE);
        make_repository(&alpha, None);
        make_repository(&hangme, None);
        let run = setup.start();
        Jobs { run, alpha, hangme }
    }

    fn here(&self, name: &str) -> PathBuf {
        self.run.scratch.root.join(name)
    }

    fn pid(&self, name: &str) -> u32 {
        let path = self.here(name);
        assert!(
            until(WAIT, || pid_in(&path).is_some()),
            "{name} never wrote"
        );
        pid_in(&path).unwrap()
    }

    /// The job that hangs, started, with the ids of its worker and of the worker's own child,
    /// both checked to be this test's.
    fn hanging_job(&self) -> (String, u32, u32) {
        let id = submit_update(&self.run.core, &self.hangme, "Bio", 1);
        let (pid, child) = (self.pid("hang-pid"), self.pid("hang-child"));
        assert!(is_own_child(pid), "{pid} is not a child of this test");
        assert!(is_in_group(child, pid), "{child} is not in {pid}'s group");
        (id, pid, child)
    }

    fn status_of(&self, id: &str) -> Option<JobStatus> {
        self.run
            .events
            .all()
            .into_iter()
            .find_map(|event| match event {
                CoreEvent::JobFinished { job, status, .. } if job.as_str() == id => Some(status),
                _ => None,
            })
    }

    fn wait_ended(&self, id: &str) -> JobStatus {
        self.run
            .events
            .wait_until("the job's end", |events| job_ended(events, id));
        self.status_of(id).unwrap()
    }
}

fn dead(pid: u32) -> bool {
    wait_until_dead(pid, WAIT)
}

fn alive(pid: u32) -> bool {
    !wait_until_dead(pid, Duration::from_millis(100))
}

fn refused() -> ApiError {
    ApiError::busy(BUSY)
}

// --- new work is refused -------------------------------------------------------------------------

#[test]
fn from_begin_quit_new_work_gets_busy_and_the_lookups_that_answer_while_quitting_still_run() {
    let run = Setup::new().start();
    assert!(!run.core.is_quitting());
    assert_eq!(run.core.call("short", How::pool(), || Ok(1)).wait(), Ok(1));
    run.core.begin_quit();
    // Set before `begin_quit` returned: a call made right after is refused.
    assert!(run.core.is_quitting());
    for how in [How::pool(), How::own()] {
        assert_eq!(run.core.call("short", how, || Ok(1)).wait(), Err(refused()));
    }
    assert_eq!(
        run.core
            .call("lookup", How::pool().answering_while_quitting(), || Ok(2))
            .wait(),
        Ok(2)
    );
    assert_eq!(
        run.core
            .call("stop", How::own().answering_while_quitting(), || Ok(3))
            .wait(),
        Ok(3)
    );
    assert_eq!(refused().kind, ErrorKind::Busy);
}

#[test]
fn a_call_queued_before_the_quit_is_refused_when_its_turn_comes_and_one_that_answers_still_runs() {
    let run = Setup::new().start();
    // Four calls hold the pool's four threads until the test lets them go.
    let open = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = channel();
    let holders: Vec<_> = (0..4)
        .map(|n| {
            let (open, started) = (open.clone(), started_tx.clone());
            run.core.call(&format!("holder {n}"), How::pool(), move || {
                started.send(()).unwrap();
                until(WAIT, || open.load(Ordering::SeqCst));
                Ok(())
            })
        })
        .collect();
    for _ in 0..4 {
        started_rx.recv_timeout(WAIT).unwrap();
    }
    // Both calls wait for a thread, made before the quit.
    let ran = Arc::new(AtomicBool::new(false));
    let queued = {
        let ran = ran.clone();
        run.core.call("queued", How::pool(), move || {
            ran.store(true, Ordering::SeqCst);
            Ok(1)
        })
    };
    let lookup = run.core.call(
        "queued lookup",
        How::pool().answering_while_quitting(),
        || Ok(2),
    );
    run.core.begin_quit();
    open.store(true, Ordering::SeqCst);
    for holder in holders {
        assert_eq!(holder.wait(), Ok(()));
    }
    // The turn of the first has come after the quit began: it is told, and its work never ran.
    assert_eq!(queued.wait(), Err(refused()));
    assert!(!ran.load(Ordering::SeqCst), "the work began after the quit");
    assert_eq!(lookup.wait(), Ok(2));
}

#[test]
fn the_quit_cancels_dictation_and_no_dictation_starts_after_it() {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let main = FakeMain::new();
    let run = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start();
    run.core.start_dictation().unwrap();
    assert!(run.core.dictation_running());
    run.core.begin_quit();
    assert!(until(WAIT, || !run.core.dictation_running()));
    let asked = standin.calls().len();
    assert_eq!(run.core.start_dictation(), Err(refused()));
    assert_eq!(standin.calls().len(), asked, "the platform was asked again");
    run.core.shutdown();
}

#[test]
fn a_second_begin_quit_does_nothing_and_shutdown_after_it_waits_for_the_steps() {
    let run = Setup::new().start();
    run.core.begin_quit();
    run.core.begin_quit();
    run.core.shutdown();
    run.core.begin_quit();
    let log = run.log();
    assert_eq!(
        log.matches("ending: the jobs are told to stop").count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches("the quit's steps have ended").count(),
        1,
        "{log}"
    );
}

#[test]
fn a_job_made_after_the_quit_began_ends_cancelled_without_starting_a_worker() {
    let jobs = Jobs::start(&worker(HANGS, "    exit 0"));
    jobs.run.core.begin_quit();
    let id = submit_update(&jobs.run.core, &jobs.hangme, "Bio", 1);
    assert_eq!(jobs.wait_ended(&id), JobStatus::Cancelled);
    jobs.run.core.shutdown();
    assert!(
        !jobs.here("hang-pid").exists(),
        "a worker was started for a job made while quitting"
    );
}

#[test]
fn a_job_made_after_quit_now_ends_cancelled_without_starting_a_worker() {
    let jobs = Jobs::start(&worker(HANGS, "    exit 0"));
    jobs.run.core.quit_now();
    let id = submit_update(&jobs.run.core, &jobs.hangme, "Bio", 1);
    assert_eq!(jobs.wait_ended(&id), JobStatus::Cancelled);
    assert!(
        !jobs.here("hang-pid").exists(),
        "a worker was started for a job made after quit_now"
    );
}

// --- the grace and what it ends ------------------------------------------------------------------

#[test]
fn at_the_grace_a_worker_that_ignores_the_stop_is_killed_with_its_own_child_and_no_one_is_told() {
    let notes = Arc::new(RecordingNotifier::default());
    let jobs = Jobs::start_with(
        Setup::new().with_notifier(notes.clone()),
        &worker(HANGS, "    exit 0"),
    );
    let (id, pid, child) = jobs.hanging_job();
    jobs.run.core.begin_quit();
    // The job goes on to the end of the grace, and then its worker is killed by the fleet.
    assert!(dead(pid), "the worker outlived the grace");
    assert!(dead(child), "the worker's own child outlived it");
    assert_eq!(jobs.wait_ended(&id), JobStatus::Cancelled);
    jobs.run.core.shutdown();
    assert!(
        notes.0.lock().unwrap().is_empty(),
        "{:?}",
        notes.0.lock().unwrap()
    );
    assert_eq!(jobs.run.core.fleet().counts(), (0, 0));
}

#[test]
fn a_call_at_work_gets_the_grace_and_a_lookup_that_answers_while_quitting_holds_nothing_up() {
    let mut setup = Setup::new();
    setup.quit_grace = Some(AN_HOUR);
    setup = setup.with_timings(Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    });
    let run = setup.start();
    let hold = |how: How| {
        let (began_tx, began_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        let call = run.core.call("held", how, move || {
            began_tx.send(()).unwrap();
            // Until it is let go, or the test has failed and dropped the sender.
            let _ = go_rx.recv();
            Ok(())
        });
        began_rx.recv_timeout(WAIT).unwrap();
        (call, go_tx)
    };
    let (pooled, pooled_go) = hold(How::pool());
    let (own, own_go) = hold(How::own());
    let (lookup, lookup_go) = hold(How::own().answering_while_quitting());
    let fleet = run.core.fleet().clone();
    let open_for_a_moment = || !until(Duration::from_millis(200), || fleet.is_closed());

    let (thread, done) = shut_down_on_a_thread(&run.core);
    assert!(until(WAIT, || run.core.is_quitting()));
    // No child is ended while either call is at work.
    assert!(open_for_a_moment(), "the quit did not wait for the calls");
    pooled_go.send(()).unwrap();
    assert_eq!(pooled.wait(), Ok(()));
    assert!(open_for_a_moment(), "the quit did not wait for the call");
    own_go.send(()).unwrap();
    assert_eq!(own.wait(), Ok(()));
    // The grace is an hour: the quit goes on because no call is left, with the lookup still held.
    done.recv_timeout(WAIT).expect("the lookup held the quit");
    thread.join().unwrap();
    lookup_go.send(()).unwrap();
    assert_eq!(lookup.wait(), Ok(()));
}

#[test]
fn a_call_that_does_not_end_is_left_at_the_end_of_the_grace() {
    let mut setup = Setup::new();
    setup.quit_grace = Some(GRACE);
    let run = setup.start();
    let (began_tx, began_rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let call = run.core.call("stuck", How::own(), move || {
        began_tx.send(()).unwrap();
        let _ = go_rx.recv();
        Ok(())
    });
    began_rx.recv_timeout(WAIT).unwrap();
    run.core.shutdown();
    assert!(call.wait_timeout(Duration::ZERO).is_none());
    go_tx.send(()).unwrap();
    assert_eq!(call.wait(), Ok(()));
}

/// The commit's process is being made when the grace ends (a program the system is slow to start):
/// it is under way like one that runs, and gets the same time.
#[test]
fn a_commit_whose_process_is_being_made_at_the_grace_is_let_finish_too() {
    // The first process is the `git` that reads the library's remote, the second is the commit.
    a_quit_while_a_process_of_a_commit_is_being_made(1);
}

/// The commit is under way from the look at the library's remote on, which comes just before it.
#[test]
fn a_commit_whose_remote_is_being_looked_at_at_the_grace_is_let_finish_too() {
    a_quit_while_a_process_of_a_commit_is_being_made(0);
}

fn a_quit_while_a_process_of_a_commit_is_being_made(pass: usize) {
    let mut setup = Setup::new().with_timings(Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    });
    // The held start is the commit's, not the sign-in refresh's.
    setup.auth_refresh = Some(AN_HOUR);
    let began = Fifo::new(&setup.scratch.root, "commit-began");
    let go = Fifo::new(&setup.scratch.root, "commit-go");
    let let_worker_end = Fifo::new(&setup.scratch.root, "worker-go");
    let writes = format!(
        "    echo $$ > \"$here/hang-pid\"\n    read go < '{}' || true\n{WRITES_ONE_FILE}",
        let_worker_end.path().display()
    );
    let jobs = Jobs::start_with(setup, &worker(&writes, &commit_waiting_for(&began, &go)));
    let id = submit_update(&jobs.run.core, &jobs.hangme, "Bio", 1);
    assert!(is_own_child(jobs.pid("hang-pid")));
    let fleet = jobs.run.core.fleet().clone();
    let (held, make) = hold_a_start(&fleet, pass);
    let_worker_end.signal(WAIT);
    held.recv_timeout(WAIT).unwrap();
    let (thread, done) = shut_down_on_a_thread(&jobs.run.core);
    assert!(until(WAIT, || fleet.is_closed()));
    // Past the time the jobs get once no commit is under way.
    std::thread::sleep(JOB_END_WAIT + Duration::from_millis(500));
    assert!(
        !jobs.run.log().contains("has not written its end in time"),
        "the quit did not wait for the commit that was being made"
    );
    make.send(()).unwrap();
    began.wait(WAIT);
    go.signal(WAIT);
    done.recv_timeout(WAIT).expect("the quit did not return");
    thread.join().unwrap();
    assert!(
        jobs.here("commit-done").exists(),
        "the commit was cut short"
    );
    assert_eq!(jobs.wait_ended(&id), JobStatus::Succeeded);
}

#[test]
fn a_commit_under_way_is_let_finish_while_the_other_children_are_killed_and_nothing_new_starts() {
    // The ceiling would kill the commit too, so it is far away: only the grace runs out here.
    let setup = Setup::new().with_timings(Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    });
    let began = Fifo::new(&setup.scratch.root, "commit-began");
    let go = Fifo::new(&setup.scratch.root, "commit-go");
    let jobs = Jobs::start_with(setup, &worker(HANGS, &commit_waiting_for(&began, &go)));
    let (hang_id, hang_pid, hang_child) = jobs.hanging_job();
    let alpha_id = submit_update(&jobs.run.core, &jobs.alpha, "Bio", 2);
    began.wait(WAIT);
    let commit_pid = jobs.pid("commit-pid");
    assert!(is_own_child(commit_pid));
    jobs.run.core.begin_quit();

    // The grace ends: the worker that hangs dies with its child, the commit does not.
    assert!(dead(hang_pid));
    assert!(dead(hang_child));
    assert_eq!(jobs.wait_ended(&hang_id), JobStatus::Cancelled);
    assert!(until(WAIT, || jobs.run.core.fleet().counts() == (1, 1)));
    assert!(alive(commit_pid));
    // The commit's job is not ended while its commit runs.
    assert!(jobs.status_of(&alpha_id).is_none());
    assert!(!jobs.here("commit-done").exists());

    // Nothing begins now: the check of the sign-in would start a worker.
    let before = jobs.run.calls_to("check-auth").len();
    let _ = jobs
        .run
        .core
        .check_sign_in("claude", arbor_core::SignInCheck::Forced);
    assert_eq!(jobs.run.calls_to("check-auth").len(), before);

    // The commit goes on to its own end, and the job ends with it.
    go.signal(WAIT);
    jobs.run
        .events
        .wait_until("the commit's job", |events| job_ended(events, &alpha_id));
    assert!(jobs.here("commit-done").exists());
    jobs.run.core.shutdown();
    assert_eq!(jobs.run.core.fleet().counts(), (0, 0));
    assert!(dead(commit_pid));
}

#[test]
fn a_commit_that_goes_on_past_the_ceiling_is_killed_there_with_nothing_left() {
    // Far enough away for a slow machine to look at the commit between the grace and the ceiling:
    // each look starts a `ps`.
    let timings = Timings {
        quit_ceiling: Duration::from_secs(6),
        ..Timings::fast()
    };
    let jobs = Jobs::start_with(
        Setup::new().with_timings(timings),
        &worker(HANGS, COMMIT_FOR_EVER),
    );
    let id = submit_update(&jobs.run.core, &jobs.alpha, "Bio", 1);
    let commit_pid = jobs.pid("commit-pid");
    assert!(is_own_child(commit_pid));
    jobs.run.core.begin_quit();
    assert!(until(WAIT, || jobs.run.log().contains("the grace is over")));
    assert!(alive(commit_pid), "killed at the grace, not at the ceiling");
    jobs.run.core.shutdown();
    assert!(dead(commit_pid), "the commit outlived the ceiling");
    assert!(
        jobs.run.log().contains("the ceiling is reached"),
        "{}",
        jobs.run.log()
    );
    assert_eq!(jobs.run.core.fleet().counts(), (0, 0));
    jobs.run
        .events
        .wait_until("the job's end", |events| job_ended(events, &id));
}

/// The last kill waits for the fleet's lock, which the test holds here. The bridge is told before
/// it: so the commit ends though the kill has not come, and its job says the quit cut it short.
/// Were the kill first, the job could see its commit killed before it knew of the quit, and call
/// it a commit that failed.
#[test]
fn the_bridge_is_told_of_the_end_before_the_last_kill_so_a_commit_cut_short_is_no_failure() {
    let notes = Arc::new(RecordingNotifier::default());
    let jobs = Jobs::start_with(
        Setup::new().with_notifier(notes.clone()),
        &worker(HANGS, COMMIT_FOR_EVER),
    );
    let id = submit_update(&jobs.run.core, &jobs.alpha, "Bio", 1);
    let commit_pid = jobs.pid("commit-pid");
    assert!(is_own_child(commit_pid));
    assert!(until(WAIT, || jobs.run.core.fleet().counts() == (1, 1)));
    let (thread, done) = jobs.run.core.fleet().holding_the_lock(|| {
        let ending = shut_down_on_a_thread(&jobs.run.core);
        assert!(
            dead(commit_pid),
            "nothing but the last kill told the commit to end"
        );
        ending
    });
    done.recv_timeout(WAIT).expect("the quit did not return");
    thread.join().unwrap();
    assert_eq!(jobs.wait_ended(&id), JobStatus::Cancelled);
    assert!(
        notes.0.lock().unwrap().is_empty(),
        "{:?}",
        notes.0.lock().unwrap()
    );
}

/// Core with `quit_ceiling` an hour away, so that a shutdown that returns did not wait for it.
fn start_with_a_far_ceiling(worker: &str) -> Jobs {
    let timings = Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    };
    Jobs::start_with(Setup::new().with_timings(timings), worker)
}

/// Runs `shutdown` on a thread of its own: the thread, and what says it has returned.
fn shut_down_on_a_thread(
    core: &Arc<arbor_core::Core>,
) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<()>) {
    let (done_tx, done_rx) = channel();
    let core = core.clone();
    let thread = std::thread::spawn(move || {
        core.shutdown();
        let _ = done_tx.send(());
    });
    (thread, done_rx)
}

/// Runs `shutdown` on a thread and says whether it returned within `WAIT`, which is far less than
/// the ceiling the test gives it.
fn shutdown_returns_within_the_wait(core: &Arc<arbor_core::Core>) -> bool {
    let (thread, done) = shut_down_on_a_thread(core);
    let returned = done.recv_timeout(WAIT).is_ok();
    if returned {
        thread.join().unwrap();
    }
    returned
}

#[test]
fn with_no_commit_or_sync_under_way_a_job_that_cannot_write_its_end_does_not_hold_the_quit_to_the_ceiling(
) {
    let jobs = start_with_a_far_ceiling(&worker(HANGS, "    exit 0"));
    let (id, pid, child) = jobs.hanging_job();
    // Another program holds the library's database, so the job can't write its end.
    let lock = WriteLock::take(&jobs.run.scratch, &jobs.hangme);
    jobs.run.core.begin_quit();
    assert!(
        shutdown_returns_within_the_wait(&jobs.run.core),
        "the quit waited for the ceiling with nothing under way"
    );
    // The worker was killed at the grace and the fleet holds nothing; the job is still stuck on
    // the database, which the quit did not wait for.
    assert!(dead(pid));
    assert!(dead(child));
    assert_eq!(jobs.run.core.fleet().counts(), (0, 0));
    assert!(jobs.status_of(&id).is_none(), "{:?}", jobs.status_of(&id));
    // Once the database is free the job writes its end.
    drop(lock);
    assert_eq!(jobs.wait_ended(&id), JobStatus::Cancelled);
}

/// The job's time starts when the last commit has ended, and is the job's own: here the commit
/// ends well after the grace, and the job then needs a moment to get past another program that
/// holds the library's database. A quit that gave it no time would return while the job waits,
/// which the test sees before it lets the database go. What stays a matter of time is the job's
/// own time (`JOB_END_WAIT`, counted by the quit): the database is let go well inside it.
#[test]
fn a_commit_that_ends_after_the_jobs_time_has_passed_still_gets_its_jobs_end_stored() {
    let setup = Setup::new().with_timings(Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    });
    let began = Fifo::new(&setup.scratch.root, "commit-began");
    let go = Fifo::new(&setup.scratch.root, "commit-go");
    let jobs = Jobs::start_with(setup, &worker(HANGS, &commit_waiting_for(&began, &go)));
    let alpha_id = submit_update(&jobs.run.core, &jobs.alpha, "Bio", 1);
    began.wait(WAIT);
    let commit_pid = jobs.pid("commit-pid");
    assert!(is_own_child(commit_pid));
    let lock = WriteLock::take(&jobs.run.scratch, &jobs.alpha);
    jobs.run.core.begin_quit();
    assert!(until(WAIT, || jobs.run.log().contains("the grace is over")));
    let (thread, done) = shut_down_on_a_thread(&jobs.run.core);
    // The commit runs on past the time the jobs are given, which counts from when the last commit
    // ends, not from the grace.
    std::thread::sleep(JOB_END_WAIT + Duration::from_millis(500));
    assert!(alive(commit_pid), "the commit was cut short");
    assert!(jobs.status_of(&alpha_id).is_none());
    go.signal(WAIT);
    assert!(until(WAIT, || jobs.here("commit-done").exists()));
    // Nothing is under way now, and the job waits for the database. A quit that gave the job no
    // time would return while it waits: the test lets the database go only when none has.
    assert!(
        done.recv_timeout(Duration::from_millis(300)).is_err(),
        "the quit went on without the job's end"
    );
    drop(lock);
    done.recv_timeout(WAIT).expect("the quit did not return");
    thread.join().unwrap();
    assert_eq!(
        jobs.status_of(&alpha_id),
        Some(JobStatus::Succeeded),
        "the quit went on without the job's end"
    );
    assert!(
        !jobs.run.log().contains("has not written its end in time"),
        "{}",
        jobs.run.log()
    );
}

#[test]
fn a_shutdown_with_the_hub_locked_ends_by_the_ceiling_and_kills_every_child() {
    let jobs = Jobs::start(&worker(HANGS, COMMIT_FOR_EVER));
    let (_id, pid, child) = jobs.hanging_job();
    let _lock = hold_the_hub(&jobs.run);
    let begun = Instant::now();
    jobs.run.core.shutdown();
    let took = begun.elapsed();
    assert!(dead(pid));
    assert!(dead(child));
    // The thread that asks the jobs to stop is stuck behind the hub, so the wait for Core's threads
    // runs to its deadline; the quit's own steps do not wait behind it.
    assert!(took <= shutdown_bound(), "shutdown took {took:?}");
    let log = jobs.run.log();
    assert!(log.contains("the grace is over"), "{log}");
    assert!(log.contains("the quit's steps have ended"), "{log}");
}

#[test]
fn a_core_dropped_without_a_quit_kills_its_workers() {
    let setup = Setup::new();
    let (setup, hangme) = setup.with_library("hangme-lib", true);
    let setup = setup.with_worker(&worker(HANGS, "    exit 0"));
    make_repository(&hangme, None);
    let (scratch, _events, _secrets, core) = setup.start_unguarded().unwrap();
    submit_update(&core, &hangme, "Bio", 1);
    let path = scratch.root.join("hang-pid");
    assert!(until(WAIT, || pid_in(&path).is_some()));
    let pid = pid_in(&path).unwrap();
    assert!(is_own_child(pid));
    drop(core);
    assert!(dead(pid), "the worker outlived its Core");
}

// --- quit_now ------------------------------------------------------------------------------------

/// Ends the stuck state when dropped, the last thing made stuck first: the hub is let go before
/// the thread that waits for it is waited for.
struct Release(Vec<Box<dyn FnOnce() + Send>>);

impl Drop for Release {
    fn drop(&mut self) {
        for release in self.0.drain(..).rev() {
            release();
        }
    }
}

/// Holds the hub's lock on a thread of its own until the returned guard is dropped.
fn hold_the_hub(run: &Running) -> Release {
    let hub = run.core.runner().hub().clone();
    let (inside_tx, inside_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let thread = std::thread::spawn(move || {
        hub.read(|_| {
            inside_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(WAIT);
        })
    });
    inside_rx.recv_timeout(WAIT).unwrap();
    Release(vec![Box::new(move || {
        let _ = release_tx.send(());
        let _ = thread.join();
    })])
}

/// Calls `quit_now`, which must be back at once, and says how long it took.
fn quit_now_within_two_seconds(run: &Running) -> Duration {
    let begun = Instant::now();
    run.core.quit_now();
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(2), "quit_now took {took:?}");
    took
}

/// What must hold after `quit_now` of a Core that had a hanging job: its worker and the worker's
/// own child are dead, new work is refused, and the commit (when there is one) was left.
fn assert_the_quit_took_effect(jobs: &Jobs, pid: u32, child: u32) {
    assert!(dead(pid), "the worker outlived quit_now");
    assert!(dead(child), "the worker's child outlived quit_now");
    assert!(jobs.run.core.is_quitting());
    assert_eq!(
        jobs.run.core.call("late", How::pool(), || Ok(())).wait(),
        Err(refused())
    );
}

#[test]
fn quit_now_kills_what_is_not_in_a_commit_refuses_new_work_and_leaves_the_commit_to_finish() {
    let setup = Setup::new();
    let began = Fifo::new(&setup.scratch.root, "commit-began");
    let go = Fifo::new(&setup.scratch.root, "commit-go");
    let jobs = Jobs::start_with(setup, &worker(HANGS, &commit_waiting_for(&began, &go)));
    let (_hang, pid, child) = jobs.hanging_job();
    let alpha_id = submit_update(&jobs.run.core, &jobs.alpha, "Bio", 2);
    began.wait(WAIT);
    let commit_pid = jobs.pid("commit-pid");
    assert!(is_own_child(commit_pid));

    quit_now_within_two_seconds(&jobs.run);
    assert_the_quit_took_effect(&jobs, pid, child);
    assert!(alive(commit_pid), "the commit under way was cut short");
    assert_eq!(jobs.run.core.fleet().counts(), (1, 1));
    go.signal(WAIT);
    jobs.run
        .events
        .wait_until("the commit's job", |events| job_ended(events, &alpha_id));
    assert!(jobs.here("commit-done").exists());
}

#[test]
fn quit_now_twice_after_begin_quit_during_shutdown_and_from_two_threads_is_safe() {
    let jobs = Jobs::start(&worker(HANGS, "    exit 0"));
    let (_id, pid, child) = jobs.hanging_job();
    jobs.run.core.begin_quit();
    std::thread::scope(|scope| {
        scope.spawn(|| jobs.run.core.shutdown());
        scope.spawn(|| jobs.run.core.quit_now());
        scope.spawn(|| jobs.run.core.quit_now());
    });
    jobs.run.core.quit_now();
    jobs.run.core.shutdown();
    assert_the_quit_took_effect(&jobs, pid, child);
}

/// Holds the next child's start where its process is made, as an exec that never returns, until
/// the returned sender is used. The receiver says when the start is held; later starts pass.
fn hold_the_next_start(fleet: &Fleet) -> (Receiver<()>, Sender<()>) {
    hold_a_start(fleet, 0)
}

/// [`hold_the_next_start`] for the start after `pass` others, which are let through.
fn hold_a_start(fleet: &Fleet, pass: usize) -> (Receiver<()>, Sender<()>) {
    let (inside_tx, inside_rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let seen = AtomicUsize::new(0);
    fleet.on_start(move |stage| {
        if stage == StartStage::Making && seen.fetch_add(1, Ordering::SeqCst) == pass {
            let _ = inside_tx.send(());
            let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    (inside_rx, go_tx)
}

/// A Core with a hanging job, `how` stuck, and a `quit_now`. `how` names what is stuck: `"hub"`,
/// `"database"`, `"gate"`, `"watch"`, `"sink"`, `"login shell"`, `"lines"`, `"start"` (a child's
/// start, held where its process is made), `"fleet lock"` (the fleet's lock taken by another
/// thread: the close waits its limit and ends nothing, so a second `quit_now`, with the lock free,
/// ends the children), `"watch sink"`, or `"all"` for every one of them but the last (which needs
/// a watch that works).
fn stuck(how: &[&str]) {
    let all = how.contains(&"all");
    // The watch that is held inside a sink needs a watch that works: `all` leaves it out.
    let is = |what: &str| how.contains(&what) || (all && what != "watch sink");
    let mut setup = if is("watch") {
        // The active library's watch is set up first, and the setup never returns.
        Setup::new().with_watch(FakeWatch::hanging())
    } else {
        Setup::new()
    };
    // The sign-in refresh starts a worker of its own now and then. A held start (below) is the
    // next child to start, and must be the job's, not the refresh's.
    setup.auth_refresh = Some(AN_HOUR);
    let notes = Arc::new(RecordingNotifier::default());
    let jobs = Jobs::start_with(
        setup.with_notifier(notes),
        &worker(if is("lines") { FLOODS } else { HANGS }, COMMIT_FOR_EVER),
    );
    let mut release = Release(Vec::new());
    let (id, pid, child) = jobs.hanging_job();
    if is("lines") {
        assert!(until(WAIT, || jobs.here("lines-written").exists()));
    }
    let mut held_start = None;
    if is("start") {
        // The next job's worker is held where its process is made, with nothing locked but its
        // own thread: the quit must end the hanging worker all the same.
        let (inside, go) = hold_the_next_start(jobs.run.core.fleet());
        held_start = Some(submit_update(&jobs.run.core, &jobs.alpha, "Bio", 2));
        inside.recv_timeout(WAIT).unwrap();
        release.0.push(Box::new(move || {
            let _ = go.send(());
        }));
    }
    if is("sink") {
        // The sink waits inside the end of the job: the thread that ends it is held there.
        let (go_tx, go_rx) = channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let ended = id.clone();
        jobs.run.events.on_event(move |event| {
            if matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == ended) {
                let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
            }
        });
        release.0.push(Box::new(move || {
            let _ = go_tx.send(());
        }));
    }
    if is("watch sink") {
        let held = hold_the_watch_thread_of(&jobs.run, &jobs.alpha);
        release.0.push(Box::new(move || drop(held)));
    }
    if is("database") {
        // A caller that writes a row waits for the lock.
        let lock = WriteLock::take(&jobs.run.scratch, &jobs.alpha);
        let core = jobs.run.core.clone();
        let alpha = jobs.alpha.clone();
        let blocked = std::thread::spawn(move || submit_update(&core, &alpha, "Bio", 9));
        release.0.push(Box::new(move || {
            drop(lock);
            let _ = blocked.join();
        }));
    }
    if is("gate") {
        release.0.append(&mut hold_the_gate(&jobs, &id).0);
    }
    let mut login_shell = None;
    if is("login shell") {
        // A question to a login shell that never answers, asked on a thread of the test's in
        // Core's own fleet, as the app's `PATH` is asked: the quit waits for none of it and ends
        // the shell.
        let shell = common::standin::sh(
            &jobs.run.scratch.root,
            "slowshell",
            "echo $$ > \"$(dirname \"$0\")/login-shell-pid\"\nsleep 120",
        );
        let fleet = jobs.run.core.fleet().clone();
        let asking = std::thread::spawn(move || {
            // A limit far past anything the test waits for: only the quit can end the shell.
            arbor_core::process::path::LoginShellPath::default().get(&shell, AN_HOUR, Some(&fleet))
        });
        let pid = jobs.pid("login-shell-pid");
        assert!(is_own_child(pid), "{pid} is not a child of this test");
        login_shell = Some((pid, asking));
    }
    if is("hub") {
        release.0.append(&mut hold_the_hub(&jobs.run).0);
    }

    let mut fleet_lock = None;
    if is("fleet lock") {
        let fleet = jobs.run.core.fleet().clone();
        let (inside_tx, inside_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        let holder = std::thread::spawn(move || {
            fleet.holding_the_lock(|| {
                inside_tx.send(()).unwrap();
                let _ = go_rx.recv_timeout(WAIT);
            })
        });
        inside_rx.recv_timeout(WAIT).unwrap();
        fleet_lock = Some((go_tx, holder));
    }

    quit_now_within_two_seconds(&jobs.run);
    if let Some((go, holder)) = fleet_lock {
        // The close could not get the lock in time. With the lock free a second call ends them.
        go.send(()).unwrap();
        holder.join().unwrap();
        jobs.run.core.quit_now();
    }
    assert_the_quit_took_effect(&jobs, pid, child);
    if let Some((shell, asking)) = login_shell {
        assert!(dead(shell), "the login shell outlived quit_now");
        assert_eq!(asking.join().unwrap(), None);
    }
    // The commit job's worker was never started here, so the fleet holds nothing spared.
    assert_eq!(jobs.run.core.fleet().counts().1, 0);
    drop(release);
    if let Some(id) = held_start {
        // The held start goes on when it is let go, and ends the child it makes.
        jobs.wait_ended(&id);
        assert!(until(WAIT, || jobs.run.core.fleet().counts() == (0, 0)));
    }
}

/// Holds the runner's gate on a thread of its own until the returned guard is dropped: the cancel
/// file of job `id` is a named pipe with no reader, so a cancel waits in the write with the gate
/// held.
fn hold_the_gate(jobs: &Jobs, id: &str) -> Release {
    let files = jobs.run.scratch.dirs().cache().join("job-files");
    let flag = cancel_file_path(&files, id);
    let _ = fs::remove_file(&flag);
    fs::create_dir_all(&files).unwrap();
    make_pipe(&flag);
    let core = jobs.run.core.clone();
    let cancelled = id.to_string();
    let waiting = std::thread::spawn(move || core.runner().cancel(&cancelled));
    Release(vec![Box::new(move || {
        // A reader that does not wait lets the write go. The pipe is taken away before the reader
        // goes, so that a cancel that comes later (a quit's) writes an ordinary file.
        use std::os::unix::fs::OpenOptionsExt;
        let _reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&flag);
        let _ = waiting.join();
        let _ = fs::remove_file(&flag);
    })])
}

#[test]
fn quit_now_returns_with_the_hubs_lock_held() {
    stuck(&["hub"]);
}

#[test]
fn quit_now_returns_with_a_library_database_locked_by_another_program() {
    stuck(&["database"]);
}

#[test]
fn quit_now_returns_with_the_runners_gate_held() {
    stuck(&["gate"]);
}

#[test]
fn quit_now_returns_with_a_watch_setup_that_hangs() {
    stuck(&["watch"]);
}

#[test]
fn quit_now_returns_with_a_child_start_held_where_its_process_is_made() {
    stuck(&["start"]);
}

#[test]
fn quit_now_returns_with_the_fleets_lock_taken_and_a_second_one_ends_the_children() {
    stuck(&["fleet lock"]);
}

#[test]
fn quit_now_returns_with_a_sink_that_blocks_the_end_of_a_job() {
    stuck(&["sink"]);
}

#[test]
fn quit_now_returns_with_a_sink_held_inside_a_watch_event() {
    stuck(&["watch sink"]);
}

#[test]
fn quit_now_returns_with_a_login_shell_that_hangs() {
    stuck(&["login shell"]);
}

#[test]
fn quit_now_returns_while_a_job_writes_ten_thousand_lines() {
    stuck(&["lines"]);
}

#[test]
fn quit_now_returns_with_a_worker_that_ignores_sigterm() {
    stuck(&[]);
}

#[test]
fn quit_now_returns_with_every_one_of_them_stuck_at_once() {
    stuck(&["all"]);
}

// --- the same quit, through shutdown, with a sink stuck ------------------------------------------

#[test]
fn a_quit_while_a_sink_blocks_the_end_of_a_job_still_ends_the_children_and_returns() {
    let jobs = Jobs::start(&worker(HANGS, "    exit 0"));
    let (id, pid, child) = jobs.hanging_job();
    let (go_tx, go_rx) = channel::<()>();
    let go_rx = Mutex::new(go_rx);
    jobs.run.events.on_event(move |event| {
        if matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == id) {
            let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    jobs.run.core.begin_quit();
    assert!(dead(pid));
    assert!(dead(child));
    // The job's thread is held in the sink; the shutdown returns at the ceiling, not before the
    // sink lets go.
    jobs.run.core.shutdown();
    let _ = go_tx.send(());
}

// --- the kill at the grace, whatever the quit's asking is stuck on -------------------------------

/// How long after the grace the children must be gone: far less than the hour the ceiling is away.
const SOON_AFTER_THE_GRACE: Duration = Duration::from_secs(3);

/// A job's worker, and the child it started, are dead soon after the grace, and the fleet is closed.
fn assert_ended_at_the_grace(jobs: &Jobs, pid: u32, child: u32) {
    assert!(
        wait_until_dead(pid, GRACE + SOON_AFTER_THE_GRACE),
        "the worker outlived the grace"
    );
    assert!(
        wait_until_dead(child, SOON_AFTER_THE_GRACE),
        "the worker's own child outlived the grace"
    );
    assert!(
        jobs.run.core.fleet().is_closed(),
        "the fleet was still open after the grace"
    );
}

#[test]
fn with_the_hubs_lock_held_the_children_are_killed_at_the_grace_whatever_the_ceiling() {
    let jobs = start_with_a_far_ceiling(&worker(HANGS, "    exit 0"));
    let (_id, pid, child) = jobs.hanging_job();
    let _hub = hold_the_hub(&jobs.run);
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
}

/// The thread that asks the jobs to stop is one of Core's: it is counted while it is stuck, so a
/// `shutdown` waits for it (to its deadline) and the count says it is there.
#[test]
fn the_thread_that_asks_the_jobs_to_stop_is_counted_while_it_is_stuck_on_the_hub() {
    let jobs = start_with_a_far_ceiling(&worker(HANGS, "    exit 0"));
    let (_id, pid, child) = jobs.hanging_job();
    let hub = hold_the_hub(&jobs.run);
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
    // The other background threads of a quit end at once; the one that asks is stuck on the hub.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        jobs.run.core.background_threads(),
        1,
        "the thread that asks the jobs to stop was not counted"
    );
    drop(hub);
    assert!(
        until(WAIT, || jobs.run.core.background_threads() == 0),
        "the thread that asks the jobs to stop did not end when the hub was let go"
    );
}

#[test]
fn with_the_runners_gate_held_the_children_are_killed_at_the_grace_whatever_the_ceiling() {
    let jobs = start_with_a_far_ceiling(&worker(HANGS, "    exit 0"));
    let (id, pid, child) = jobs.hanging_job();
    let _gate = hold_the_gate(&jobs, &id);
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
}

/// A Core whose app code (the UI thread's runner) never returns once the flag is set, until the
/// sender is dropped: ending dictation hands it the session's objects to let go of, so the quit's
/// asking is stuck there. The far ceiling is the quit's own. The sender is dropped before the Core
/// by a test that declares it after the Core.
fn jobs_with_an_app_that_can_get_stuck() -> (Jobs, Arc<AtomicBool>, std::sync::mpsc::Sender<()>) {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let stuck = Arc::new(AtomicBool::new(false));
    let (let_go, let_go_rx) = channel::<()>();
    let main = {
        let (stuck, let_go_rx) = (stuck.clone(), Mutex::new(let_go_rx));
        MainThread::new(move |step| {
            if stuck.load(Ordering::SeqCst) {
                // Until the test lets it go, or has failed and dropped its end.
                let _ = let_go_rx.lock().unwrap().recv();
            }
            step()
        })
    };
    let timings = Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    };
    let setup = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(main)
        .with_timings(timings);
    let jobs = Jobs::start_with(setup, &worker(HANGS, "    exit 0"));
    (jobs, stuck, let_go)
}

#[test]
fn with_the_app_stuck_in_ending_dictation_the_children_are_killed_at_the_grace_whatever_the_ceiling(
) {
    let (jobs, stuck, let_go) = jobs_with_an_app_that_can_get_stuck();
    // Let go before the Core is dropped, which waits for the quit.
    let _let_go = let_go;
    let (_id, pid, child) = jobs.hanging_job();
    jobs.run.core.start_dictation().unwrap();
    assert!(jobs.run.core.dictation_running());
    stuck.store(true, Ordering::SeqCst);
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
}

/// The asking never gets as far as telling the runner, so what keeps a job that waits from
/// starting when the one before it ends is the flag the quit's own thread raises first.
#[test]
fn with_the_app_stuck_a_job_that_waits_behind_a_killed_one_ends_cancelled_without_starting() {
    let (jobs, stuck, let_go) = jobs_with_an_app_that_can_get_stuck();
    let _let_go = let_go;
    let (_id, pid, child) = jobs.hanging_job();
    // The same class: it waits behind the first.
    let waiting = submit_update(&jobs.run.core, &jobs.hangme, "Bio", 2);
    jobs.run.core.start_dictation().unwrap();
    stuck.store(true, Ordering::SeqCst);
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
    assert_eq!(jobs.wait_ended(&waiting), JobStatus::Cancelled);
    let summary = jobs
        .run
        .events
        .all()
        .into_iter()
        .find_map(|event| match event {
            CoreEvent::JobFinished { job, summary, .. } if job.as_str() == waiting => Some(summary),
            _ => None,
        })
        .expect("the job that waited has ended");
    assert_eq!(summary, "Cancelled before it started");
}

#[test]
fn with_the_log_held_the_children_are_killed_at_the_grace_whatever_the_ceiling() {
    let timings = Timings {
        quit_ceiling: AN_HOUR,
        ..Timings::fast()
    };
    let setup = Setup::new().with_timings(timings);
    let pipe = LogPipe::new(&setup.scratch);
    let jobs = Jobs::start_with(setup, &worker(HANGS, "    exit 0"));
    // Let go before the Core is dropped, which waits for the quit.
    let mut pipe = pipe;
    let (_id, pid, child) = jobs.hanging_job();
    pipe.jam(jobs.run.core.log());
    jobs.run.core.begin_quit();
    assert_ended_at_the_grace(&jobs, pid, child);
}

#[test]
fn with_the_hubs_lock_held_a_commit_asked_for_after_the_grace_does_not_start() {
    let jobs = start_with_a_far_ceiling(&worker(HANGS, COMMIT_FOR_EVER));
    let (_id, _pid, _child) = jobs.hanging_job();
    let _hub = hold_the_hub(&jobs.run);
    jobs.run.core.begin_quit();
    assert!(
        until(GRACE + SOON_AFTER_THE_GRACE, || jobs
            .run
            .core
            .fleet()
            .is_closed()),
        "the fleet was still open after the grace"
    );
    let asked = jobs.run.bridge.run_json(
        &[
            "commit-written".to_string(),
            "--root".to_string(),
            jobs.hangme.display().to_string(),
        ],
        Duration::from_secs(10),
    );
    assert_eq!(
        asked.map_err(|error| error.kind),
        Err(ErrorKind::Busy),
        "a commit asked for after the grace was not refused"
    );
    assert!(
        !jobs.here("commit-pid").exists(),
        "a commit began after the grace"
    );
}

// --- what a quit's log lines wait for ------------------------------------------------------------

/// A setup whose Core writes its log to a named pipe the test holds the read end of.
fn setup_with_a_log_pipe() -> (Setup, LogPipe) {
    let setup = Setup::new();
    let pipe = LogPipe::new(&setup.scratch);
    (setup, pipe)
}

/// The queue's folder, read-only; whole again when dropped so the scratch folder can go.
struct Unwritable(PathBuf);

impl Unwritable {
    fn new(run: &Running) -> Unwritable {
        use std::os::unix::fs::PermissionsExt;
        let folder = run
            .core
            .pending_writes()
            .path()
            .parent()
            .unwrap()
            .to_path_buf();
        // The folder is made read-only: it must be the test's own.
        let scratch: &Scratch = &run.scratch;
        assert!(
            folder.starts_with(&scratch.root),
            "the queue's folder {folder:?} is not in the test's scratch folder"
        );
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        Unwritable(folder)
    }
}

impl Drop for Unwritable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

/// Runs `quit` on a thread and says whether it returned within `limit`.
fn returns_within(limit: Duration, quit: impl FnOnce() + Send + 'static) -> bool {
    let (done_tx, done) = channel();
    let thread = std::thread::spawn(move || {
        quit();
        let _ = done_tx.send(());
    });
    let returned = done.recv_timeout(limit).is_ok();
    if returned {
        thread.join().unwrap();
    }
    returned
}

/// Sets up a Core whose queue has a write it can't save and whose log is waiting, and gives `call`
/// the Core to end.
fn with_the_log_held_and_the_queue_unwritable(
    call: impl FnOnce(Arc<arbor_core::Core>) + Send + 'static,
) {
    let (setup, mut pipe) = setup_with_a_log_pipe();
    let run = setup.start();
    let _unwritable = Unwritable::new(&run);
    run.core.pending_writes().change(|queue| {
        queue.lanes.push(arbor_core::pending_writes::Lane {
            root: "r".into(),
            course: "c".into(),
            writes: Vec::new(),
        })
    });
    assert!(!run.core.pending_writes().path().exists());
    pipe.jam(run.core.log());
    let core = run.core.clone();
    let returned = returns_within(Duration::from_secs(2) + SHUTDOWN_SLACK, move || call(core));
    pipe.release();
    assert!(returned, "the quit waited for the log");
}

#[test]
fn quit_now_returns_within_two_seconds_with_the_log_held_and_the_queue_unwritable() {
    with_the_log_held_and_the_queue_unwritable(|core| core.quit_now());
}

#[test]
fn begin_quit_returns_within_two_seconds_with_the_log_held_and_the_queue_unwritable() {
    with_the_log_held_and_the_queue_unwritable(|core| core.begin_quit());
}

// --- shutdown's one deadline ---------------------------------------------------------------------

/// What a shutdown may take past the ceiling and `THREAD_WAIT`: the time its last wait needs to
/// wake on a machine that is busy. Less than any wait a shutdown could add past its deadline (a
/// save's lock, 400 ms; the bridge's stop, 500 ms), so one that does shows.
const SHUTDOWN_SLACK: Duration = Duration::from_millis(250);

fn shutdown_bound() -> Duration {
    Timings::fast().quit_ceiling + THREAD_WAIT + SHUTDOWN_SLACK
}

/// What keeps a Core's quit from ending: the log, which the quit's own thread writes a line to
/// after the kill, and the hub's lock, which the thread that asks the jobs to stop waits for. The
/// log is let go first, and both before the Core is dropped.
struct Hung {
    _pipe: LogPipe,
    _hub: Release,
}

/// A Core whose quit's own thread waits for the log, whose thread that asks the jobs to stop waits
/// for the hub, and one of whose threads does not end (a watch setup that never returns), with a
/// job that hangs.
fn core_that_hangs_where_it_can() -> (Jobs, u32, u32, Hung) {
    let setup = Setup::new()
        .with_watch(FakeWatch::hanging())
        .with_timings(Timings::fast());
    let mut pipe = LogPipe::new(&setup.scratch);
    let jobs = Jobs::start_with(setup, &worker(HANGS, "    exit 0"));
    let (_id, pid, child) = jobs.hanging_job();
    let hub = hold_the_hub(&jobs.run);
    pipe.jam(jobs.run.core.log());
    (
        jobs,
        pid,
        child,
        Hung {
            _pipe: pipe,
            _hub: hub,
        },
    )
}

/// Runs `shutdown` and says how long it took, with the worker and its child dead after it.
fn shutdown_took(jobs: &Jobs, pid: u32, child: u32) -> Duration {
    let begun = Instant::now();
    jobs.run.core.shutdown();
    let took = begun.elapsed();
    assert!(dead(pid));
    assert!(dead(child));
    took
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_with_the_hub_held_and_a_thread_that_hangs() {
    let (jobs, pid, child, _held) = core_that_hangs_where_it_can();
    let took = shutdown_took(&jobs, pid, child);
    assert!(took < shutdown_bound(), "shutdown took {took:?}");
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_with_the_queues_lock_held() {
    let (jobs, pid, child, _held) = core_that_hangs_where_it_can();
    let store = jobs.run.core.pending_writes().clone();
    let (inside_tx, inside) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let changing = std::thread::spawn(move || {
        store.change(|_| {
            inside_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        })
    });
    inside.recv_timeout(WAIT).unwrap();
    let took = shutdown_took(&jobs, pid, child);
    drop(release);
    changing.join().unwrap();
    assert!(took < shutdown_bound(), "shutdown took {took:?}");
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_with_the_files_lock_held_and_a_change_behind_it(
) {
    let (jobs, pid, child, _held) = core_that_hangs_where_it_can();
    let store = jobs.run.core.pending_writes().clone();
    let (inside_tx, inside) = channel::<()>();
    let holder = {
        let store = store.clone();
        std::thread::spawn(move || {
            store.holding_the_file_lock(|| {
                inside_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(8));
            })
        })
    };
    inside.recv_timeout(WAIT).unwrap();
    // A change whose write waits for the file's lock, so the file does not hold the queue.
    let changing = std::thread::spawn(move || {
        store.change(|queue| {
            queue.lanes.push(arbor_core::pending_writes::Lane {
                root: "r".into(),
                course: "c".into(),
                writes: Vec::new(),
            })
        })
    });
    std::thread::sleep(Duration::from_millis(50));
    let took = shutdown_took(&jobs, pid, child);
    holder.join().unwrap();
    changing.join().unwrap();
    assert!(took < shutdown_bound(), "shutdown took {took:?}");
}

/// A job that says one line and then hangs.
const SPEAKS_THEN_HANGS: &str = r#"    echo $$ > "$here/hang-pid"
    ( trap '' TERM; sleep 300 ) &
    echo $! > "$here/hang-child"
    trap '' TERM
    echo '{"type":"progress","message":"line"}'
    while true; do sleep 0.05; done"#;

/// Holds the thread of a job that says a line in the sink, until the returned sender is dropped.
/// The receiver says the thread is there. Called before the job is submitted.
fn hold_the_next_job_in_the_sink(
    run: &Running,
) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
    let (let_go, let_go_rx) = channel::<()>();
    let let_go_rx = Mutex::new(let_go_rx);
    let (inside_tx, inside) = channel::<()>();
    let inside_tx = Mutex::new(inside_tx);
    run.events.on_event(move |event| {
        if matches!(event, CoreEvent::Progress { job: Some(_), .. }) {
            let _ = inside_tx.lock().unwrap().send(());
            let _ = let_go_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    (let_go, inside)
}

/// The bridge waits for a child's thread to be done with it: here the job's thread is held in the
/// sink with the worker's last line, and the worker is killed.
#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_with_a_job_held_in_the_sink_and_a_thread_that_hangs(
) {
    let setup = Setup::new()
        .with_watch(FakeWatch::hanging())
        .with_timings(Timings::fast());
    let pipe = LogPipe::new(&setup.scratch);
    let jobs = Jobs::start_with(setup, &worker(SPEAKS_THEN_HANGS, "    exit 0"));
    let (let_go, inside) = hold_the_next_job_in_the_sink(&jobs.run);
    let (_id, pid, child) = jobs.hanging_job();
    inside.recv_timeout(WAIT).unwrap();
    // Let go before the Core is dropped.
    let mut pipe = pipe;
    pipe.jam(jobs.run.core.log());
    let took = shutdown_took(&jobs, pid, child);
    drop(let_go);
    assert!(took < shutdown_bound(), "shutdown took {took:?}");
}

/// A shutdown called when the ceiling and the two seconds after it have gone by still waits for
/// Core's threads, for two seconds from its own call, and no longer.
#[test]
fn a_shutdown_called_after_the_ceiling_waits_two_seconds_from_its_call_for_a_thread_that_hangs() {
    let jobs = Jobs::start_with(
        Setup::new().with_timings(Timings::fast()),
        &worker(HANGS, "    exit 0"),
    );
    let (_id, pid, child) = jobs.hanging_job();
    let _hub = hold_the_hub(&jobs.run);
    jobs.run.core.begin_quit();
    std::thread::sleep(Timings::fast().quit_ceiling + THREAD_WAIT + Duration::from_millis(150));
    let took = shutdown_took(&jobs, pid, child);
    assert!(
        took >= THREAD_WAIT,
        "shutdown did not wait for the thread that hangs: {took:?}"
    );
    assert!(
        took < THREAD_WAIT + SHUTDOWN_SLACK,
        "shutdown took {took:?}"
    );
}

/// What a shutdown waits for after the ceiling it waits for out of one deadline. Here what comes
/// first (the fleet's lock, which the test lets go a moment before the deadline) uses nearly all of
/// it: the bridge's wait for a job held in the sink, and the last save, whose queue is locked, get
/// what is left and not each its own limit.
#[test]
fn shutdown_gives_the_bridge_and_the_last_save_only_what_is_left_of_its_deadline() {
    let setup = Setup::new()
        .with_watch(FakeWatch::hanging())
        .with_timings(Timings::fast());
    let pipe = LogPipe::new(&setup.scratch);
    let jobs = Jobs::start_with(setup, &worker(SPEAKS_THEN_HANGS, "    exit 0"));
    let (let_go, inside) = hold_the_next_job_in_the_sink(&jobs.run);
    let (_id, pid, child) = jobs.hanging_job();
    inside.recv_timeout(WAIT).unwrap();
    // Let go before the Core is dropped.
    let mut pipe = pipe;
    pipe.jam(jobs.run.core.log());
    let (queue_inside, queue_held) = channel::<()>();
    let (queue_release, queue_release_rx) = channel::<()>();
    let store = jobs.run.core.pending_writes().clone();
    let changing = std::thread::spawn(move || {
        store.change(|_| {
            queue_inside.send(()).unwrap();
            let _ = queue_release_rx.recv_timeout(Duration::from_secs(10));
        })
    });
    queue_held.recv_timeout(WAIT).unwrap();
    let free_at =
        Instant::now() + Timings::fast().quit_ceiling + THREAD_WAIT - Duration::from_millis(150);
    let fleet = jobs.run.core.fleet().clone();
    let (fleet_inside, fleet_held) = channel::<()>();
    let holding = std::thread::spawn(move || {
        fleet.holding_the_lock(|| {
            fleet_inside.send(()).unwrap();
            std::thread::sleep(free_at.saturating_duration_since(Instant::now()));
        })
    });
    fleet_held.recv_timeout(WAIT).unwrap();
    let took = shutdown_took(&jobs, pid, child);
    holding.join().unwrap();
    drop(queue_release);
    changing.join().unwrap();
    drop(let_go);
    assert!(took < shutdown_bound(), "shutdown took {took:?}");
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_with_the_log_held_and_the_queue_unwritable() {
    let (setup, mut pipe) = setup_with_a_log_pipe();
    let run = setup.with_timings(Timings::fast()).start();
    let _unwritable = Unwritable::new(&run);
    run.core.pending_writes().change(|queue| {
        queue.lanes.push(arbor_core::pending_writes::Lane {
            root: "r".into(),
            course: "c".into(),
            writes: Vec::new(),
        })
    });
    pipe.jam(run.core.log());
    let core = run.core.clone();
    let begun = Instant::now();
    let returned = returns_within(shutdown_bound(), move || core.shutdown());
    let took = begun.elapsed();
    pipe.release();
    assert!(returned, "shutdown waited for the log: {took:?}");
}
