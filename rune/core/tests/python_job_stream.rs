//! A job's worker through the bridge: lines as they are printed, the exit code as an answer, no
//! deadline, no one-shot slot, keys hidden, and the stop that ends only the wait for `uv sync`.

mod common;

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::python::{Links, PythonBridge};
use arbor_core::{ErrorKind, Level, LogWriter, MemorySecretStore, SecretStore, Settings};
use common::standin::{pid_in, sh, wait_until_dead, Fifo};
use common::{fixed_clock, Scratch};

const WAIT: Duration = Duration::from_secs(60);
const KEY: &str = "sk-test-arbor-not-a-real-key";

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

fn worker(scratch: &Scratch, body: &str) -> PythonBridge {
    let script = sh(&scratch.root, "worker", body);
    PythonBridge::for_test(&scratch.root)
        .with_worker_command(script, Vec::new())
        .without_serve()
}

fn lines_of(bridge: &PythonBridge, sub: &[&str]) -> (Vec<String>, arbor_core::python::StreamEnd) {
    let mut lines = Vec::new();
    let end = bridge
        .run_job_stream(&args(sub), &|| false, &mut |line| {
            lines.push(line.to_string())
        })
        .expect("the worker ran");
    (lines, end)
}

#[test]
fn a_job_stream_gives_each_line_the_last_one_and_the_exit_code_of_a_worker_that_fails() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "echo '{\"type\":\"run_started\"}'\necho 'plain text'\necho '{\"type\":\"run_done\"}'\necho 'it broke' >&2\nexit 4",
    );
    let (lines, end) = lines_of(&bridge, &["update"]);
    assert_eq!(
        lines,
        [
            "{\"type\":\"run_started\"}",
            "plain text",
            "{\"type\":\"run_done\"}"
        ]
    );
    assert_eq!(end.code, Some(4));
    assert_eq!(end.last_line, "{\"type\":\"run_done\"}");
    assert_eq!(end.stderr.trim(), "it broke");
}

#[test]
fn a_job_stream_of_a_worker_that_prints_nothing_has_an_empty_last_line() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "exit 0");
    let (lines, end) = lines_of(&bridge, &["update"]);
    assert!(lines.is_empty());
    assert_eq!(end.code, Some(0));
    assert_eq!(end.last_line, "");
}

#[test]
fn lines_arrive_while_the_worker_still_runs_and_it_has_no_deadline() {
    let scratch = Scratch::new();
    let pipes = Scratch::new();
    let printed = Fifo::new(pipes.dir.path(), "printed");
    let go = Fifo::new(pipes.dir.path(), "go");
    let bridge = worker(
        &scratch,
        &format!(
            "echo first\nprintf x > '{}'\nread go < '{}' || true\necho second",
            printed.path().display(),
            go.path().display()
        ),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let thread = {
        let bridge = bridge.clone();
        let seen = seen.clone();
        std::thread::spawn(move || {
            bridge.run_job_stream(&args(&["update"]), &|| false, &mut |line| {
                seen.lock().unwrap().push(line.to_string())
            })
        })
    };
    printed.wait(WAIT);
    // The worker is blocked, and its first line has arrived.
    let first = loop {
        if let Some(line) = seen.lock().unwrap().first().cloned() {
            break line;
        }
        std::thread::yield_now();
    };
    assert_eq!(first, "first");
    go.signal(WAIT);
    let end = thread.join().unwrap().expect("the worker ran");
    assert_eq!(end.code, Some(0));
    assert_eq!(*seen.lock().unwrap(), ["first", "second"]);
}

#[test]
fn a_job_stream_takes_none_of_the_three_one_shot_slots() {
    let scratch = Scratch::new();
    let pipes = Scratch::new();
    let held = Fifo::new(pipes.dir.path(), "held");
    let bridge = worker(
        &scratch,
        &format!(
            "if [ \"$1\" = hold ]; then printf x > '{}'; while [ ! -e \"$(dirname \"$0\")/release\" ]; do sleep 0.02; done; fi\necho '{{\"ok\":true}}'",
            held.path().display()
        ),
    );
    let holders: Vec<_> = (0..3)
        .map(|_| {
            let bridge = bridge.clone();
            std::thread::spawn(move || bridge.run_json(&args(&["hold"]), WAIT))
        })
        .collect();
    held.wait_for(3, WAIT);
    // Three one-shot calls hold the three slots; a job's worker still runs.
    let (lines, end) = lines_of(&bridge, &["update"]);
    assert_eq!(lines, ["{\"ok\":true}"]);
    assert_eq!(end.code, Some(0));
    fs::write(scratch.root.join("release"), "").unwrap();
    for holder in holders {
        assert_eq!(holder.join().unwrap().unwrap()["ok"], true);
    }
}

fn connect(bridge: &PythonBridge, scratch: &Scratch) {
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    let settings = Settings::default();
    bridge.connect(Links {
        secrets: Arc::new(store),
        log: LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock()),
        settings: Arc::new(move || settings.clone()),
        clock: fixed_clock(),
        block_remote_api: false,
    });
}

