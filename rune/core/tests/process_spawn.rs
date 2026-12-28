//! What every child process Core starts gets, and how a call that waits for one ends.

mod common;

use std::cell::Cell;
use std::fs;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::process::env::{is_withheld, AGENT_ENV_VARS, KEY_ENV_VARS};
use arbor_core::process::{
    run, CancelToken, Command, End, RunOptions, SpawnError, DRAIN_GRACE, OUTPUT_LIMIT, STDERR_KEEP,
};
use common::standin::{
    is_reaped, pid_exists, pid_in, python, sh, until_written, wait_until_dead, write_exec, Starts,
};
use common::{awkward, child_root, run_in_child, Scratch};

/// A generous bound for calls that must not wait for their child's own long sleep.
const PROMPT: Duration = Duration::from_secs(10);

const SHOW_CHILD: &str = r#"
import json, os, stat, sys
def tty_opens():
    try:
        os.close(os.open('/dev/tty', os.O_RDWR))
        return True
    except OSError:
        return False
st = os.fstat(0)
print(json.dumps({
    "pid": os.getpid(), "sid": os.getsid(0), "pgid": os.getpgid(0),
    "tty": tty_opens(),
    "stdin_is_dev_null": stat.S_ISCHR(st.st_mode) and st.st_rdev == os.stat('/dev/null').st_rdev,
    "stdin_bytes": len(sys.stdin.buffer.read()),
    "env": sorted(os.environ),
}))
"#;

fn getsid() -> i64 {
    // SAFETY: `getsid(0)` only reads the caller's session id.
    i64::from(unsafe { libc::getsid(0) })
}

/// The key variables no child gets from the shell the app was started in, spelled out here and
/// not read from the crate, so a name dropped from its list is a failure. `XAI_API_KEY` is Grok's
/// API key, which the Python worker reads.
const KEY_NAMES: [&str; 7] = [
    "ARBOR_OPENAI_API_KEY",
    "ARBOR_ANTHROPIC_API_KEY",
    "ARBOR_ALLOW_REMOTE_API",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "XAI_API_KEY",
    "ARBOR_LMSTUDIO_API_KEY",
];

/// How a user signs the providers' own tools in. v0.6.3 passes them, so they stay.
const SIGN_IN_NAMES: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "GROK_AUTH",
];

/// The variables the scenario below starts with, as a parent would have them after being started
/// from a Claude Code terminal with keys in its shell and the providers' tools signed in.
fn polluted_env() -> Vec<(&'static str, &'static str)> {
    AGENT_ENV_VARS
        .iter()
        .chain(KEY_NAMES.iter())
        .chain(SIGN_IN_NAMES.iter())
        .map(|name| (*name, "leaked"))
        .collect()
}

/// In a child of this test binary that has all of [`polluted_env`]: starts a stand-in program
/// through the spawner and keeps what it saw.
#[test]
fn scenario_what_a_child_sees() {
    let Some(root) = child_root() else { return };
    for name in AGENT_ENV_VARS
        .iter()
        .chain(KEY_NAMES.iter())
        .chain(SIGN_IN_NAMES.iter())
    {
        assert!(std::env::var_os(name).is_some(), "{name} is set here");
    }
    let script = python(&root, "show.py", SHOW_CHILD);
    let finished = run(Command::new(&script), RunOptions::new().deadline(PROMPT)).unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    fs::write(root.join("seen.json"), &finished.stdout).unwrap();
    fs::write(root.join("our-sid"), getsid().to_string()).unwrap();
}

#[test]
fn every_child_starts_in_a_new_session_without_a_terminal_with_stdin_from_dev_null_and_none_of_the_scrubbed_variables(
) {
    let scratch = Scratch::new();
    let out = run_in_child("scenario_what_a_child_sees", &scratch, &polluted_env());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen: serde_json::Value =
        serde_json::from_str(&common::read(&scratch.root.join("seen.json"))).unwrap();
    let our_sid: i64 = common::read(&scratch.root.join("our-sid")).parse().unwrap();

    let pid = seen["pid"].as_i64().unwrap();
    assert_eq!(seen["sid"].as_i64().unwrap(), pid, "leads its own session");
    assert_ne!(seen["sid"].as_i64().unwrap(), our_sid, "not our session");
    assert_eq!(seen["pgid"].as_i64().unwrap(), pid, "leads its own group");
    assert_eq!(seen["tty"], false, "no controlling terminal");
    assert_eq!(seen["stdin_is_dev_null"], true);
    assert_eq!(seen["stdin_bytes"], 0);
    let names: Vec<&str> = seen["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    for name in AGENT_ENV_VARS.iter().chain(KEY_NAMES.iter()) {
        assert!(!names.contains(name), "{name} reached the child");
    }
    // What a user signs the providers' own tools in with is not a key of ours: it goes through.
    for name in SIGN_IN_NAMES {
        assert!(names.contains(&name), "{name} was taken from the child");
    }
    assert!(names.contains(&"PATH"));
    scratch.assert_decoy_empty();
}

/// The list the spawner takes out of every child, and the three names it leaves on purpose.
#[test]
fn the_key_variables_taken_from_every_child_are_these_seven_and_the_sign_in_variables_are_not() {
    assert_eq!(KEY_ENV_VARS[..], KEY_NAMES[..]);
    for name in KEY_NAMES {
        assert!(is_withheld(name), "{name}");
    }
    for name in SIGN_IN_NAMES {
        assert!(!is_withheld(name), "{name}");
        assert!(!KEY_ENV_VARS.contains(&name) && !AGENT_ENV_VARS.contains(&name));
        // A caller may give one to a child by name, as it may any other ordinary variable.
        let finished = run(
            Command::new("true").env(name, "x"),
            RunOptions::new().deadline(PROMPT),
        )
        .unwrap();
        assert!(
            matches!(finished.end, End::Exited(s) if s.success()),
            "{name}"
        );
    }
}

#[test]
fn the_fourteen_claude_code_variables_are_v063s_list_in_its_order() {
    assert_eq!(
        AGENT_ENV_VARS,
        [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SSE_PORT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_CHILD_NOTES_DIR",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_SESSION_ATTENDED",
            "CLAUDE_CODE_EXECPATH",
            "CLAUDE_EFFORT",
            "CLAUDE_PID",
            "CLAUDE_AGENT_SDK_VERSION",
            "AI_AGENT",
        ]
    );
}

/// A caller can't put a withheld variable on a child by name, whatever its value.
#[test]
fn a_withheld_variable_cannot_be_set_by_name() {
    for name in AGENT_ENV_VARS.iter().chain(KEY_ENV_VARS.iter()) {
        for value in ["", "1", "sk-live-secret"] {
            let result = run(
                Command::new("true").env(name, value),
                RunOptions::new().deadline(PROMPT),
            );
            assert!(
                matches!(result, Err(SpawnError::Refused(_))),
                "{name}={value:?}"
            );
        }
    }
}

