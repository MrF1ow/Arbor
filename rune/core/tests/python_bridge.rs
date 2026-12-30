//! The bridge to the Python worker, run against stand-in workers: what it passes, how it ends a
//! call, and the texts it fails with.

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::events::WorkerEvent;
use arbor_core::process::CancelToken;
use arbor_core::python::{Links, PythonBridge, STOP_WAIT};
use arbor_core::{
    ApiError, ErrorKind, FixedClock, Level, LogWriter, MemorySecretStore, SecretStore, Settings,
};
use chrono::{TimeZone, Utc};
use common::standin::{flood_pid, pid_in, python, sh, until_written, wait_until_dead, FLOOD_BODY};
use common::{awkward, child_root, fixed_clock, run_in_child, Scratch};
use serde_json::{json, Value};

const PROMPT: Duration = Duration::from_secs(20);
/// How long the kernel may take to finish a child that was killed along with its worker. The
/// worker itself is waited for by `shutdown`, so it is gone the moment `shutdown` returns.
const CHILD_GONE: Duration = Duration::from_secs(5);
const KEY: &str = "sk-test-arbor-not-a-real-key";

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// A bridge whose worker is `body`, a Python script, in place of `uv run … arbor-worker`. Every
/// call is a one-shot process: the persistent `serve` worker has its own tests.
fn worker(scratch: &Scratch, body: &str) -> PythonBridge {
    let script = python(&scratch.root, "worker.py", body);
    PythonBridge::for_test(&scratch.root)
        .with_worker_command(script, Vec::new())
        .without_serve()
}

/// What a stand-in worker says about how it was started.
const REPORT: &str = r#"
import json, os, sys
print(json.dumps({"argv": sys.argv[1:], "env": dict(os.environ), "stdin": sys.stdin.read()}))
"#;

/// [`REPORT`], and whether the key the worker got is exactly [`KEY`].
fn report_with_key_check() -> String {
    format!(
        r#"
import json, os, sys
print(json.dumps({{"argv": sys.argv[1:], "env": dict(os.environ), "stdin": sys.stdin.read(),
                  "key_is_exact": os.environ.get("ARBOR_OPENAI_API_KEY") == "{KEY}"}}))
"#
    )
}

fn connect(
    bridge: &PythonBridge,
    scratch: &Scratch,
    store: Arc<dyn SecretStore>,
    settings: Settings,
    block_remote_api: bool,
) {
    let log = LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock());
    bridge.connect(Links {
        secrets: store,
        log,
        settings: Arc::new(move || settings.clone()),
        clock: fixed_clock(),
        block_remote_api,
    });
}

// --- v0.6.3's tests of one call, ported ------------------------------------------------------

#[test]
fn run_worker_json_parses_json_from_fake_worker() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, "print('{\"ok\":true}')");
    let value = bridge.run_json(&args(&["probe"]), PROMPT).expect("json");
    assert_eq!(value["ok"], true);
}

#[test]
fn run_worker_json_times_out_and_kills_slow_child() {
    let scratch = Scratch::new();
    // The pause before the pid is written is what a busy machine does to a worker: a deadline
    // shorter than it kills the worker before it wrote anything.
    let bridge = worker(
        &scratch,
        "import os\nimport time\ntime.sleep(1.2)\nopen(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'pid'), 'w').write(str(os.getpid()))\ntime.sleep(30)",
    );
    let recorded = scratch.root.join("pid");
    until_written(
        Duration::from_secs(1),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = std::fs::remove_file(&recorded);
            let start = Instant::now();
            let error = bridge.run_json(&args(&["probe"]), deadline).unwrap_err();
            assert_eq!(
                error.message,
                format!("worker timed out after {}s: probe", deadline.as_secs())
            );
            assert_eq!(error.kind, ErrorKind::Io);
            assert!(
                start.elapsed() < deadline + Duration::from_secs(10),
                "{:?}",
                start.elapsed()
            );
        },
    );
    let pid = pid_in(&recorded).unwrap();
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}

