//! The quit with the persistent `serve` worker running: a Core whose bridge keeps `serve` on, which
//! every other Core test turns off.
//!
//! The worker is a stand-in script. Asked to `serve` it execs a small Python program that writes its
//! process id to `serve-pids`, notes each request it reads in `serve-requests`, and answers it,
//! unless the request's arguments hold `die` (it exits at once, as a worker that crashed under a
//! request does) or `hang` (it never answers). A start of the worker is held where its process is
//! made, with the fleet's start hook, for the thread named `serve-caller` only: Core's own threads
//! start children too (the sign-in refresh, the start of the worker ahead of its first call), and
//! none of them is held.
//!
//! A test waits for a marker, never for a time, and takes the process ids in `serve-pids` for ones
//! it may look at because they are the worker's; it sends no signal.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arbor_core::backend::THREAD_WAIT;
use arbor_core::process::{Fleet, StartStage};
use arbor_core::{ApiError, ErrorKind, PythonBridge, Timings};
use common::log_pipe::LogPipe;
use common::standin::wait_until_dead;
use core_support::{until, Running, Setup, WAIT};

/// What the worker does when asked to `serve`; every other command it is asked is answered.
const WORKER: &str = r#"
case "$1" in
  serve) exec python3 "$here/serve.py" ;;
  check-auth) echo '{"authenticated":true}' ;;
esac
"#;

/// The `serve` worker: one JSON line in, one out, by the id the request has.
const SERVE: &str = r#"
import json, os, sys, time
here = os.path.dirname(os.path.abspath(__file__))

def note(name, text):
    with open(os.path.join(here, name), "a") as f:
        f.write(text + "\n")

note("serve-pids", str(os.getpid()))
for line in sys.stdin:
    if not line.strip():
        continue
    request = json.loads(line)
    argv = request["argv"]
    note("serve-requests", " ".join(argv))
    if "die" in argv:
        os._exit(0)
    if "hang" in argv:
        time.sleep(120)
    sys.stdout.write(json.dumps({"id": request["id"], "exit": 0, "stdout": "{\"ok\":true}", "stderr": ""}) + "\n")
    sys.stdout.flush()
"#;

/// How long a start is held at most: past a test that failed, never for ever.
const HOLD: Duration = Duration::from_secs(6);
/// What a return may take beyond its bound on a machine that is busy: less than the least wait a
/// shutdown could add past its deadline (a save's lock, 400 ms), so one that does shows.
const SLACK: Duration = Duration::from_millis(250);
/// How long the quit's own wait for Core's threads and its ceiling add up to, and the slack.
fn shutdown_bound() -> Duration {
    Timings::fast().quit_ceiling + THREAD_WAIT + SLACK
}

fn setup() -> Setup {
    let setup = Setup::new().with_serve().with_worker(WORKER);
    fs::write(setup.scratch.root.join("serve.py"), SERVE).unwrap();
    setup
}

fn serve_core() -> Running {
    setup().start()
}

/// A Core whose log can be made to wait, so that the quit's own thread does not end its steps and
/// `shutdown` goes on at the ceiling. The pipe is let go before the Core is dropped (declare it
/// after the Core).
fn serve_core_with_a_log_that_can_wait() -> (Running, LogPipe) {
    let setup = setup();
    let pipe = LogPipe::new(&setup.scratch);
    (setup.start(), pipe)
}