/// What `{:?}` of a command, of what a call gave back, says: where it goes and how big its input
/// is, never a value a variable holds, the bytes it was given, or what the child printed.
#[test]
fn the_debug_text_of_a_command_and_of_what_a_call_gives_back_shows_no_value() {
    let command = Command::new("printf")
        .arg("--flag")
        .arg("%s")
        .current_dir("/some/folder")
        .env("NAME_OF_A_VARIABLE", "value-of-a-variable-7f3a")
        .path("/a/path/of/programs")
        .stdin_bytes("the-prompt-text-9c1d");
    let shown = format!("{command:?}");
    for kept in [
        "printf",
        "--flag",
        "/some/folder",
        "NAME_OF_A_VARIABLE",
        "20 bytes",
    ] {
        assert!(shown.contains(kept), "{kept} is missing: {shown}");
    }
    for hidden in ["value-of-a-variable-7f3a", "the-prompt-text-9c1d"] {
        assert!(!shown.contains(hidden), "{hidden} is shown: {shown}");
    }
    let refused = Command::new("true").env("OPENAI_API_KEY", "sk-never-shown-1b2c");
    assert!(!format!("{refused:?}").contains("sk-never-shown-1b2c"));

    let finished = run(
        Command::new("sh").args(["-c", "echo out-text-5e6f; echo err-text-8a9b >&2"]),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    assert_eq!(finished.stdout, b"out-text-5e6f\n");
    let shown = format!("{finished:?}");
    for hidden in ["out-text-5e6f", "err-text-8a9b"] {
        assert!(!shown.contains(hidden), "{hidden} is shown: {shown}");
    }
    assert!(shown.contains("14"), "{shown}");
}

#[test]
fn a_command_shows_its_program_and_arguments_as_given() {
    let command = Command::new("git").arg("push").arg("origin");
    assert_eq!(command.display(), "git push origin");
}

/// Every awkward value reaches a child, as an argument and as a variable, exactly as given and
/// through no shell; one with a NUL byte is refused, never a panic.
#[test]
fn awkward_arguments_and_variables_reach_a_child_unchanged_and_a_nul_byte_is_refused() {
    let scratch = Scratch::new();
    let echo = python(
        &scratch.root,
        "echo.py",
        "import json, os, sys\nprint(json.dumps({'argv': sys.argv[1:], 'env': os.environ.get('ARBOR_TEST_VALUE')}))",
    );
    for value in awkward::all() {
        let command = Command::new(&echo)
            .arg(&value)
            .arg("--flag")
            .env("ARBOR_TEST_VALUE", &value);
        let result = run(command, RunOptions::new().deadline(PROMPT));
        if awkward::has_nul(&value) {
            assert!(
                matches!(result, Err(SpawnError::Refused(_))),
                "{value:?}: {result:?}"
            );
            continue;
        }
        let finished = result.unwrap_or_else(|e| panic!("{value:?}: {e}"));
        let seen: serde_json::Value = serde_json::from_slice(&finished.stdout).unwrap();
        assert_eq!(seen["argv"][0], value.as_str(), "argument {value:?}");
        assert_eq!(seen["argv"][1], "--flag");
        assert_eq!(seen["env"], value.as_str(), "variable {value:?}");
    }
}

#[test]
fn a_program_that_is_missing_fails_with_the_systems_error() {
    let scratch = Scratch::new();
    let missing = scratch.root.join("no-such-program");
    let error = run(Command::new(&missing), RunOptions::new()).unwrap_err();
    match error {
        SpawnError::Start(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_child_that_prints_more_than_a_pipe_holds_on_both_pipes_at_once_is_drained() {
    let scratch = Scratch::new();
    // Alternates 64 KiB to each pipe for 3 MiB each: neither can be left undrained.
    let noisy = python(
        &scratch.root,
        "noisy.py",
        "import sys\nchunk = 'x' * 65535 + '\\n'\nfor _ in range(48):\n    sys.stdout.write(chunk); sys.stdout.flush()\n    sys.stderr.write(chunk); sys.stderr.flush()\nsys.stdout.write('end')",
    );
    let start = Instant::now();
    let finished = run(Command::new(&noisy), RunOptions::new().deadline(PROMPT)).unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    assert_eq!(finished.stdout.len(), 48 * 65536 + 3);
    assert!(finished.stdout.ends_with(b"end"));
    // Only the last of a very long standard error is kept.
    assert_eq!(finished.stderr.len(), STDERR_KEEP);
    assert!(finished.stderr.ends_with(b"x\n"));
    assert!(start.elapsed() < PROMPT);
}

#[test]
fn a_child_that_writes_only_to_stderr_ends_with_its_exit_code_and_its_stderr() {
    let scratch = Scratch::new();
    let quiet = sh(&scratch.root, "quiet.sh", "echo broken >&2\nexit 3");
    let finished = run(Command::new(&quiet), RunOptions::new().deadline(PROMPT)).unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.code() == Some(3)));
    assert!(finished.stdout.is_empty());
    assert_eq!(finished.stderr, b"broken\n");
}

#[test]
fn a_child_that_closes_stdout_and_goes_on_running_is_not_taken_for_finished() {
    let scratch = Scratch::new();
    // After closing stdout it still works for a moment, then says so on stderr and exits 5.
    let sneaky = python(
        &scratch.root,
        "sneaky.py",
        "import os, sys, time\nprint('first', flush=True)\nos.close(1)\ntime.sleep(0.4)\nsys.stderr.write('still here')\nsys.exit(5)",
    );
    let finished = run(Command::new(&sneaky), RunOptions::new().deadline(PROMPT)).unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.code() == Some(5)));
    assert_eq!(finished.stdout, b"first\n");
    assert_eq!(finished.stderr, b"still here");
}

#[test]
fn a_child_that_exits_before_reading_its_stdin_keeps_its_own_error_text_and_does_not_hurt_us() {
    let scratch = Scratch::new();
    let early = sh(&scratch.root, "early.sh", "echo 'no thanks' >&2\nexit 7");
    // Far more than a pipe holds, so the write is still going when the child is gone.
    let input = vec![b'z'; 4 * 1024 * 1024];
    let finished = run(
        Command::new(&early).stdin_bytes(input),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.code() == Some(7)));
    assert_eq!(finished.stderr, b"no thanks\n");
}

#[test]
fn bytes_given_as_stdin_arrive_whole_while_the_child_answers_on_stdout() {
    let input: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let finished = run(
        Command::new("cat").stdin_bytes(input.clone()),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    assert_eq!(finished.stdout, input);
}

#[test]
fn a_deadline_kills_a_slow_child_and_the_call_returns_at_once() {
    let scratch = Scratch::new();
    let slow = sh(
        &scratch.root,
        "slow.sh",
        "sleep 1\necho $$ > pid-file\nexec sleep 30",
    );
    let recorded = scratch.root.join("pid-file");
    let finished = until_written(
        Duration::from_millis(300),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = fs::remove_file(&recorded);
            let start = Instant::now();
            let finished = run(
                Command::new(&slow).current_dir(&scratch.root),
                RunOptions::new().deadline(deadline),
            )
            .unwrap();
            assert_eq!(finished.end, End::Deadline);
            assert!(start.elapsed() < PROMPT + deadline, "{:?}", start.elapsed());
            finished
        },
    );
    let pid = pid_in(&recorded).unwrap();
    assert_eq!(Some(pid), finished.pid);
    assert!(is_reaped(pid), "the killed child was waited for");
    assert!(!pid_exists(pid));
}