#[test]
fn run_worker_json_timeout_kills_grandchild_holding_pipes() {
    let scratch = Scratch::new();
    // The shell forks a grandchild that inherits stdout, then waits on it.
    let script = sh(
        &scratch.root,
        "grandchild-worker",
        "sleep 1.2\nsleep 30 &\necho $! > \"$(dirname \"$0\")/grandchild\"\nwait",
    );
    let bridge = PythonBridge::for_test(&scratch.root).with_worker_command(script, Vec::new());
    let recorded = scratch.root.join("grandchild");
    until_written(
        Duration::from_secs(1),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = std::fs::remove_file(&recorded);
            let start = Instant::now();
            let error = bridge.run_json(&args(&["probe"]), deadline).unwrap_err();
            assert_eq!(
                error.message,
                format!("worker timed out after {}s: probe", deadline.as_secs())
            );
            assert!(
                start.elapsed() < deadline + Duration::from_secs(10),
                "{:?}",
                start.elapsed()
            );
        },
    );
    let pid = pid_in(&recorded).unwrap();
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}

#[test]
fn run_worker_json_limits_concurrent_spawns() {
    let scratch = Scratch::new();
    // Each worker counts the workers running beside it, and keeps the highest count it saw.
    let bridge = worker(
        &scratch,
        r#"
import os, time
here = os.path.dirname(os.path.abspath(__file__))
running = os.path.join(here, "running")
os.makedirs(running, exist_ok=True)
mine = os.path.join(running, str(os.getpid()))
open(mine, "w").close()
seen = len(os.listdir(running))
with open(os.path.join(here, "counts"), "a") as f:
    f.write(f"{seen}\n")
time.sleep(0.4)
os.remove(mine)
print('{"ok":true}')
"#,
    );
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let bridge = bridge.clone();
            std::thread::spawn(move || bridge.run_json(&args(&["probe"]), PROMPT))
        })
        .collect();
    for handle in handles {
        handle.join().expect("thread").expect("worker");
    }
    let counts: Vec<usize> = common::read(&scratch.root.join("counts"))
        .lines()
        .map(|l| l.parse().unwrap())
        .collect();
    assert_eq!(counts.len(), 6);
    assert!(counts.iter().all(|c| *c <= 3), "{counts:?}");
    assert!(bridge.slot_counts().high_water <= 3);
    assert_eq!(bridge.slot_counts().active, 0);
}

/// A call that has to wait for one of the three slots is not cut short by the wait: its deadline
/// starts with its own process. The three that hold the slots take longer than the deadline of
/// the fourth, which would run out while it waited if the wait counted.
#[test]
fn the_wait_for_a_slot_is_not_part_of_a_calls_deadline() {
    let scratch = Scratch::new();
    let started = common::standin::Fifo::new(&scratch.root, "started");
    let bridge = worker(
        &scratch,
        &format!(
            r#"
import sys, time
if sys.argv[1] == "hold":
    open({fifo:?}, "w").write("x")
    time.sleep(1.5)
print('{{"ok":true}}')
"#,
            fifo = started.path().to_str().unwrap()
        ),
    );
    let holders: Vec<_> = (0..3)
        .map(|_| {
            let bridge = bridge.clone();
            std::thread::spawn(move || bridge.run_json(&args(&["hold"]), PROMPT))
        })
        .collect();
    started.wait_for(3, PROMPT);
    // All three slots are taken, for another 1.5 s; this call's own run takes a fraction of a
    // second, and its deadline is one.
    let value = bridge
        .run_json(&args(&["quick"]), Duration::from_secs(1))
        .expect("the wait for a slot is not counted");
    assert_eq!(value["ok"], true);
    for holder in holders {
        holder.join().unwrap().unwrap();
    }
    assert!(bridge.slot_counts().high_water <= 3);
}

// --- v0.6.3's texts for what can go wrong -----------------------------------------------------