#[test]
fn a_key_the_worker_prints_is_hidden_in_its_lines_its_last_line_and_its_stderr() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "echo \"key is $ARBOR_OPENAI_API_KEY\"\necho \"stderr $ARBOR_OPENAI_API_KEY\" >&2\nexit 1",
    );
    connect(&bridge, &scratch);
    let (lines, end) = lines_of(&bridge, &["update", "--provider", "openai_api"]);
    assert_eq!(lines, ["key is ***"]);
    assert_eq!(end.last_line, "key is ***");
    assert_eq!(end.stderr.trim(), "stderr ***");
}

#[test]
fn a_key_is_hidden_and_a_url_is_left_alone_in_a_job_line() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "echo \"see https://user:secret@example.com/path with $ARBOR_OPENAI_API_KEY\"",
    );
    connect(&bridge, &scratch);
    let (lines, _) = lines_of(&bridge, &["update", "--provider", "openai_api"]);
    assert_eq!(lines, ["see https://user:secret@example.com/path with ***"]);
}

#[test]
fn a_job_stream_that_cannot_start_the_worker_is_an_error_without_the_key() {
    let scratch = Scratch::new();
    let bridge = PythonBridge::for_test(&scratch.root)
        .with_worker_command(
            scratch.dir.path().join(format!("{KEY}-missing")),
            Vec::new(),
        )
        .without_serve();
    connect(&bridge, &scratch);
    let error = bridge
        .run_job_stream(
            &args(&["update", "--provider", "openai_api"]),
            &|| false,
            &mut |_| {},
        )
        .unwrap_err();
    assert!(
        error.message.starts_with("failed to launch worker"),
        "{error}"
    );
    assert!(!error.message.contains(KEY), "{error}");
}

#[test]
fn a_stop_that_is_already_asked_for_starts_no_worker() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "echo run >> \"$(dirname \"$0\")/ran\"");
    let error = bridge
        .run_job_stream(&args(&["update"]), &|| true, &mut |_| {})
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(!scratch.root.join("ran").exists());
}

#[test]
fn a_stop_once_the_worker_runs_does_not_kill_it() {
    let scratch = Scratch::new();
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let go = Fifo::new(pipes.dir.path(), "go");
    let bridge = worker(
        &scratch,
        &format!(
            "printf x > '{}'\nread go < '{}' || true\necho finished",
            started.path().display(),
            go.path().display()
        ),
    );
    let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread = {
        let bridge = bridge.clone();
        let asked = asked.clone();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            let end = bridge.run_job_stream(
                &args(&["update"]),
                &|| asked.load(std::sync::atomic::Ordering::SeqCst),
                &mut |line| lines.push(line.to_string()),
            );
            (end, lines)
        })
    };
    started.wait(WAIT);
    asked.store(true, std::sync::atomic::Ordering::SeqCst);
    go.signal(WAIT);
    let (end, lines) = thread.join().unwrap();
    assert_eq!(end.expect("the worker ran to its end").code, Some(0));
    assert_eq!(lines, ["finished"]);
}

#[test]
fn only_the_bridges_own_shutdown_kills_a_job_worker() {
    let scratch = Scratch::new();
    let pipes = Scratch::new();
    let started = Fifo::new(pipes.dir.path(), "started");
    let bridge = worker(
        &scratch,
        &format!(
            "echo $$ > \"$(dirname \"$0\")/pid\"\nprintf x > '{}'\nsleep 60",
            started.path().display()
        ),
    );
    let thread = {
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            bridge.run_job_stream(&args(&["update"]), &|| false, &mut |_| {})
        })
    };
    started.wait(WAIT);
    let pid = pid_in(&scratch.root.join("pid")).expect("the worker wrote its id");
    bridge.shutdown();
    let error = thread.join().unwrap().unwrap_err();
    assert_eq!(error.message, "worker pool shut down");
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}