/// v0.6.3's `run_worker_json_timeout_kills_grandchild_holding_pipes`: a shell starts a
/// grandchild that holds both pipes and waits for it. The deadline kills the group, so neither
/// the call nor the grandchild outlives it.
#[test]
fn a_deadline_kills_a_grandchild_that_holds_the_pipes_open() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "grandchild.sh",
        "sleep 1\nsleep 30 &\necho $! > grandchild-pid\nwait",
    );
    let recorded = scratch.root.join("grandchild-pid");
    until_written(
        Duration::from_millis(300),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = fs::remove_file(&recorded);
            let start = Instant::now();
            let finished = run(
                Command::new(&script).current_dir(&scratch.root),
                RunOptions::new().deadline(deadline),
            )
            .unwrap();
            assert_eq!(finished.end, End::Deadline);
            assert!(start.elapsed() < PROMPT + deadline, "{:?}", start.elapsed());
        },
    );
    let grandchild = pid_in(&recorded).unwrap();
    assert!(
        wait_until_dead(grandchild, Duration::from_secs(10)),
        "the grandchild is still running"
    );
}

/// The child ends by itself while something it started holds the pipes open: the call returns
/// after the drain grace, with what the child wrote, and leaves the other process alone.
#[test]
fn a_straggler_holding_a_pipe_after_the_child_ended_delays_the_call_only_by_the_grace() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "straggler.sh",
        "echo hello\nsleep 30 &\necho $! > straggler-pid\nexit 0",
    );
    let start = Instant::now();
    let finished = run(
        Command::new(&script).current_dir(&scratch.root),
        RunOptions::new()
            .deadline(PROMPT)
            .drain_grace(Duration::from_millis(200)),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    assert_eq!(finished.stdout, b"hello\n");
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    // The test started this process through the spawner, so the test ends it.
    let straggler: u32 = common::read(&scratch.root.join("straggler-pid"))
        .trim()
        .parse()
        .unwrap();
    assert!(pid_exists(straggler), "the straggler was left alone");
    // SAFETY: the process was started by this test, and its id was just read from its own file.
    unsafe { libc::kill(straggler as libc::pid_t, libc::SIGKILL) };
    assert!(wait_until_dead(straggler, Duration::from_secs(10)));
}

#[test]
fn cancelling_kills_the_group_and_the_call_returns_cancelled() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "ready.sh",
        "sleep 30 &\necho $! > grandchild-pid\necho ready\nwait",
    );
    let token = CancelToken::new();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut on_line = {
        let token = token.clone();
        let seen = Arc::clone(&seen);
        move |line: &[u8]| {
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(line).into_owned());
            token.cancel();
        }
    };
    let start = Instant::now();
    let finished = run(
        Command::new(&script).current_dir(&scratch.root),
        RunOptions::new().cancel(&token).on_line(&mut on_line),
    )
    .unwrap();
    assert_eq!(finished.end, End::Cancelled);
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    assert_eq!(*seen.lock().unwrap(), ["ready"]);
    assert!(is_reaped(finished.pid.unwrap()));
    // The pid is written before the line that makes the callback cancel, so it is there.
    let grandchild = pid_in(&scratch.root.join("grandchild-pid")).expect("written before ready");
    assert!(wait_until_dead(grandchild, Duration::from_secs(10)));
}

#[test]
fn lines_arrive_one_by_one_without_their_line_end_and_a_last_line_without_one_is_passed() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "lines.sh",
        "printf 'one\\r\\ntwo\\n\\nthree\\xff\\xfe\\nlast'",
    );
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut on_line = |line: &[u8]| lines.push(line.to_vec());
    let finished = run(
        Command::new(&script),
        RunOptions::new().deadline(PROMPT).on_line(&mut on_line),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    assert!(finished.stdout.is_empty(), "the lines went to the callback");
    assert_eq!(
        lines,
        [
            b"one".to_vec(),
            b"two".to_vec(),
            b"".to_vec(),
            b"three\xff\xfe".to_vec(),
            b"last".to_vec()
        ]
    );
}

#[test]
fn every_end_leaves_the_child_waited_for_and_gone() {
    let scratch = Scratch::new();
    let quick = run(Command::new("true"), RunOptions::new().deadline(PROMPT)).unwrap();
    assert!(matches!(quick.end, End::Exited(_)));
    assert!(is_reaped(quick.pid.unwrap()));
    assert!(!pid_exists(quick.pid.unwrap()));

    let slow = sh(&scratch.root, "slow2.sh", "exec sleep 30");
    let timed = run(
        Command::new(&slow),
        RunOptions::new().deadline(Duration::from_millis(100)),
    )
    .unwrap();
    assert_eq!(timed.end, End::Deadline);
    assert!(is_reaped(timed.pid.unwrap()));
    assert!(!pid_exists(timed.pid.unwrap()));
}

#[test]
fn a_callback_that_panics_still_leaves_the_child_killed_and_waited_for() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "ready2.sh",
        "echo $$ > pid-file\necho ready\nexec sleep 30",
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut on_line = |_: &[u8]| panic!("the callback failed");
        let _ = run(
            Command::new(&script).current_dir(&scratch.root),
            RunOptions::new().on_line(&mut on_line),
        );
    }));
    assert!(result.is_err());
    let pid: u32 = common::read(&scratch.root.join("pid-file"))
        .trim()
        .parse()
        .unwrap();
    assert!(is_reaped(pid));
    assert!(!pid_exists(pid));
}