/// The process ids the worker wrote, one for each time it started.
fn serve_pids(root: &Path) -> Vec<u32> {
    fs::read_to_string(root.join("serve-pids"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn serve_requests(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("serve-requests"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Asserts that every worker the run started is gone.
fn assert_no_worker_left(root: &Path) {
    for pid in serve_pids(root) {
        assert!(
            wait_until_dead(pid, WAIT),
            "the serve worker {pid} is still running"
        );
    }
}

/// A start of the worker held where its process is made.
struct Held {
    inside: Receiver<()>,
    go: Sender<()>,
}

impl Held {
    fn wait_inside(&self) {
        self.inside
            .recv_timeout(WAIT)
            .expect("the start of the serve worker was never held");
    }

    /// Lets the start go on.
    fn release(&self) {
        let _ = self.go.send(());
    }
}

/// Holds the first start of a child that the thread named `serve-caller` makes, at the moment
/// before its process is made, until [`Held::release`] or [`HOLD`].
fn hold_the_start_of_the_serve_caller(fleet: &Fleet) -> Held {
    let (inside_tx, inside) = channel();
    let (go, go_rx) = channel::<()>();
    let (inside_tx, go_rx) = (Mutex::new(inside_tx), Mutex::new(go_rx));
    let held = AtomicBool::new(false);
    fleet.on_start(move |stage| {
        let ours = std::thread::current().name() == Some("serve-caller");
        if stage == StartStage::Making && ours && !held.swap(true, Ordering::SeqCst) {
            let _ = inside_tx.lock().unwrap().send(());
            let _ = go_rx.lock().unwrap().recv_timeout(HOLD);
        }
    });
    Held { inside, go }
}

/// A call to the worker, from a thread named `serve-caller`, with `word` in its arguments. A read
/// whose worker was lost is sent once more, to a new worker: with `die` that new start is the one a
/// test holds.
fn call_with(bridge: &PythonBridge, word: &str) -> JoinHandle<Result<serde_json::Value, ApiError>> {
    let bridge = bridge.clone();
    let args: Vec<String> = ["library-show", "--root", "/r", word]
        .iter()
        .map(|part| part.to_string())
        .collect();
    std::thread::Builder::new()
        .name("serve-caller".to_string())
        .spawn(move || bridge.run_json(&args, Duration::from_secs(120)))
        .unwrap()
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_while_the_serve_worker_is_being_started() {
    let (run, pipe) = serve_core_with_a_log_that_can_wait();
    let mut pipe = pipe;
    let held = hold_the_start_of_the_serve_caller(run.core.fleet());
    let caller = call_with(&run.bridge, "die");
    held.wait_inside();
    pipe.jam(run.core.log());

    let begun = Instant::now();
    run.core.shutdown();
    let took = begun.elapsed();
    held.release();
    pipe.release();

    assert!(
        took < shutdown_bound(),
        "shutdown took {took:?}, past the ceiling and the two seconds for Core's threads"
    );
    let answer = caller.join().unwrap();
    let error = answer.expect_err("a call that came to a shut-down pool is refused");
    assert_eq!(error.kind, ErrorKind::Busy, "{error:?}");
    assert_no_worker_left(&run.scratch.root);
    assert!(
        !run.bridge.has_serve_worker(),
        "the worker the start made after the quit is not kept"
    );
}

#[test]
fn quit_now_returns_within_two_seconds_while_the_serve_worker_is_being_started() {
    let run = serve_core();
    let held = hold_the_start_of_the_serve_caller(run.core.fleet());
    let caller = call_with(&run.bridge, "die");
    held.wait_inside();

    let begun = Instant::now();
    run.core.quit_now();
    let took = begun.elapsed();
    held.release();

    assert!(took < Duration::from_secs(2), "quit_now took {took:?}");
    assert!(caller.join().unwrap().is_err());
    assert_no_worker_left(&run.scratch.root);
}

#[test]
fn dropping_core_returns_within_two_seconds_while_the_serve_worker_is_being_started() {
    let (scratch, _events, _secrets, core, bridge) = setup().start_with_bridge().unwrap();
    let held = hold_the_start_of_the_serve_caller(core.fleet());
    let caller = call_with(&bridge, "die");
    held.wait_inside();

    let begun = Instant::now();
    drop(core);
    let took = begun.elapsed();
    held.release();

    assert!(took < Duration::from_secs(2), "dropping Core took {took:?}");
    assert!(caller.join().unwrap().is_err());
    assert_no_worker_left(&scratch.root);
    // The last handle of the bridge is let go here, which stops a worker the pool still holds.
    drop(bridge);
}

#[test]
fn a_quit_ends_the_serve_worker_that_is_running() {
    let run = serve_core();
    let root = run.scratch.root.clone();
    let answered = run
        .bridge
        .run_json(
            &["library-show", "--root", "/r", "ok"].map(String::from),
            Duration::from_secs(60),
        )
        .expect("the worker answers");
    assert_eq!(answered["ok"], true);
    assert!(run.bridge.has_serve_worker());
    let pids = serve_pids(&root);
    assert!(!pids.is_empty(), "the worker wrote its process id");

    run.core.shutdown();

    assert!(!run.bridge.has_serve_worker());
    assert_no_worker_left(&root);
}

#[test]
fn a_quit_ends_the_serve_worker_that_is_answering_a_call_and_the_call() {
    let (run, pipe) = serve_core_with_a_log_that_can_wait();
    let mut pipe = pipe;
    let root = run.scratch.root.clone();
    let caller = call_with(&run.bridge, "hang");
    assert!(
        until(WAIT, || serve_requests(&root)
            .iter()
            .any(|line| line.contains("hang"))),
        "the worker never took the request"
    );
    pipe.jam(run.core.log());

    let begun = Instant::now();
    run.core.shutdown();
    let took = begun.elapsed();
    pipe.release();

    assert!(took < shutdown_bound(), "shutdown took {took:?}");
    let answer = caller.join().unwrap();
    assert!(answer.is_err(), "the call that was waiting is answered");
    assert!(!run.bridge.has_serve_worker());
    assert_no_worker_left(&root);
}
