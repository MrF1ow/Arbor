//! The bridge's call that keeps everything a worker said and how it ended, against stand-in
//! workers: the exit code with both streams, the deadline, the output limit, the keys hidden in
//! both streams, and a worker that leaves a child holding its pipes.
//!
//! Events are ordered with pipes the stand-ins read, never with a sleep.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::python::{Links, PythonBridge, WorkerOutput};
use arbor_core::{ErrorKind, Level, LogWriter, MemorySecretStore, SecretStore, Settings};
use common::standin::{pid_in, sh, wait_until_dead, with_sh_worker, Fifo};
use common::{fixed_clock, Scratch};

const PROMPT: Duration = Duration::from_secs(60);
const KEY: &str = "sk-test-arbor-not-a-real-key";

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// A bridge whose worker is the shell script `body`, in place of `uv run … arbor-worker`.
fn worker(scratch: &Scratch, body: &str) -> PythonBridge {
    let script = sh(
        &scratch.root,
        "worker",
        &format!("here='{}'\n{body}", scratch.root.display()),
    );
    with_sh_worker(PythonBridge::for_test(&scratch.root), &script).without_serve()
}

#[test]
fn run_captured_keeps_stdout_stderr_and_the_exit_code_of_a_failing_worker() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "echo '[{\"from\":\"a\",\"to\":\"b\"}]'\necho \"Couldn't name a\" >&2\nexit 1",
    );

    let output = bridge
        .run_captured(&args(&["apply-auto-names", "--root", "/r"]), PROMPT)
        .unwrap();

    assert_eq!(
        output,
        WorkerOutput {
            stdout: "[{\"from\":\"a\",\"to\":\"b\"}]\n".into(),
            stderr: "Couldn't name a\n".into(),
            code: Some(1),
        }
    );
}

#[test]
fn run_captured_gives_no_code_for_a_worker_a_signal_ended() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "echo before\nkill -9 $$");

    let output = bridge.run_captured(&args(&["probe"]), PROMPT).unwrap();

    assert_eq!((output.code, output.stdout.as_str()), (None, "before\n"));
}

/// Lets a stand-in that waits on a pipe go on when the test ends, whichever way: a test that fails
/// leaves none behind. A pipe nobody has open for reading is not opened, and nothing is done.
struct Release<'a>(&'a Fifo);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut pipe) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(self.0.path())
        {
            let _ = pipe.write_all(b"x\n");
        }
    }
}

/// What the call that ran a worker to its end gave, and how long after the worker's own end it
/// came back. The worker writes to the pipe `ended` as its last act, so the time is counted from
/// there and not from the start of the call, which also holds the time to start the worker.
fn returned_after_the_worker_ended(
    scratch: &Scratch,
    bridge: &PythonBridge,
    deadline: Duration,
) -> (WorkerOutput, Duration) {
    let ended = Fifo::new(&scratch.root, "ended");
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = {
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            let output = bridge.run_captured(&args(&["probe"]), deadline);
            let _ = tx.send((output, Instant::now()));
        })
    };
    ended.wait(PROMPT);
    let worker_ended = Instant::now();
    let (output, returned) = rx
        .recv_timeout(PROMPT)
        .expect("the call did not return within a minute of the worker's end");
    caller.join().unwrap();
    (
        output.unwrap(),
        returned.saturating_duration_since(worker_ended),
    )
}

/// How long after the worker's end a call may return, when a child of the worker still holds the
/// pipes and when none does. The call leaves such a child after a quarter of a second; one that
/// waited for the pipes would be there until its deadline, which these tests set to 100 s. 20 s
/// lies between the two, with room for a slow machine.
const RETURN_BOUND: Duration = Duration::from_secs(20);