#[test]
fn the_path_a_command_is_given_is_the_path_the_child_has_and_finds_its_programs_by() {
    let scratch = Scratch::new();
    let bin = scratch.root.join("bin");
    sh(&bin, "stand-in-tool", "echo found-the-stand-in");
    let finished = run(
        Command::new("stand-in-tool").path(format!("{}:/usr/bin:/bin", bin.display())),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    assert_eq!(finished.stdout, b"found-the-stand-in\n");
}

/// A worker's key variables are the only ones a call can give a child, and only the three.
#[test]
fn only_the_workers_three_key_variables_can_be_given_through_a_worker_env() {
    use arbor_core::worker_env::{worker_env_for_provider_id, KeyAccess};
    use arbor_core::{Level, LogWriter, MemorySecretStore, SecretStore, Settings};
    let scratch = Scratch::new();
    let store = MemorySecretStore::new();
    store.set("openai_api", "sk-test-0123456789").unwrap();
    let log = LogWriter::open(&scratch.dirs(), Level::Info, common::fixed_clock());
    let keys = KeyAccess {
        store: &store,
        log: &log,
        block_remote_api: false,
    };
    let env = worker_env_for_provider_id("openai_api", &keys, &Settings::default());
    let show = python(
        &scratch.root,
        "show-env.py",
        "import json, os\nprint(json.dumps({k: v for k, v in os.environ.items() if 'KEY' in k or 'REMOTE' in k}))",
    );
    let finished = run(
        Command::new(&show).worker_env(&env),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    let seen: serde_json::Value = serde_json::from_slice(&finished.stdout).unwrap();
    assert_eq!(seen["ARBOR_OPENAI_API_KEY"], "sk-test-0123456789");
    assert_eq!(seen["ARBOR_ALLOW_REMOTE_API"], "1");
    assert_eq!(seen.as_object().unwrap().len(), 2, "{seen}");
    // Nothing else can be put through a worker env: the names the providers' own tools read stay
    // out, and so does an agent variable.
    let forbidden = Command::new("true").env("OPENAI_API_KEY", "x");
    assert!(matches!(
        run(forbidden, RunOptions::new()),
        Err(SpawnError::Refused(_))
    ));
}

// --- a child that never stops printing ----------------------------------------------------------
//
// What these calls promise: the deadline, the cancel token and the drain grace are looked at
// between the chunks the child wrote and between the lines of one chunk, so a child that prints as
// fast as it can, or a callback that is slow, can't hold a call past them. What stays unbounded
// is one `on_line` call: a callback that never returns is the caller's own.

/// How long a call that must end at once may take before its test gives up on it: far more than
/// any busy machine needs, and far less than the flood's own end.
const GIVE_UP: Duration = Duration::from_secs(20);

/// Prints `y\n` as fast as it can to the descriptor in its first argument (1 is standard output,
/// 2 standard error), for 25 seconds at most so a test that fails leaves nothing running, and
/// writes its own process id to the file named by its second argument. A third argument is how
/// many seconds it waits before it starts printing.
const FLOOD: &str = r#"
import os, sys, time
fd = int(sys.argv[1])
with open(sys.argv[2], "w") as f:
    f.write(str(os.getpid()))
if len(sys.argv) > 3:
    time.sleep(float(sys.argv[3]))
chunk = b"y\n" * 32768
end = time.time() + 25
while time.time() < end:
    try:
        os.write(fd, chunk)
    except OSError:
        break
"#;

/// Runs `f` on a thread and waits for it, so a call that never ends fails its test instead of
/// hanging it.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(GIVE_UP)
        .unwrap_or_else(|_| panic!("{what}: the call was still running after {GIVE_UP:?}"))
}

/// As [`within`], for a call that takes time over each of many lines: it gives up when no line has
/// come for [`GIVE_UP`], not after a fixed time for them all, which a machine whose short sleeps
/// run long can exceed. `f` calls what it is given once a line. More than `most` lines fail the test
/// too, so a call that passes lines for ever is not waited for.
fn within_lines<T: Send + 'static>(
    what: &str,
    most: usize,
    f: impl FnOnce(&dyn Fn()) -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let came = || {
            let _ = tx.send(None);
        };
        let done = f(&came);
        let _ = tx.send(Some(done));
    });
    let mut lines = 0;
    loop {
        match rx.recv_timeout(GIVE_UP) {
            Ok(Some(done)) => return done,
            Ok(None) => lines += 1,
            Err(_) => panic!("{what}: nothing came for {GIVE_UP:?} after {lines} lines"),
        }
        assert!(lines <= most, "{what}: more than {most} lines came");
    }
}

fn flood_pid(root: &std::path::Path) -> u32 {
    common::read(&root.join("flood-pid"))
        .trim()
        .parse()
        .unwrap()
}