#[test]
fn a_worker_that_prints_nothing_or_not_json_or_fails_fails_with_v063s_words() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        r#"
import sys
mode = sys.argv[1]
if mode == "text":
    print("this is not json")
elif mode == "silent":
    sys.stderr.write("some words")
elif mode == "crash":
    sys.stderr.write("Traceback: boom")
    sys.exit(255)
elif mode == "mixed":
    print('{"fine": 1}')
    print("trailing noise")
"#,
    );
    let text = bridge.run_json(&args(&["text"]), PROMPT).unwrap_err();
    assert_eq!(text.kind, ErrorKind::Io);
    assert!(text.message.starts_with("invalid worker json: "), "{text}");
    assert!(text.message.ends_with(": this is not json"), "{text}");
    let silent = bridge.run_json(&args(&["silent"]), PROMPT).unwrap_err();
    assert_eq!(
        silent.message,
        "worker produced no output (stderr: some words)"
    );
    let crash = bridge.run_json(&args(&["crash"]), PROMPT).unwrap_err();
    assert_eq!(
        crash.message,
        "worker failed to start (exit 255): Traceback: boom"
    );
    let mixed = bridge.run_json(&args(&["mixed"]), PROMPT).unwrap();
    assert_eq!(mixed["fine"], 1);
}

#[test]
fn a_long_stderr_is_cut_to_its_last_600_bytes_on_a_character_boundary() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "import sys\nsys.stderr.write('é' + 'x' * 2000 + 'END')\nsys.exit(9)",
    );
    let error = bridge.run_json(&args(&["probe"]), PROMPT).unwrap_err();
    let tail = error
        .message
        .strip_prefix("worker failed to start (exit 9): ")
        .unwrap();
    assert!(tail.len() <= 600 && tail.len() >= 598, "{}", tail.len());
    assert!(tail.ends_with("xxxEND"));
}

#[test]
fn a_missing_worker_program_fails_with_the_systems_error() {
    let scratch = Scratch::new();
    let bridge = PythonBridge::for_test(&scratch.root)
        .with_worker_command(scratch.root.join("no-such-worker"), Vec::new());
    let error = bridge.run_json(&args(&["probe"]), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("failed to launch worker: "),
        "{error}"
    );
    assert!(
        error.message.contains("No such file or directory"),
        "{error}"
    );
}

// --- what a call is given -----------------------------------------------------------------------

/// Every awkward value is one sub-argument and arrives as it was; a NUL byte is an error, never a
/// panic.
#[test]
fn awkward_sub_arguments_reach_the_worker_unchanged_and_a_nul_byte_is_invalid() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    let mut values = awkward::all();
    values.extend(awkward::NUMBERS.iter().map(|n| n.to_string()));
    for value in values {
        let sub = vec!["probe".to_string(), "--thing".to_string(), value.clone()];
        let result = bridge.run_json(&sub, PROMPT);
        if awkward::has_nul(&value) {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Invalid, "{value:?}");
            continue;
        }
        let seen = result.unwrap_or_else(|e| panic!("{value:?}: {e}"));
        assert_eq!(
            seen["argv"],
            json!(["probe", "--thing", value]),
            "{value:?}"
        );
    }
}

#[test]
fn the_worker_gets_the_clock_of_the_bridge_as_now_where_it_takes_one_and_a_given_one_stays() {
    let scratch = Scratch::new();
    let fixed = Arc::new(FixedClock(
        Utc.with_ymd_and_hms(2031, 2, 3, 4, 5, 6).unwrap(),
    ));
    let bridge = worker(&scratch, REPORT).with_clock(fixed);
    let seen = bridge
        .run_json(&args(&["study-today", "--root", "/r"]), PROMPT)
        .unwrap();
    assert_eq!(
        seen["argv"],
        json!([
            "study-today",
            "--root",
            "/r",
            "--now",
            "2031-02-03T04:05:06Z"
        ])
    );
    let seen = bridge
        .run_json(
            &args(&[
                "study-today",
                "--root",
                "/r",
                "--now",
                "2020-01-01T00:00:00Z",
            ]),
            PROMPT,
        )
        .unwrap();
    assert_eq!(
        seen["argv"],
        json!([
            "study-today",
            "--root",
            "/r",
            "--now",
            "2020-01-01T00:00:00Z"
        ])
    );
    let seen = bridge.run_json(&args(&["check-auth"]), PROMPT).unwrap();
    assert_eq!(seen["argv"], json!(["check-auth"]));
}

