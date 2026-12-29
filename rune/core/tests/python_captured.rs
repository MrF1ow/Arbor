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

#[test]
fn run_captured_stops_a_worker_that_outlives_its_deadline() {
    let scratch = Scratch::new();
    let enter = Fifo::new(&scratch.root, "enter");
    let hold = Fifo::new(&scratch.root, "hold");
    let _ = &hold;
    let bridge = worker(
        &scratch,
        "echo $$ > \"$here/pid\"\nprintf x > \"$here/enter\"\nread x < \"$here/hold\"\necho late",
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
}

#[test]
fn run_captured_returns_a_moment_after_the_worker_exits_when_a_grandchild_holds_the_pipes() {
    let scratch = Scratch::new();
    let hold = Fifo::new(&scratch.root, "hold");
    let bridge = worker(
        &scratch,
        "/bin/sh -c 'read x < \"$1\"' sh \"$here/hold\" &\necho $! > \"$here/holder\"\necho '{\"ok\":true}'",
    );
    let start = Instant::now();

    let output = bridge
        .run_captured(&args(&["probe"]), Duration::from_secs(100))
        .unwrap();

    // The holder still waits for the pipe `hold`, which only this test writes to: a call that
    // waited for the end of the pipes would be here until its deadline.
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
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
    let bridge = worker(&scratch, "echo '{\"ok\":true}'");
    let start = Instant::now();

    let output = bridge
        .run_captured(&args(&["probe"]), Duration::from_secs(100))
        .unwrap();

    assert_eq!(output.stdout, "{\"ok\":true}\n");
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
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