/// The process id in `path`, waiting for the stand-in that writes it to get that far.
fn wait_for_pid(path: &std::path::Path) -> u32 {
    let begun = Instant::now();
    loop {
        if let Some(pid) = pid_in(path) {
            return pid;
        }
        assert!(
            begun.elapsed() < GIVE_UP,
            "{} was not written",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn flood_command(scratch: &Scratch, fd: &str) -> Command {
    let flood = python(&scratch.root, "flood.py", FLOOD);
    Command::new(flood)
        .arg(fd)
        .arg(scratch.root.join("flood-pid"))
}

#[test]
fn a_flood_on_standard_output_and_a_slow_callback_cannot_hold_a_call_past_its_deadline() {
    let scratch = Scratch::new();
    let recorded = scratch.root.join("flood-pid");
    let (finished, lines, took) = until_written(
        Duration::from_millis(300),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = fs::remove_file(&recorded);
            let command = flood_command(&scratch, "1");
            within("deadline", move || {
                let mut lines = 0u64;
                let mut on_line = |_: &[u8]| {
                    lines += 1;
                    std::thread::sleep(Duration::from_micros(50));
                };
                let start = Instant::now();
                let finished = run(
                    command,
                    RunOptions::new().deadline(deadline).on_line(&mut on_line),
                )
                .unwrap();
                (finished, lines, start.elapsed())
            })
        },
    );
    assert_eq!(finished.end, End::Deadline);
    assert!(lines > 0, "the lines were passed while there was time");
    assert!(took < PROMPT, "{took:?}");
    assert!(
        wait_until_dead(flood_pid(&scratch.root), Duration::from_secs(10)),
        "the flood outlived the call"
    );
}

/// A callback that takes longer than the deadline is the last one: the chunk it was in still
/// holds thousands of lines, and none of them is passed once the time is up.
#[test]
fn no_line_is_passed_after_the_deadline_though_more_of_the_chunk_is_waiting() {
    let scratch = Scratch::new();
    // The first line has to come before the deadline for the callback to be in it when it passes.
    let got_a_line = Cell::new(false);
    let (finished, lines) = until_written(
        Duration::from_millis(200),
        || got_a_line.get(),
        |deadline| {
            let command = flood_command(&scratch, "1");
            let result = within("deadline", move || {
                let mut lines = 0u64;
                let mut on_line = |_: &[u8]| {
                    lines += 1;
                    if lines == 1 {
                        std::thread::sleep(deadline + Duration::from_millis(300));
                    }
                };
                let finished = run(
                    command,
                    RunOptions::new().deadline(deadline).on_line(&mut on_line),
                )
                .unwrap();
                (finished, lines)
            });
            got_a_line.set(result.1 > 0);
            result
        },
    );
    assert_eq!(finished.end, End::Deadline);
    assert_eq!(lines, 1);
}

/// Cancelling from inside the callback: not one more line is passed, though the pipe is full.
#[test]
fn no_line_is_passed_after_a_cancel_though_more_of_the_chunk_is_waiting() {
    let scratch = Scratch::new();
    let command = flood_command(&scratch, "1");
    let (finished, lines) = within("cancel", move || {
        let token = CancelToken::new();
        let mut lines = 0u64;
        let mut on_line = |_: &[u8]| {
            lines += 1;
            if lines == 100 {
                token.cancel();
            }
        };
        let finished = run(
            command,
            RunOptions::new().cancel(&token).on_line(&mut on_line),
        )
        .unwrap();
        (finished, lines)
    });
    assert_eq!(finished.end, End::Cancelled);
    assert_eq!(lines, 100);
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

/// A cancel from another thread, while the callback is slow and the child never stops.
#[test]
fn a_cancel_from_another_thread_ends_a_call_whose_child_never_stops_printing() {
    let scratch = Scratch::new();
    let root = scratch.root.clone();
    let command = flood_command(&scratch, "1");
    let (finished, took) = within("cancel", move || {
        let token = CancelToken::new();
        let later = token.clone();
        let recorded = root.join("flood-pid");
        std::thread::spawn(move || {
            // The flood writes its pid, then floods: cancel a little after that.
            let begun = Instant::now();
            while pid_in(&recorded).is_none() && begun.elapsed() < GIVE_UP {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            later.cancel();
        });
        let mut on_line = |_: &[u8]| std::thread::sleep(Duration::from_micros(50));
        let start = Instant::now();
        let finished = run(
            command,
            RunOptions::new().cancel(&token).on_line(&mut on_line),
        )
        .unwrap();
        (finished, start.elapsed())
    });
    assert_eq!(finished.end, End::Cancelled);
    assert!(took < PROMPT, "{took:?}");
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

/// The child ends at once and leaves a process that never stops printing: the call goes on for
/// the drain grace and then returns with what it has, whatever the callback does.
#[test]
fn a_flood_left_by_a_child_that_ended_cannot_hold_a_call_past_the_drain_grace() {
    let scratch = Scratch::new();
    let flood = python(&scratch.root, "flood.py", FLOOD);
    let leaves = sh(
        &scratch.root,
        "leaves-a-flood.sh",
        &format!(
            "\"{}\" 1 \"{}\" &\nexit 0",
            flood.display(),
            scratch.root.join("flood-pid").display()
        ),
    );
    let (finished, took) = within("drain grace", move || {
        let mut on_line = |_: &[u8]| std::thread::sleep(Duration::from_micros(50));
        let start = Instant::now();
        let finished = run(
            Command::new(leaves),
            RunOptions::new()
                .drain_grace(Duration::from_millis(300))
                .on_line(&mut on_line),
        )
        .unwrap();
        (finished, start.elapsed())
    });
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    assert!(took < PROMPT, "{took:?}");
    // It sees its pipe closed with the call, and ends by itself. How soon it wrote its pid down
    // depends on the machine: it was started in the background as the child ended.
    let pid = wait_for_pid(&scratch.root.join("flood-pid"));
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}

/// The child ends at once and the call notices; then a process it left starts printing, and the
/// callback is slow. The drain grace runs out in the middle of what that process printed, and no
/// line is passed after it.
#[test]
fn a_flood_that_starts_after_the_child_ended_is_cut_at_the_drain_grace_between_its_lines() {
    let scratch = Scratch::new();
    let flood = python(&scratch.root, "flood.py", FLOOD);
    let leaves = sh(
        &scratch.root,
        "leaves-a-late-flood.sh",
        &format!(
            "echo first\n\"{}\" 1 \"{}\" 0.2 &\nexit 0",
            flood.display(),
            scratch.root.join("flood-pid").display()
        ),
    );
    // The flood has to start printing within the grace: how soon that is depends on the machine,
    // so a grace in which it did not is tried again with a longer one.
    let flooded = Cell::new(false);
    let (finished, lines, took) = until_written(
        Duration::from_millis(400),
        || flooded.get(),
        |grace| {
            let leaves = leaves.clone();
            let result = within("drain grace", move || {
                let mut lines = 0usize;
                let mut on_line = |_: &[u8]| {
                    lines += 1;
                    std::thread::sleep(Duration::from_millis(10));
                };
                let start = Instant::now();
                let finished = run(
                    Command::new(leaves),
                    RunOptions::new().drain_grace(grace).on_line(&mut on_line),
                )
                .unwrap();
                (finished, lines, start.elapsed())
            });
            flooded.set(result.1 > 1);
            result
        },
    );
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    assert!(took < PROMPT, "{took:?}");
    // At 10 ms a line, what is left of the grace after the flood's start passes some lines of the
    // flood and not the thousands in the chunk.
    assert!(lines > 1 && lines < 1000, "{lines} lines");
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

/// A child that wrote a thousand lines and ended is not told to have exited normally when the
/// deadline stopped the passing of its lines half way: the call ends as `Deadline`.
#[test]
fn lines_held_back_by_the_deadline_end_the_call_as_a_deadline_though_the_child_has_exited() {
    let scratch = Scratch::new();
    let many = python(
        &scratch.root,
        "many.py",
        // It ends only once its first line was passed: a child seen to have ended before anything it
        // wrote was read has all its lines passed, whatever the deadline.
        "import os, sys, time\nsys.stdout.write('line\\n' * 1000)\nsys.stdout.flush()\ngo = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'go')\nwhile not os.path.exists(go):\n    time.sleep(0.001)",
    );
    let go = scratch.root.join("go");
    // Some of the lines have to be passed before the deadline for it to hold the rest back: how
    // soon the first comes depends on the machine.
    let passed = Cell::new(false);
    let (finished, lines) = until_written(
        Duration::from_millis(150),
        || passed.get(),
        |deadline| {
            let (many, go) = (many.clone(), go.clone());
            let _ = fs::remove_file(&go);
            let result = within("deadline", move || {
                let mut lines = 0usize;
                let mut on_line = |_: &[u8]| {
                    if lines == 0 {
                        fs::write(&go, "").unwrap();
                    }
                    lines += 1;
                    std::thread::sleep(Duration::from_millis(5));
                };
                let finished = run(
                    Command::new(many),
                    RunOptions::new().deadline(deadline).on_line(&mut on_line),
                )
                .unwrap();
                (finished, lines)
            });
            passed.set(result.1 > 1);
            result
        },
    );
    assert_eq!(finished.end, End::Deadline);
    assert!(lines > 1 && lines < 1000, "{lines} lines");
}

/// What a callback that is slower than the grace does to the lines a child wrote before it ended:
/// nothing. Those are the child's own and all of them are passed, as a plain `wait` would give
/// them; the grace bounds only what a process left behind prints after them.
#[test]
fn every_line_a_child_wrote_before_it_ended_is_passed_however_slow_the_callback_is() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "writes-then-ends.sh",
        "echo first\nsleep 0.1\nfor n in 1 2 3 4 5 6 7 8 9 10; do echo \"line $n\"; done\necho RESULT",
    );
    let (finished, got, took) = within("every line", move || {
        let mut got: Vec<String> = Vec::new();
        let mut on_line = |line: &[u8]| {
            got.push(String::from_utf8_lossy(line).into_owned());
            std::thread::sleep(Duration::from_millis(300));
        };
        let start = Instant::now();
        let finished = run(
            Command::new(script),
            RunOptions::new().deadline(PROMPT).on_line(&mut on_line),
        )
        .unwrap();
        (finished, got, start.elapsed())
    });
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    let mut expected = vec!["first".to_string()];
    expected.extend((1..=10).map(|n| format!("line {n}")));
    expected.push("RESULT".to_string());
    assert_eq!(got, expected);
    assert!(took < PROMPT, "{took:?}");
}

/// The deadline is for the child. Once the child has ended, a deadline that passes while its
/// lines are being passed does not cut them, and the call is not a deadline.
#[test]
fn a_deadline_that_passes_while_the_lines_of_an_ended_child_are_passed_does_not_cut_them() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "ends-before-its-deadline.sh",
        "echo first\nsleep 0.1\nfor n in 1 2 3 4 5 6 7 8 9 10; do echo \"line $n\"; done\necho RESULT",
    );
    let (finished, got) = within("a deadline after the end", move || {
        let mut got: Vec<String> = Vec::new();
        let mut on_line = |line: &[u8]| {
            got.push(String::from_utf8_lossy(line).into_owned());
            std::thread::sleep(Duration::from_millis(300));
        };
        // The child is done in well under this; the passing of its lines takes 3.6 s.
        let finished = run(
            Command::new(script),
            RunOptions::new()
                .deadline(Duration::from_millis(2000))
                .on_line(&mut on_line),
        )
        .unwrap();
        (finished, got)
    });
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    assert_eq!(got.len(), 12);
    assert_eq!(got.last().unwrap(), "RESULT");
}

/// The same with more than a read takes: the child wrote 100 KB, a full pipe (64 KiB) of it was
/// read at once and takes the callback 2.6 s or more, the child wrote the rest and ended meanwhile, and
/// the rest takes the callback longer than the grace.
#[test]
fn a_full_pipe_of_lines_left_by_a_child_that_ended_is_passed_whole_however_slow_the_callback_is() {
    let scratch = Scratch::new();
    let script = python(
        &scratch.root,
        "fills-the-pipe.py",
        "import sys, time\nsys.stdout.write('first\\n')\nsys.stdout.flush()\ntime.sleep(0.1)\nfor n in range(1000):\n    sys.stdout.write('%04d ' % n + 'x' * 94 + '\\n')\nsys.stdout.write('RESULT\\n')",
    );
    let (finished, got, at) = within_lines("a full pipe", 1002, move |came| {
        let mut got: Vec<String> = Vec::new();
        let mut at: Vec<Instant> = Vec::new();
        let mut on_line = |line: &[u8]| {
            came();
            at.push(Instant::now());
            got.push(String::from_utf8_lossy(line).into_owned());
            std::thread::sleep(Duration::from_millis(4));
        };
        let finished = run(
            Command::new(script),
            RunOptions::new().on_line(&mut on_line),
        )
        .unwrap();
        (finished, got, at)
    });
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    assert_eq!(got.len(), 1002);
    assert_eq!(got[0], "first");
    assert_eq!(got.last().unwrap(), "RESULT");
    assert!(got[1..1001]
        .iter()
        .enumerate()
        .all(|(n, l)| l.starts_with(&format!("{n:04} "))));
    // The last 300 lines fit in the pipe, so the child wrote them and ended while the callback was
    // still at the lines read before them, which take it far longer: they are passed after its end
    // was seen, and they alone took longer than the grace.
    let rest = at[1001] - at[701];
    assert!(rest > DRAIN_GRACE, "{rest:?}");
}

/// A process the child left behind floods the pipe after the child's own lines: all of the
/// child's arrive first, then the grace ends the call.
#[test]
fn a_flood_left_behind_comes_after_every_line_the_child_wrote_and_the_grace_ends_the_call() {
    let scratch = Scratch::new();
    let flood = python(&scratch.root, "flood.py", FLOOD);
    let leaves = sh(
        &scratch.root,
        "writes-and-leaves-a-flood.sh",
        &format!(
            "echo first\nsleep 0.1\nfor n in 1 2 3 4 5 6 7 8 9 10; do echo \"line $n\"; done\necho RESULT\n\"{}\" 1 \"{}\" 0.5 &\nexit 0",
            flood.display(),
            scratch.root.join("flood-pid").display()
        ),
    );
    let (finished, got, took) = within("a flood left behind", move || {
        let mut got: Vec<String> = Vec::new();
        let mut on_line = |line: &[u8]| {
            got.push(String::from_utf8_lossy(line).into_owned());
            std::thread::sleep(Duration::from_millis(300));
        };
        let start = Instant::now();
        let finished = run(
            Command::new(leaves),
            RunOptions::new()
                .drain_grace(Duration::from_millis(400))
                .on_line(&mut on_line),
        )
        .unwrap();
        (finished, got, start.elapsed())
    });
    assert!(
        matches!(finished.end, End::Exited(s) if s.success()),
        "{:?}",
        finished.end
    );
    let mut expected = vec!["first".to_string()];
    expected.extend((1..=10).map(|n| format!("line {n}")));
    expected.push("RESULT".to_string());
    assert_eq!(
        got[..12],
        expected[..],
        "the child's own lines, whole and in order"
    );
    assert!(
        got[12..].iter().all(|line| line == "y"),
        "only the flood comes after them"
    );
    assert!(took < PROMPT, "{took:?}");
    let pid = wait_for_pid(&scratch.root.join("flood-pid"));
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}

/// What the group's number is worth once the leader was waited for: nothing. A limit reached
/// after the child ended can't kill what it left behind; the call ends all the same, and closing
/// its end of the pipe is what stops that process, at its next write.
#[test]
fn an_output_limit_reached_after_the_child_ended_ends_the_call_and_the_flood_left_behind_stops() {
    let scratch = Scratch::new();
    let flood = python(&scratch.root, "flood.py", FLOOD);
    let leaves = sh(
        &scratch.root,
        "leaves-a-flood-for-the-limit.sh",
        &format!(
            "\"{}\" 1 \"{}\" &\nexit 0",
            flood.display(),
            scratch.root.join("flood-pid").display()
        ),
    );
    let (finished, took) = within("limit after the end", move || {
        let start = Instant::now();
        let finished = run(
            Command::new(leaves),
            RunOptions::new()
                .drain_grace(Duration::from_secs(15))
                .output_limit(1024 * 1024),
        )
        .unwrap();
        (finished, start.elapsed())
    });
    assert_eq!(finished.end, End::OutputLimit);
    assert!(finished.stdout.is_empty());
    assert!(took < PROMPT, "{took:?}");
    let pid = wait_for_pid(&scratch.root.join("flood-pid"));
    assert!(wait_until_dead(pid, Duration::from_secs(10)));
}

// --- what a call does with a program or a folder that can't be run ------------------------------

/// A panic in the callback goes up to the caller as it is, and on the way the call's group is
/// killed and waited for: the child and what it started are gone when the caller sees it.
#[test]
fn a_panic_in_the_callback_reaches_the_caller_and_leaves_nothing_of_the_group_running() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "starts-a-grandchild.sh",
        "sleep 30 &\necho $! > grandchild-pid\necho $$ > leader-pid\necho ready\nwait",
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut on_line = |_: &[u8]| panic!("the callback failed on purpose");
        let _ = run(
            Command::new(&script).current_dir(&scratch.root),
            RunOptions::new().on_line(&mut on_line),
        );
    }));
    let payload = result.expect_err("the panic reaches the caller");
    assert_eq!(
        payload.downcast_ref::<&str>().copied(),
        Some("the callback failed on purpose")
    );
    let leader = pid_in(&scratch.root.join("leader-pid")).unwrap();
    let grandchild = pid_in(&scratch.root.join("grandchild-pid")).unwrap();
    assert!(is_reaped(leader) && !pid_exists(leader));
    assert!(wait_until_dead(grandchild, Duration::from_secs(10)));
}