/// Once the bridge is connected its clock is the app's, over the one it was built with.
#[test]
fn a_connected_bridge_takes_its_time_from_the_app() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    connect(
        &bridge,
        &scratch,
        Arc::new(MemorySecretStore::new()),
        Settings::default(),
        true,
    );
    let seen = bridge
        .run_json(&args(&["study-today", "--root", "/r"]), PROMPT)
        .unwrap();
    assert_eq!(
        seen["argv"],
        json!([
            "study-today",
            "--root",
            "/r",
            "--now",
            "2026-12-23T10:11:12Z"
        ])
    );
}

#[test]
fn stdin_is_dev_null_unless_the_call_gives_the_worker_something_to_read() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    let none = bridge.run_json(&args(&["usage"]), PROMPT).unwrap();
    assert_eq!(none["stdin"], "");
    let some = bridge
        .run_json_with_stdin(&args(&["usage"]), "{\"provider\":\"codex\"}", PROMPT)
        .unwrap();
    assert_eq!(some["stdin"], "{\"provider\":\"codex\"}");
}

// --- keys (no key reaches a child but the worker's three, and never in the arguments) -----------

fn names(seen: &Value) -> BTreeSet<String> {
    seen["env"].as_object().unwrap().keys().cloned().collect()
}

#[test]
fn a_bridge_that_is_not_connected_passes_no_key_and_no_address() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    for sub in [
        args(&["list-models", "--provider", "openai_api"]),
        args(&["list-providers"]),
        args(&["chat"]),
    ] {
        let seen = bridge.run_json(&sub, PROMPT).unwrap();
        let env = names(&seen);
        for name in [
            "ARBOR_OPENAI_API_KEY",
            "ARBOR_ANTHROPIC_API_KEY",
            "ARBOR_ALLOW_REMOTE_API",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ARBOR_OLLAMA_BASE_URL",
        ] {
            assert!(!env.contains(name), "{sub:?} got {name}");
        }
    }
}

#[test]
fn openai_env_pair_uses_memory_store_and_not_argv() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, &report_with_key_check());
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    connect(
        &bridge,
        &scratch,
        Arc::new(store),
        Settings::default(),
        false,
    );
    let seen = bridge
        .run_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
        .unwrap();
    // The worker got the key exactly as it is kept; the answer, which the call hides keys in,
    // has it as `***`.
    assert_eq!(seen["key_is_exact"], true);
    assert_eq!(seen["env"]["ARBOR_OPENAI_API_KEY"], "***");
    assert_eq!(seen["env"]["ARBOR_ALLOW_REMOTE_API"], "1");
    // The key is in the environment of this call only, and in no argument.
    for arg in seen["argv"].as_array().unwrap() {
        assert!(!arg.as_str().unwrap().contains(KEY));
    }
    assert!(!seen["stdin"].as_str().unwrap().contains(KEY));
    // A command for another provider is given neither.
    let other = bridge
        .run_json(&args(&["list-models", "--provider", "codex"]), PROMPT)
        .unwrap();
    let env = names(&other);
    assert!(!env.contains("ARBOR_OPENAI_API_KEY"));
    assert!(!env.contains("ARBOR_ALLOW_REMOTE_API"));
}