#[test]
fn run_captured_stops_a_worker_that_outlives_its_deadline_and_the_child_that_holds_its_pipes() {
    let scratch = Scratch::new();
    let enter = Fifo::new(&scratch.root, "enter");
    let hold = Fifo::new(&scratch.root, "hold");
    let child_hold = Fifo::new(&scratch.root, "child-hold");
    let _release = (Release(&hold), Release(&child_hold));
    // The worker has a child of its own that holds its pipes and waits on a pipe, and waits on
    // one itself: both are in the worker's group, which a deadline ends whole.
    let bridge = worker(
        &scratch,
        "echo $$ > \"$here/pid\"\n/bin/sh -c 'read x < \"$1\"' sh \"$here/child-hold\" &\necho $! > \"$here/child\"\nprintf x > \"$here/enter\"\nread x < \"$here/hold\"\necho late",
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = {
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            let _ = tx.send(bridge.run_captured(&args(&["probe"]), Duration::from_secs(2)));
        })
    };
    enter.wait(PROMPT);
    let error = rx.recv_timeout(PROMPT).unwrap().unwrap_err();
    caller.join().unwrap();

    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(error.message, "worker timed out after 2s: probe");
    let pid = pid_in(&scratch.root.join("pid")).expect("the worker wrote its process id");
    assert!(
        wait_until_dead(pid, Duration::from_secs(10)),
        "the worker is still running"
    );
    let child = pid_in(&scratch.root.join("child")).expect("the child wrote its process id");
    assert!(
        wait_until_dead(child, Duration::from_secs(10)),
        "the child of the worker is still running"
    );
}

#[test]
fn run_captured_returns_a_moment_after_the_worker_exits_when_a_grandchild_holds_the_pipes() {
    let scratch = Scratch::new();
    let hold = Fifo::new(&scratch.root, "hold");
    let _release = Release(&hold);
    let bridge = worker(
        &scratch,
        "/bin/sh -c 'read x < \"$1\"' sh \"$here/hold\" &\necho $! > \"$here/holder\"\necho '{\"ok\":true}'\nprintf x > \"$here/ended\"",
    );

    let (output, after_the_end) =
        returned_after_the_worker_ended(&scratch, &bridge, Duration::from_secs(100));

    // The holder still waits for the pipe `hold`, which only this test writes to: a call that
    // waited for the end of the pipes would be here until its deadline.
    assert!(after_the_end < RETURN_BOUND, "{after_the_end:?}");
    assert_eq!(
        (output.code, output.stdout.as_str()),
        (Some(0), "{\"ok\":true}\n")
    );
    let holder = pid_in(&scratch.root.join("holder")).expect("the holder's process id");
    hold.signal(PROMPT);
    assert!(
        wait_until_dead(holder, Duration::from_secs(10)),
        "the holder is still running"
    );
}

#[test]
fn run_captured_returns_at_once_when_a_clean_worker_leaves_no_pipe_holder() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "echo '{\"ok\":true}'\nprintf x > \"$here/ended\"");

    let (output, after_the_end) =
        returned_after_the_worker_ended(&scratch, &bridge, Duration::from_secs(100));

    assert_eq!(output.stdout, "{\"ok\":true}\n");
    assert!(after_the_end < RETURN_BOUND, "{after_the_end:?}");
}

#[test]
fn a_key_the_worker_prints_is_hidden_in_both_streams_and_in_an_error() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "echo \"out $ARBOR_OPENAI_API_KEY\"\necho \"err $ARBOR_OPENAI_API_KEY\" >&2\nexit 3",
    );
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    let log = LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock());
    bridge.connect(Links {
        secrets: Arc::new(store) as Arc<dyn SecretStore>,
        log,
        settings: Arc::new(Settings::default),
        clock: fixed_clock(),
        block_remote_api: false,
    });

    let output = bridge
        .run_captured(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
        .unwrap();

    assert_eq!(
        (output.stdout.as_str(), output.stderr.as_str(), output.code),
        ("out ***\n", "err ***\n", Some(3))
    );
}

#[test]
fn run_captured_fails_for_an_output_past_the_limit_and_names_the_command() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "head -c 4096 /dev/zero | tr '\\000' x").with_output_limit(1024);

    let error = bridge
        .run_captured(&args(&["split-source", "--root", "/r"]), PROMPT)
        .unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "worker printed more than 1 KiB of output: split-source"
    );
}

#[test]
fn run_captured_passes_the_clock_to_the_commands_that_take_it() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "echo \"$*\"").with_clock(fixed_clock());

    let output = bridge
        .run_captured(&args(&["replace-lecture", "--root", "/r"]), PROMPT)
        .unwrap();

    assert!(
        output.stdout.contains("--now 2026-12-23T10:11:12Z"),
        "{output:?}"
    );
}