/// What a start that fails gives back, and how soon: an error at once, never a hang, and no child
/// of ours left running or unwaited for.
fn fails_at_once(command: Command) -> SpawnError {
    let (result, took) = within("a start that fails", move || {
        let start = Instant::now();
        (
            run(command, RunOptions::new().deadline(PROMPT)),
            start.elapsed(),
        )
    });
    assert!(took < PROMPT, "{took:?}");
    result.expect_err("the start fails")
}

#[test]
fn a_program_that_is_a_folder_a_folder_that_is_missing_and_arguments_too_long_fail_at_once() {
    let scratch = Scratch::new();
    // A folder is not a program.
    let error = fails_at_once(Command::new(&scratch.root));
    assert!(matches!(error, SpawnError::Start(_)), "{error:?}");
    // A working folder that is not there.
    let script = sh(&scratch.root, "ok.sh", "echo hi");
    let error =
        fails_at_once(Command::new(&script).current_dir(scratch.root.join("no/such/folder")));
    match error {
        SpawnError::Start(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("{other:?}"),
    }
    // More than any system takes as arguments.
    let error = fails_at_once(Command::new(&script).arg("x".repeat(16 * 1024 * 1024)));
    match error {
        SpawnError::Start(e) => assert_eq!(e.raw_os_error(), Some(libc::E2BIG), "{e}"),
        other => panic!("{other:?}"),
    }
}

/// A script with no `#!` line: the system can't tell what runs it. Whatever the system does
/// (runs it with the shell, as `execvp` does, or refuses it), the call ends at once.
#[test]
fn a_script_with_no_interpreter_line_ends_at_once_with_a_result_or_an_error() {
    let scratch = Scratch::new();
    let script = write_exec(&scratch.root, "no-shebang", "echo ran-without-a-shebang\n");
    let (result, took) = within("no shebang", move || {
        let start = Instant::now();
        (
            run(Command::new(script), RunOptions::new().deadline(PROMPT)),
            start.elapsed(),
        )
    });
    assert!(took < PROMPT, "{took:?}");
    match result {
        Ok(finished) => {
            assert!(matches!(finished.end, End::Exited(_)), "{:?}", finished.end);
            assert!(is_reaped(finished.pid.unwrap()));
        }
        Err(SpawnError::Start(_)) => {}
        Err(other) => panic!("{other:?}"),
    }
}

/// Three processes print to standard error at once, a megabyte per write, so the pipe is never
/// empty however fast the call reads it. (Each is bounded by its own byte count.)
#[test]
fn a_flood_on_standard_error_cannot_hold_a_call_past_its_deadline_and_only_its_end_is_kept() {
    let scratch = Scratch::new();
    let floods = sh(
        &scratch.root,
        "three-floods.sh",
        "for n in 1 2 3; do\n  dd if=/dev/zero bs=1048576 count=20000 >&2 2>/dev/null &\n  echo $! > \"flood-pid-$n\"\ndone\nwait",
    );
    let recorded = |n: u32| scratch.root.join(format!("flood-pid-{n}"));
    let all_recorded = || (1..=3).all(|n| pid_in(&recorded(n)).is_some());
    // The floods have to have printed something by the deadline, too.
    let printed = Cell::new(false);
    let (finished, took) = until_written(
        Duration::from_millis(300),
        || all_recorded() && printed.get(),
        |deadline| {
            for n in 1..=3 {
                let _ = fs::remove_file(recorded(n));
            }
            let root = scratch.root.clone();
            let floods = floods.clone();
            let result = within("deadline", move || {
                let start = Instant::now();
                let finished = run(
                    Command::new(floods).current_dir(&root),
                    RunOptions::new().deadline(deadline),
                )
                .unwrap();
                (finished, start.elapsed())
            });
            printed.set(!result.0.stderr.is_empty());
            result
        },
    );
    assert_eq!(finished.end, End::Deadline);
    assert!(took < PROMPT, "{took:?}");
    assert!(finished.stdout.is_empty());
    assert!(!finished.stderr.is_empty() && finished.stderr.len() <= STDERR_KEEP);
    for n in 1..=3 {
        let pid = pid_in(&recorded(n)).unwrap();
        assert!(wait_until_dead(pid, Duration::from_secs(10)), "flood {n}");
    }
}

// --- a child that prints too much ---------------------------------------------------------------

#[test]
fn the_output_limit_is_sixty_four_mebibytes() {
    assert_eq!(OUTPUT_LIMIT, 64 * 1024 * 1024);
}

/// Without a callback the kept standard output is limited: past the limit the group is killed,
/// the call ends as over the limit, and what was printed is not handed back as if it were all.
#[test]
fn standard_output_past_the_limit_kills_the_group_and_gives_nothing_that_could_pass_for_the_whole()
{
    let scratch = Scratch::new();
    let command = flood_command(&scratch, "1");
    let (finished, took) = within("limit", move || {
        let start = Instant::now();
        let finished = run(
            command,
            RunOptions::new().deadline(PROMPT).output_limit(1024 * 1024),
        )
        .unwrap();
        (finished, start.elapsed())
    });
    assert_eq!(finished.end, End::OutputLimit);
    assert!(took < PROMPT, "{took:?}");
    assert!(finished.stdout.is_empty());
    assert!(is_reaped(finished.pid.unwrap()));
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

/// With a callback only one line is kept at a time, so only a line that grows past the limit
/// without an end counts; any number of short lines is as long a stream as the child likes.
#[test]
fn a_line_without_an_end_past_the_limit_kills_the_group_and_no_part_of_it_is_passed() {
    let scratch = Scratch::new();
    let endless = python(
        &scratch.root,
        "endless-line.py",
        "import sys, time\nsys.stdout.write('first\\n')\nsys.stdout.flush()\nend = time.time() + 25\nwhile time.time() < end:\n    try:\n        sys.stdout.write('x' * 65536)\n        sys.stdout.flush()\n    except OSError:\n        break",
    );
    let (finished, seen) = within("limit", move || {
        let mut seen: Vec<usize> = Vec::new();
        let mut on_line = |line: &[u8]| seen.push(line.len());
        let finished = run(
            Command::new(endless),
            RunOptions::new()
                .deadline(PROMPT)
                .output_limit(1024 * 1024)
                .on_line(&mut on_line),
        )
        .unwrap();
        (finished, seen)
    });
    assert_eq!(finished.end, End::OutputLimit);
    assert_eq!(seen, [5], "only the line that had an end");
}

#[test]
fn any_number_of_short_lines_is_passed_whatever_the_limit() {
    let scratch = Scratch::new();
    let many = python(
        &scratch.root,
        "many-lines.py",
        "import sys\nsys.stdout.write('0123456789\\n' * 100000)",
    );
    let mut count = 0u64;
    let mut on_line = |_: &[u8]| count += 1;
    let finished = run(
        Command::new(many),
        RunOptions::new()
            .deadline(PROMPT)
            .output_limit(1024)
            .on_line(&mut on_line),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    assert_eq!(count, 100_000, "a megabyte of lines under a limit of 1 KiB");
}

/// Exactly the limit is allowed; one byte more is not. (Standard output kept whole counts every
/// byte; a line counts what comes before its `\n`.)
#[test]
fn the_limit_allows_exactly_that_much_and_not_one_byte_more() {
    let scratch = Scratch::new();
    let emit = python(
        &scratch.root,
        "emit.py",
        "import sys\nsys.stdout.write('x' * int(sys.argv[1]) + sys.argv[2])",
    );
    // (what the child prints: bytes then an end, whether the call takes lines, whether it is over)
    let table: [(usize, &str, bool, bool); 10] = [
        (1000, "", false, false),
        (1001, "", false, true),
        (999, "\n", false, false),
        (1000, "\n", false, true),
        (1000, "\n", true, false),
        (1001, "\n", true, true),
        (1000, "", true, false),
        (1001, "", true, true),
        (0, "", true, false),
        (0, "\n", true, false),
    ];
    for (length, end, by_line, over) in table {
        let mut lines: Vec<usize> = Vec::new();
        let mut on_line = |line: &[u8]| lines.push(line.len());
        let mut options = RunOptions::new().deadline(PROMPT).output_limit(1000);
        if by_line {
            options = options.on_line(&mut on_line);
        }
        let finished = run(
            Command::new(&emit).arg(length.to_string()).arg(end),
            options,
        )
        .unwrap();
        let what = format!("{length} bytes then {end:?}, by line: {by_line}");
        if over {
            assert_eq!(finished.end, End::OutputLimit, "{what}");
            assert!(finished.stdout.is_empty() && lines.is_empty(), "{what}");
        } else {
            assert!(
                matches!(finished.end, End::Exited(s) if s.success()),
                "{what}"
            );
            if by_line {
                // A line with nothing before its end is a line; nothing at all is no line.
                let expected = if length == 0 && end.is_empty() {
                    vec![]
                } else {
                    vec![length]
                };
                assert_eq!(lines, expected, "{what}");
            } else {
                assert_eq!(finished.stdout.len(), length + end.len(), "{what}");
            }
        }
    }
}

// --- many children started at once ---------------------------------------------------------------
//
// On macOS the standard library makes a pipe and then marks both ends close-on-exec, in two
// steps. A child forked by another thread between them keeps both ends open for as long as it
// lives, so a `cat` fed through that pipe never sees the end of its input, and a call that reads a
// pipe never sees it close. Every descriptor above 2 is marked close-on-exec between the fork and
// the program's start, so this can't happen.

/// How many threads run a short child that is given bytes.
const FEEDERS: usize = 8;
/// How many such children each of them runs.
const FEEDS: usize = 150;
/// How long one of them may take once it has started, beyond the slowest start: it takes
/// milliseconds when nobody holds its pipe open. Between its fork and its program's start another
/// child holds every descriptor this process has open, so a start can hold a pipe as long as it
/// takes, and that is the machine's doing.
const FEED_LIMIT: Duration = Duration::from_secs(2);

#[test]
fn children_started_by_many_threads_at_once_never_inherit_each_others_pipes() {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Beside the feeders, a thread that starts children that stay alive until the test ends:
    // the ones that would hold a stolen pipe end open.
    let keeper = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut slowest_start = Duration::ZERO;
            let mut alive = std::collections::VecDeque::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let begun = Instant::now();
                let started = Command::new("sleep")
                    .arg("60")
                    .stdin_pipe()
                    .start()
                    .unwrap();
                slowest_start = slowest_start.max(begun.elapsed());
                alive.push_back(started);
                if alive.len() > 12 {
                    alive.pop_front();
                }
            }
            // Dropping them kills and waits for each group.
            drop(alive);
            slowest_start
        })
    };
    // What the machine takes to start a child is not counted: that can be seconds.
    let starts = Arc::new(Starts::new());
    let feeders: Vec<_> = (0..FEEDERS)
        .map(|n| {
            let starts = Arc::clone(&starts);
            std::thread::spawn(move || {
                let mut calls = Vec::new();
                let mut slowest_start = Duration::ZERO;
                for i in 0..FEEDS {
                    let input = format!("feeder {n} call {i}\n").into_bytes();
                    let begun = Instant::now();
                    let finished = run(
                        Command::new("cat")
                            .stdin_bytes(input.clone())
                            .in_fleet(starts.fleet(), false),
                        RunOptions::new().deadline(Duration::from_secs(8)),
                    )
                    .unwrap();
                    let back = Instant::now();
                    // One that was never seen ended within a moment of its start.
                    let started = finished.pid.and_then(|pid| starts.of(pid)).unwrap_or(back);
                    slowest_start = slowest_start.max(started - begun);
                    let whole = matches!(finished.end, End::Exited(s) if s.success())
                        && finished.stdout == input;
                    calls.push((
                        whole,
                        back - started,
                        format!("call {i}: {:?}", finished.end),
                    ));
                }
                (calls, slowest_start)
            })
        })
        .collect();
    let fed: Vec<_> = feeders.into_iter().map(|f| f.join().unwrap()).collect();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let slowest_start = fed
        .iter()
        .map(|(_, slowest)| *slowest)
        .fold(keeper.join().unwrap(), Duration::max);
    let mut bad: Vec<String> = Vec::new();
    let mut longest = Duration::ZERO;
    for (calls, _) in fed {
        let mut in_all = Duration::ZERO;
        for (whole, took, what) in calls {
            let late = took.saturating_sub(slowest_start);
            in_all += late;
            if !whole || late > FEED_LIMIT {
                bad.push(format!("{what} after {took:?}"));
            }
        }
        longest = longest.max(in_all);
    }
    assert!(
        bad.is_empty(),
        "{} of {} children kept their input open or their output closed late (slowest start {slowest_start:?}): {bad:?}",
        bad.len(),
        FEEDERS * FEEDS
    );
    assert!(
        longest < Duration::from_secs(60),
        "one thread's children took {longest:?}"
    );
}