#[test]
fn with_remote_apis_blocked_no_key_is_read_or_passed() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    store.set("anthropic_api", KEY).unwrap();
    connect(
        &bridge,
        &scratch,
        Arc::new(store),
        Settings::default(),
        true,
    );
    for sub in [
        args(&["list-models", "--provider", "openai_api"]),
        args(&["chat", "--provider", "anthropic_api"]),
        args(&["list-providers"]),
    ] {
        let seen = bridge.run_json(&sub, PROMPT).unwrap();
        let env = names(&seen);
        assert!(!env.contains("ARBOR_OPENAI_API_KEY"), "{sub:?}");
        assert!(!env.contains("ARBOR_ANTHROPIC_API_KEY"), "{sub:?}");
        assert!(!env.contains("ARBOR_ALLOW_REMOTE_API"), "{sub:?}");
        assert!(!seen.to_string().contains(KEY));
    }
}

#[test]
fn the_settings_addresses_reach_the_worker_for_the_providers_that_have_one() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    let settings = Settings {
        ollama_base_url: Some("http://127.0.0.1:9".to_string()),
        lmstudio_base_url: Some("http://127.0.0.1:10/v1".to_string()),
        ..Settings::default()
    };
    connect(
        &bridge,
        &scratch,
        Arc::new(MemorySecretStore::new()),
        settings,
        true,
    );
    let seen = bridge.run_json(&args(&["list-providers"]), PROMPT).unwrap();
    assert_eq!(seen["env"]["ARBOR_OLLAMA_BASE_URL"], "http://127.0.0.1:9");
    assert_eq!(
        seen["env"]["ARBOR_LMSTUDIO_BASE_URL"],
        "http://127.0.0.1:10/v1"
    );
}

#[test]
fn a_key_the_worker_echoes_in_an_error_is_hidden_in_the_error_text() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "import os, sys\nsys.stderr.write('auth failed for ' + os.environ['ARBOR_OPENAI_API_KEY'] + ' sorry')\nsys.exit(3)",
    );
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    connect(
        &bridge,
        &scratch,
        Arc::new(store),
        Settings::default(),
        false,
    );
    let error = bridge
        .run_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
        .unwrap_err();
    assert!(!error.message.contains(KEY), "{error}");
    assert_eq!(
        error.message,
        "worker failed to start (exit 3): auth failed for *** sorry"
    );
}

#[test]
fn a_refused_keychain_read_is_reported_by_the_call_and_no_key_is_passed() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, REPORT);
    let store = MemorySecretStore::new();
    store.set("openai_api", KEY).unwrap();
    store.deny(true);
    connect(
        &bridge,
        &scratch,
        Arc::new(store),
        Settings::default(),
        false,
    );
    let call = bridge.call_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT);
    assert_eq!(call.denied, ["openai_api"]);
    let seen = call.result.unwrap();
    assert!(!names(&seen).contains("ARBOR_OPENAI_API_KEY"));
    let fine = bridge.call_json(&args(&["list-models", "--provider", "codex"]), PROMPT);
    assert!(fine.denied.is_empty());
}

// --- streams ----------------------------------------------------------------------------------

const STREAM: &str = r#"
import sys
sys.stdout.write('{"type":"planned","total":2}\n')
sys.stdout.write('not json\n')
sys.stdout.write('{"type":"mystery","x":1}\n')
sys.stdout.write('{"type":"run_done","processed":2,"failed":0,"skipped":0}\n')
sys.stdout.flush()
"#;

#[test]
fn a_stream_gives_each_line_raw_and_as_an_event_and_returns_the_last_json_line() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, STREAM);
    let lines: Mutex<Vec<(String, WorkerEvent)>> = Mutex::new(Vec::new());
    let call = bridge.run_stream_lines(
        &args(&["update"]),
        None,
        &CancelToken::new(),
        &mut |raw, event| lines.lock().unwrap().push((raw.to_string(), event)),
    );
    let last = call.result.unwrap();
    assert_eq!(last["type"], "run_done");
    let lines = lines.into_inner().unwrap();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].0, r#"{"type":"planned","total":2}"#);
    assert!(matches!(
        lines[0].1,
        WorkerEvent::Planned { total: Some(2), .. }
    ));
    assert_eq!(lines[1].0, "not json");
    assert!(matches!(lines[1].1, WorkerEvent::Other(_)));
    assert!(matches!(lines[2].1, WorkerEvent::Other(_)));
    assert_eq!(lines[2].0, r#"{"type":"mystery","x":1}"#);
    assert!(matches!(lines[3].1, WorkerEvent::RunDone { .. }));
}

#[test]
fn run_stream_has_the_shape_of_the_interface_and_the_same_result() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, STREAM);
    let count = AtomicUsize::new(0);
    let value = bridge
        .run_stream(&args(&["update"]), &|_event| {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
    assert_eq!(value["processed"], 2);
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

#[test]
fn a_stream_that_prints_no_json_fails_like_a_call_does() {
    let scratch = Scratch::new();
    let bridge = worker(
        &scratch,
        "import sys\nsys.stderr.write('cannot start')\nsys.exit(4)",
    );
    let error = bridge.run_stream(&args(&["update"]), &|_| {}).unwrap_err();
    assert_eq!(
        error.message,
        "worker failed to start (exit 4): cannot start"
    );
}

#[test]
fn a_stream_can_be_stopped_and_its_whole_group_dies() {
    let scratch = Scratch::new();
    let started = common::standin::Fifo::new(&scratch.root, "started");
    let bridge = worker(
        &scratch,
        &format!(
            "import os, subprocess, sys, time\nchild = subprocess.Popen(['sleep', '30'])\nopen(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'child'), 'w').write(str(child.pid))\nprint('{{\"type\":\"planned\",\"total\":1}}', flush=True)\nopen({fifo:?}, 'w').write('x')\ntime.sleep(30)",
            fifo = started.path().to_str().unwrap()
        ),
    );
    let token = CancelToken::new();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let thread = {
        let bridge = bridge.clone();
        let token = token.clone();
        let lines = Arc::clone(&lines);
        std::thread::spawn(move || {
            bridge.run_stream_lines(&args(&["update"]), None, &token, &mut |raw, _| {
                lines.lock().unwrap().push(raw.to_string())
            })
        })
    };
    started.wait(PROMPT);
    // The worker wrote its line before it said so, but the call may not have read it yet, and a
    // cancel passes no line on.
    let begun = Instant::now();
    while lines.lock().unwrap().is_empty() {
        assert!(begun.elapsed() < PROMPT, "the line was never passed");
        std::thread::sleep(Duration::from_millis(1));
    }
    token.cancel();
    let call = thread.join().unwrap();
    let error = call.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(*lines.lock().unwrap(), [r#"{"type":"planned","total":1}"#]);
    let child: u32 = common::read(&scratch.root.join("child"))
        .trim()
        .parse()
        .unwrap();
    assert!(wait_until_dead(child, Duration::from_secs(10)));
}

// --- a worker that prints too much -------------------------------------------------------------

#[test]
fn a_worker_that_prints_past_the_limit_is_killed_and_the_error_names_the_command() {
    let scratch = Scratch::new();
    let bridge = worker(&scratch, FLOOD_BODY).with_output_limit(1024 * 1024);
    let start = Instant::now();
    let error = bridge
        .run_json(&args(&["library-show", "--root", "/r"]), PROMPT)
        .unwrap_err();
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "worker printed more than 1 MiB of output: library-show"
    );
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

/// A stream is as long as the worker likes, as long as each line ends; a line that grows past
/// the limit without an end is what is refused, and the lines before it were passed.
#[test]
fn a_stream_may_be_long_but_a_line_without_an_end_past_the_limit_is_refused() {
    let scratch = Scratch::new();
    let many = worker(
        &scratch,
        "import sys\nfor n in range(30000):\n    print('{\"type\":\"planned\",\"total\":%d}' % n)\nprint('{\"ok\":true}')",
    )
    .with_output_limit(1024);
    let count = AtomicUsize::new(0);
    let value = many
        .run_stream(&args(&["update"]), &|_| {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(count.load(Ordering::SeqCst), 30001);

    let endless = worker(
        &scratch,
        &format!(
            "import sys\nprint('{{\"type\":\"planned\",\"total\":1}}', flush=True)\n{}",
            FLOOD_BODY
        ),
    )
    .with_output_limit(1024 * 1024);
    let lines = Mutex::new(Vec::<String>::new());
    let start = Instant::now();
    let call = endless.run_stream_lines(
        &args(&["update", "--root", "/r"]),
        None,
        &CancelToken::new(),
        &mut |raw, _| lines.lock().unwrap().push(raw.to_string()),
    );
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    let error = call.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "worker printed a line of more than 1 MiB without ending it: update"
    );
    assert_eq!(*lines.lock().unwrap(), [r#"{"type":"planned","total":1}"#]);
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

// --- quitting ---------------------------------------------------------------------------------

#[test]
fn after_shutdown_calls_are_refused_as_busy_and_a_running_call_is_killed() {
    let scratch = Scratch::new();
    let started = common::standin::Fifo::new(&scratch.root, "started");
    let bridge = worker(
        &scratch,
        &format!(
            "import time\nopen({fifo:?}, 'w').write('x')\ntime.sleep(60)",
            fifo = started.path().to_str().unwrap()
        ),
    );
    let thread = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&args(&["probe"]), Duration::from_secs(300)))
    };
    started.wait(PROMPT);
    let begun = Instant::now();
    bridge.shutdown();
    let error: ApiError = thread.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert!(begun.elapsed() < Duration::from_secs(10));
    let later = bridge.run_json(&args(&["probe"]), PROMPT).unwrap_err();
    assert_eq!(later.kind, ErrorKind::Busy);
    assert_eq!(later.message, "worker pool shut down");
}

/// The app exits right after `shutdown`, so nothing would stop a worker that is still there when
/// it returns, and a worker may be writing to a library. Each kind of call runs alone: beside
/// another, the wait for that one could hide that nothing waits for this one.
#[test]
fn when_shutdown_returns_a_running_worker_and_its_children_are_gone() {
    for (round, streamed) in [false, true].into_iter().cycle().take(10).enumerate() {
        let scratch = Scratch::new();
        let started = common::standin::Fifo::new(&scratch.root, "started");
        let script = sh(
            &scratch.root,
            "worker",
            &format!(
                "here=\"$(dirname \"$0\")\"\nsleep 60 &\necho $! > \"$here/child\"\necho $$ > \"$here/pid\"\nprintf x > '{}'\nwait",
                started.path().display()
            ),
        );
        let bridge = PythonBridge::for_test(&scratch.root)
            .with_worker_command(script, Vec::new())
            .without_serve();
        let call = {
            let bridge = bridge.clone();
            std::thread::spawn(move || {
                if streamed {
                    bridge.run_stream(&args(&["probe"]), &|_| {})
                } else {
                    bridge.run_json(&args(&["probe"]), Duration::from_secs(300))
                }
            })
        };
        started.wait(PROMPT);
        let [worker, child] =
            ["pid", "child"].map(|name| pid_in(&scratch.root.join(name)).expect("a pid"));
        bridge.shutdown();
        let left = [
            !wait_until_dead(worker, Duration::ZERO),
            !wait_until_dead(child, CHILD_GONE),
        ];
        assert_eq!(
            left,
            [false, false],
            "round {round}, streamed {streamed}: the worker or its child was left"
        );
        assert_eq!(call.join().unwrap().unwrap_err().kind, ErrorKind::Busy);
    }
}

/// A caller busy with a line it was given holds its call open, and `shutdown` waits for it only
/// up to its limit. The same when that caller is the one that quits.
#[test]
fn shutdown_does_not_wait_past_its_limit_for_a_caller_that_is_busy_with_a_line() {
    let scratch = Scratch::new();
    let script = sh(&scratch.root, "worker", "echo '{\"n\":1}'\nsleep 60");
    let bridge = PythonBridge::for_test(&scratch.root)
        .with_worker_command(script, Vec::new())
        .without_serve();
    let took = Mutex::new(None);
    let error = bridge
        .run_stream(&args(&["probe"]), &|_| {
            let begun = Instant::now();
            bridge.shutdown();
            *took.lock().unwrap() = Some(begun.elapsed());
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    let took = took.into_inner().unwrap().expect("the line came");
    assert!(
        took >= STOP_WAIT && took < STOP_WAIT + Duration::from_secs(1),
        "{took:?}"
    );
}

// --- a bridge made for a test keeps to its home, whatever is called after it --------------------

/// Says which folders a stand-in worker was given.
const FOLDERS: &str = "printf '{\"home\":\"%s\",\"path\":\"%s\"}' \"$HOME\" \"$PATH\"";

/// In a child whose `SHELL` is a recording stand-in (so asking the login shell is seen): builds a
/// bridge for a test in each way a test might, runs a stand-in worker through it, and writes down
/// the folders that worker was given.
#[test]
fn scenario_what_a_test_bridge_gives_its_worker() {
    let Some(root) = child_root() else { return };
    let first = root.join("home-first");
    let second = root.join("home-second");
    let other = root.join("home-other");
    let worker = sh(&root, "folders", FOLDERS);
    let test = |home: &std::path::Path| PythonBridge::for_test(home);
    let o = other.to_str().unwrap().to_string();
    let ways: Vec<(&str, PythonBridge)> = vec![
        ("plain", test(&first)),
        ("with_home", test(&first).with_home(second.clone())),
        (
            "variable_then_home",
            test(&first).with_env("HOME", &o).with_home(second.clone()),
        ),
        (
            "home_then_variable",
            test(&first).with_home(second.clone()).with_env("HOME", &o),
        ),
        ("variable_only", test(&first).with_env("HOME", &o)),
        (
            "variable_twice",
            test(&first).with_env("HOME", &o).with_env("HOME", "/"),
        ),
    ];
    let mut seen = serde_json::Map::new();
    for (name, bridge) in ways {
        let bridge = bridge
            .with_worker_command(&worker, Vec::new())
            .without_serve();
        let value = bridge.run_json(&args(&["probe"]), PROMPT).expect(name);
        let mut value = value;
        value["test_home"] = json!(bridge.test_home().map(|h| h.display().to_string()));
        seen.insert(name.to_string(), value);
    }
    std::fs::write(root.join("seen.json"), Value::Object(seen).to_string()).unwrap();
}

#[test]
fn a_test_bridge_never_asks_the_login_shell_and_its_home_wins_over_every_later_call() {
    let scratch = Scratch::new();
    let recorder = sh(
        &scratch.root,
        "recording-shell",
        "echo asked >> \"$(dirname \"$0\")/asked\"\nexit 1",
    );
    let out = run_in_child(
        "scenario_what_a_test_bridge_gives_its_worker",
        &scratch,
        &[("SHELL", recorder.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !scratch.root.join("asked").exists(),
        "a bridge made for a test ran the login shell"
    );
    let seen: Value = serde_json::from_str(&common::read(&scratch.root.join("seen.json"))).unwrap();
    let first = scratch.root.join("home-first").display().to_string();
    let second = scratch.root.join("home-second").display().to_string();
    // The home a bridge was last given, whatever else came after.
    let expected = [
        ("plain", &first),
        ("with_home", &second),
        ("variable_then_home", &second),
        ("home_then_variable", &second),
        ("variable_only", &first),
        ("variable_twice", &first),
    ];
    for (name, home) in expected {
        let one = &seen[name];
        assert_eq!(one["home"], json!(home), "{name}: HOME");
        assert_eq!(one["test_home"], json!(home), "{name}: test_home()");
        let path = one["path"].as_str().unwrap();
        assert!(
            path.starts_with(&format!("{home}/.local/bin:")),
            "{name}: {path}"
        );
    }
}
