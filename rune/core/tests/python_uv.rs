//! `uv sync` before the first worker call, and the sentence a missing worker or a failed sync
//! gives. A stand-in `uv` in the scratch home's `.local/bin` writes down each call it gets.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use arbor_core::process::Fleet;
use arbor_core::python::PythonBridge;
use arbor_core::ErrorKind;
use common::real::CLIS;
use common::standin::{is_own_child, pid_in, sh, until_written, wait_until_dead, Bridges, Fifo};
use common::Scratch;

const PROMPT: Duration = Duration::from_secs(20);
/// How long the kernel may take to finish a child that was killed along with its parent. The
/// parent itself is waited for by `shutdown`, so it is gone the moment `shutdown` returns.
const CHILD_GONE: Duration = Duration::from_secs(5);
const NEEDED: &str = "The Python worker is needed until the port finishes: ";

struct World {
    /// Stopped when the test ends; a field is dropped in the order given, so before the scratch
    /// folder goes.
    bridges: Bridges,
    scratch: Scratch,
    home: PathBuf,
    repo: PathBuf,
}

impl World {
    /// A home with a stand-in `uv` and stand-ins for the three provider tools in it, and a
    /// repository with `python/pyproject.toml`.
    fn new(uv_body: &str) -> World {
        let world = World::bare(uv_body);
        for name in CLIS {
            sh(&world.home.join(".local/bin"), name, "exit 1");
        }
        world
    }

    /// Like [`World::new`], without the stand-ins for the provider tools.
    fn bare(uv_body: &str) -> World {
        let scratch = Scratch::new();
        let home = scratch.dir.path().join("home");
        let repo = scratch.dir.path().join("repo");
        fs::create_dir_all(repo.join("python")).unwrap();
        fs::write(
            repo.join("python/pyproject.toml"),
            "[project]\nname = \"w\"\n",
        )
        .unwrap();
        sh(&home.join(".local/bin"), "uv", uv_body);
        World {
            bridges: Bridges::default(),
            scratch,
            home,
            repo,
        }
    }

    fn bridge(&self) -> PythonBridge {
        self.own(
            PythonBridge::for_test(&self.home)
                .with_repo_dir(&self.repo)
                .without_serve(),
        )
    }

    /// `bridge`, stopped when the test ends.
    fn own(&self, bridge: PythonBridge) -> PythonBridge {
        self.bridges.keep(bridge)
    }

    fn project(&self) -> String {
        self.repo.join("python").display().to_string()
    }

    /// Each call the stand-in got, one argument line per call.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.home.join("uv-calls"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn mark(&self, name: &str) {
        fs::write(self.home.join(name), "").unwrap();
    }

    fn unmark(&self, name: &str) {
        fs::remove_file(self.home.join(name)).unwrap();
    }
}

/// What a `uv` that works does: log the call, `sync` succeeds (or fails while `sync-fails` is
/// there), and `run … arbor-worker` prints one JSON line.
const UV: &str = r#"
home="$(dirname "$0")/../.."
echo "$*" >> "$home/uv-calls"
case "$1" in
  sync)
    if [ -f "$home/sync-fails" ]; then
      echo "no solution found for the project" >&2
      exit 2
    fi
    exit 0 ;;
  run)
    echo '{"ran":true}'
    exit 0 ;;
esac
exit 99
"#;

fn probe() -> Vec<String> {
    vec!["probe".to_string()]
}

#[test]
fn uv_sync_runs_once_before_the_first_worker_call_and_not_before_later_ones() {
    let world = World::new(UV);
    let bridge = world.bridge();
    assert!(!bridge.is_synced());
    assert!(
        world.calls().is_empty(),
        "nothing runs before the first call"
    );
    for _ in 0..3 {
        let value = bridge.run_json(&probe(), PROMPT).expect("worker call");
        assert_eq!(value["ran"], true);
    }
    assert!(bridge.is_synced());
    let project = world.project();
    assert_eq!(
        world.calls(),
        [
            format!("sync --project {project}"),
            format!("run --project {project} arbor-worker probe"),
            format!("run --project {project} arbor-worker probe"),
            format!("run --project {project} arbor-worker probe"),
        ]
    );
}

#[test]
fn a_failed_uv_sync_gives_the_needed_sentence_with_its_error_and_the_next_call_tries_again() {
    let world = World::new(UV);
    world.mark("sync-fails");
    let bridge = world.bridge();
    let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        format!("{NEEDED}uv sync failed (exit 2): no solution found for the project")
    );
    assert!(!bridge.is_synced());
    // The failure is not remembered: the next call runs the sync again, and now it works.
    world.unmark("sync-fails");
    let value = bridge.run_json(&probe(), PROMPT).expect("worker call");
    assert_eq!(value["ran"], true);
    assert!(bridge.is_synced());
    // And a failed call never ran the worker.
    let project = world.project();
    assert_eq!(
        world.calls(),
        [
            format!("sync --project {project}"),
            format!("sync --project {project}"),
            format!("run --project {project} arbor-worker probe"),
        ]
    );
}

#[test]
fn a_sync_that_fails_twice_in_a_row_is_tried_by_each_call() {
    let world = World::new(UV);
    world.mark("sync-fails");
    let bridge = world.bridge();
    for _ in 0..2 {
        let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
        assert!(error.message.starts_with(NEEDED), "{error}");
    }
    assert_eq!(world.calls().len(), 2);
}

#[test]
fn callers_at_once_share_one_sync() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let release = Fifo::new(held.dir.path(), "sync-release");
    // The sync tells the test it has started, then waits to be let go.
    let uv = UV.replace(
        "  sync)\n",
        &format!(
            "  sync)\n    printf x > '{}'\n    read go < '{}'\n",
            started.path().display(),
            release.path().display()
        ),
    );
    let world = World::new(&uv);
    let bridge = world.bridge();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let bridge = bridge.clone();
            std::thread::spawn(move || bridge.run_json(&probe(), PROMPT))
        })
        .collect();
    started.wait(PROMPT);
    release.signal(PROMPT);
    for thread in threads {
        assert_eq!(thread.join().unwrap().expect("worker call")["ran"], true);
    }
    let syncs = world
        .calls()
        .iter()
        .filter(|c| c.starts_with("sync "))
        .count();
    assert_eq!(syncs, 1, "{:?}", world.calls());
    assert_eq!(world.calls().len(), 5);
}

#[test]
fn a_sync_that_runs_too_long_is_killed_and_reported_as_needed() {
    // The pause before the pid is written is what a busy machine does to a `uv`: a deadline
    // shorter than it kills the sync before it wrote anything.
    let uv = UV.replace(
        "  sync)\n",
        "  sync)\n    sleep 1.2\n    echo $$ > \"$home/sync-pid\"\n    exec sleep 60\n",
    );
    let world = World::new(&uv);
    let recorded = world.home.join("sync-pid");
    until_written(
        Duration::from_secs(1),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = fs::remove_file(&recorded);
            let bridge = world.bridge().with_sync_deadline(deadline);
            let error = bridge.run_json(&probe(), PROMPT + deadline).unwrap_err();
            assert_eq!(
                error.message,
                format!("{NEEDED}uv sync timed out after {}s", deadline.as_secs())
            );
            assert!(!bridge.is_synced());
        },
    );
    let pid = pid_in(&recorded).unwrap();
    assert!(common::standin::wait_until_dead(
        pid,
        Duration::from_secs(10)
    ));
}

#[test]
fn quitting_stops_a_sync_that_is_running() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let uv = UV.replace(
        "  sync)\n",
        &format!(
            "  sync)\n    echo $$ > \"$home/sync-pid\"\n    printf x > '{}'\n    exec sleep 60\n",
            started.path().display()
        ),
    );
    let world = World::new(&uv);
    let bridge = world.bridge();
    let thread = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&probe(), Duration::from_secs(300)))
    };
    started.wait(PROMPT);
    bridge.shutdown();
    let error = thread.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    let pid: u32 = fs::read_to_string(world.home.join("sync-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(common::standin::wait_until_dead(
        pid,
        Duration::from_secs(10)
    ));
}

#[test]
fn a_quit_that_cannot_wait_for_any_thread_ends_a_running_uv_sync_by_the_fleet_alone() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let uv = UV.replace(
        "  sync)\n",
        &format!(
            "  sync)\n    echo $$ > \"$home/sync-pid\"\n    printf x > '{}'\n    exec sleep 600\n",
            started.path().display()
        ),
    );
    let world = World::new(&uv);
    let bridge = world.bridge();
    let fleet = Fleet::new();
    bridge.connect_fleet(fleet.clone());
    let thread = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&probe(), Duration::from_secs(900)))
    };
    started.wait(PROMPT);
    let pid = pid_in(&world.home.join("sync-pid")).unwrap();
    assert!(is_own_child(pid), "{pid} is not a child of this test");
    // Entered, and not spared: a sync of the project is not a commit or sync of a library.
    assert_eq!(fleet.counts(), (1, 0));
    // The bridge is not asked to stop: only the fleet ends the sync.
    assert!(fleet.close(PROMPT));
    assert!(
        wait_until_dead(pid, CHILD_GONE),
        "uv sync outlived the quit"
    );
    assert!(thread.join().unwrap().is_err());
    bridge.shutdown();
}

// --- the worker is not there -------------------------------------------------------------------

#[test]
fn a_missing_python_project_gives_the_needed_sentence_with_v063s_cause_and_runs_no_uv() {
    let world = World::new(UV);
    let empty = world.scratch.dir.path().join("no-repo");
    fs::create_dir_all(&empty).unwrap();
    let bridge = world.bridge().with_repo_dir(&empty);
    let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        format!(
            "{NEEDED}worker project not found at '{}'. Set ARBOR_REPO_DIR to the Arbor repo root (the folder that contains python/).",
            empty.join("python").display()
        )
    );
    assert!(world.calls().is_empty());
    assert!(!bridge.is_synced());
}

/// What `uv sync` prints is kept to be quoted, so there is a limit; past it the sync is killed and
/// the call fails as a missing worker does, naming the command. It is not remembered either.
#[test]
fn a_uv_sync_that_prints_past_the_limit_is_killed_and_reported_as_needed() {
    let uv = r#"
home="$(dirname "$0")/../.."
echo "$*" >> "$home/uv-calls"
case "$1" in
  sync)
    if [ -f "$home/sync-floods" ]; then
      echo $$ > "$home/sync-pid"
      yes | head -c 50000000
    fi
    exit 0 ;;
  run)
    echo '{"ran":true}'
    exit 0 ;;
esac
exit 99
"#;
    let world = World::new(uv);
    world.mark("sync-floods");
    let bridge = world.bridge().with_output_limit(1024 * 1024);
    let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        format!("{NEEDED}uv sync printed more than 1 MiB of output")
    );
    assert!(!bridge.is_synced());
    // The next call tries again, and a sync that prints little works.
    world.unmark("sync-floods");
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ran"], true);
    assert!(bridge.is_synced());
}

#[test]
fn a_missing_uv_gives_the_needed_sentence_with_the_systems_error() {
    let world = World::new(UV);
    // Nothing named `uv` is on the path the children get: the home's own folder comes first on
    // every path a test bridge gives, so the stand-in goes, and the rest holds nothing either.
    fs::remove_file(world.home.join(".local/bin/uv")).unwrap();
    let bridge = world.bridge().with_env("PATH", "/nonexistent-folder");
    let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error
            .message
            .starts_with(&format!("{NEEDED}failed to launch uv sync: ")),
        "{error}"
    );
    assert!(
        error.message.contains("No such file or directory"),
        "{error}"
    );
    assert!(world.calls().is_empty());
}

#[test]
fn a_stand_in_command_needs_no_sync_and_no_project() {
    let world = World::new(UV);
    let script = common::standin::python(&world.home, "w.py", "print('{\"ok\": 1}')");
    let bridge = world.own(
        PythonBridge::for_test(&world.home)
            .with_repo_dir(world.scratch.dir.path().join("nowhere"))
            .with_worker_command(script, Vec::new())
            .without_serve(),
    );
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ok"], 1);
    assert!(world.calls().is_empty());
    assert!(!bridge.is_synced());
}

#[test]
fn a_bridge_is_one_bridge_to_every_thread_that_holds_it() {
    // The sync is the bridge's: a clone shares it, so two holders of one bridge never sync twice.
    let world = World::new(UV);
    let bridge = world.bridge();
    let other = bridge.clone();
    bridge.run_json(&probe(), PROMPT).unwrap();
    other.run_json(&probe(), PROMPT).unwrap();
    assert!(other.is_synced());
    let syncs = world
        .calls()
        .iter()
        .filter(|c| c.starts_with("sync "))
        .count();
    assert_eq!(syncs, 1);
}

#[test]
fn a_bridge_gives_uv_sync_five_minutes_unless_a_test_says_otherwise() {
    assert_eq!(arbor_core::python::SYNC_DEADLINE, Duration::from_secs(300));
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/python/mod.rs")).unwrap();
    // Both constructors start from that deadline: the app's and the tests'.
    assert_eq!(text.matches("sync_deadline: SYNC_DEADLINE,").count(), 2);
}

// --- a bridge made for a test starts the real worker only with stand-in tools around it ----------
//
// The real worker looks for `claude`, `codex` and `grok` on the `PATH` it is given, and a test's
// `PATH` ends with the one the test binary was started with, where the owner's own tools are. So
// a bridge made for a test refuses to start the real worker unless its home holds an executable
// of each name in `.local/bin`, which come first on that path. Everything here is a stand-in: the
// `uv` writes down each call it gets, and a decoy `claude` further along the path writes down if it
// is ever started.

/// What is in the home's `.local/bin` in place of one provider tool.
#[derive(Clone, Copy, Debug)]
enum Form {
    Missing,
    NotExecutable,
    Folder,
    BrokenLink,
}

const FORMS: [Form; 4] = [
    Form::Missing,
    Form::NotExecutable,
    Form::Folder,
    Form::BrokenLink,
];

/// Puts `form` of the tool `name` in the home's `.local/bin`.
fn put(world: &World, name: &str, form: Form) {
    let bin = world.home.join(".local/bin");
    let path = bin.join(name);
    match form {
        Form::Missing => {}
        Form::NotExecutable => fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap(),
        Form::Folder => fs::create_dir_all(&path).unwrap(),
        Form::BrokenLink => std::os::unix::fs::symlink(bin.join("no-such-tool"), &path).unwrap(),
    }
}

/// A folder with a decoy `claude` in it, which writes `decoy-started` into the scratch home if it
/// is ever run, and the `PATH` that has it first, then the home's own folder, then the system's.
fn decoy_path(world: &World) -> String {
    let decoys = world.scratch.dir.path().join("decoys");
    sh(
        &decoys,
        "claude",
        &format!(
            "echo started >> '{}'\nexit 1",
            world.home.join("decoy-started").display()
        ),
    );
    format!(
        "{}:{}:/usr/bin:/bin",
        decoys.display(),
        world.home.join(".local/bin").display()
    )
}

/// Every way a call starts a worker: what each says when the bridge refuses.
fn each_call(
    bridge: &PythonBridge,
) -> Vec<(
    &'static str,
    Result<serde_json::Value, arbor_core::ApiError>,
)> {
    let cancel = arbor_core::process::CancelToken::new();
    vec![
        ("run_json", bridge.run_json(&probe(), PROMPT)),
        (
            "run_json_with_stdin",
            bridge.run_json_with_stdin(&probe(), "{}", PROMPT),
        ),
        ("run_stream", bridge.run_stream(&probe(), &|_event| {})),
        (
            "run_stream_lines",
            bridge
                .run_stream_lines(&probe(), None, &cancel, &mut |_, _| {})
                .result,
        ),
        (
            "a call the serve worker would answer",
            bridge.run_json(&["list-models".to_string()], PROMPT),
        ),
    ]
}

#[test]
fn a_test_bridge_refuses_the_real_worker_unless_its_home_holds_a_stand_in_for_each_provider_tool() {
    for missing in CLIS {
        for form in FORMS {
            let world = World::bare(UV);
            for name in CLIS {
                if name != missing {
                    sh(&world.home.join(".local/bin"), name, "exit 1");
                }
            }
            put(&world, missing, form);
            let path = decoy_path(&world);
            // The serve worker is on: a call it answers would start `uv run … serve`.
            let bridge = world.own(
                PythonBridge::for_test(&world.home)
                    .with_repo_dir(&world.repo)
                    .with_env("PATH", &path),
            );
            let what = format!("{missing} as {form:?}");
            for (call, result) in each_call(&bridge) {
                let error = result.expect_err(&format!("{what}: {call} went through"));
                assert_eq!(error.kind, ErrorKind::Invalid, "{what}: {call}: {error}");
                // The message says where the stand-ins go and names only the one that is missing.
                let (_, tail) = error.message.split_once("missing: ").expect("a list");
                assert_eq!(tail, missing, "{what}: {call}: {error}");
                assert!(
                    error.message.contains(".local/bin") && error.message.contains("stand-in"),
                    "{what}: {call}: {error}"
                );
            }
            bridge.prewarm();
            std::thread::sleep(Duration::from_millis(200));
            assert!(world.calls().is_empty(), "{what}: `uv` was started");
            assert!(
                !world.home.join("decoy-started").exists(),
                "{what}: a `claude` was started"
            );
            assert!(!bridge.is_synced() && !bridge.has_serve_worker(), "{what}");
        }
    }
}

#[test]
fn a_test_bridge_with_none_of_the_stand_ins_names_all_three_and_the_refusal_is_not_remembered() {
    let world = World::bare(UV);
    let path = decoy_path(&world);
    let bridge = world.bridge().with_env("PATH", &path);
    let error = bridge.run_json(&probe(), PROMPT).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    for name in CLIS {
        assert!(error.message.contains(name), "{error}");
    }
    assert!(world.calls().is_empty());
    // A test that puts them there afterwards has a bridge that works: nothing was cached.
    for name in CLIS {
        sh(&world.home.join(".local/bin"), name, "exit 1");
    }
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ran"], true);
    assert!(!world.home.join("decoy-started").exists());
}

#[test]
fn a_test_bridge_with_a_stand_in_worker_command_needs_none_of_the_tools() {
    // No real worker starts, so there is nothing to guard.
    let world = World::bare(UV);
    let script = common::standin::python(&world.home, "w.py", "print('{\"ok\": 1}')");
    let bridge = world.own(
        PythonBridge::for_test(&world.home)
            .with_worker_command(script, Vec::new())
            .without_serve(),
    );
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ok"], 1);
}

// --- the stand-ins come first on every path a test bridge gives, whatever was set ----------------
//
// A test that sets `PATH` on a test bridge must not put a `claude` ahead of the stand-ins: the check
// that the stand-ins are there would pass, and the real worker would find the other one. So the
// home's `.local/bin` is always the first folder, and the `claude` found first is the stand-in. Only
// decoys are used here: a `claude` that writes `decoy-started` if it is ever run.

/// A `claude` stand-in that writes down it was run, in place of the one `World::new` makes.
fn recording_claude(world: &World) {
    sh(
        &world.home.join(".local/bin"),
        "claude",
        &format!(
            "echo started >> '{}'\nexit 1",
            world.home.join("stand-in-started").display()
        ),
    );
}

/// After a call that made `uv` or the worker run `claude`: the stand-in was run, and no decoy was.
fn assert_the_stand_in_ran_and_no_decoy(world: &World, what: &str) {
    assert!(
        !world.home.join("decoy-started").exists(),
        "{what}: a `claude` ahead of the stand-ins was started"
    );
    assert!(
        world.home.join("stand-in-started").exists(),
        "{what}: the stand-in `claude` was not the one that ran"
    );
}

#[test]
fn a_path_set_on_a_test_bridge_keeps_the_stand_ins_first_for_the_worker() {
    let uv = r#"
case "$1" in
  sync) exit 0 ;;
  run) claude >/dev/null 2>&1; echo '{"ran": true}' ;;
esac
"#;
    let world = World::new(uv);
    recording_claude(&world);
    let bridge = world.bridge().with_env("PATH", &decoy_path(&world));
    let value = bridge.run_json(&probe(), PROMPT).expect("worker call");
    assert_eq!(value["ran"], true);
    assert_the_stand_in_ran_and_no_decoy(&world, "the worker");
}

#[test]
fn a_path_set_on_a_test_bridge_keeps_the_stand_ins_first_for_uv_sync() {
    let uv = r#"
case "$1" in
  sync) claude >/dev/null 2>&1; exit 0 ;;
  run) echo '{"ran": true}' ;;
esac
"#;
    let world = World::new(uv);
    recording_claude(&world);
    let bridge = world.bridge().with_env("PATH", &decoy_path(&world));
    bridge.run_json(&probe(), PROMPT).expect("worker call");
    assert!(bridge.is_synced());
    assert_the_stand_in_ran_and_no_decoy(&world, "uv sync");
}

#[test]
fn a_path_set_on_a_test_bridge_keeps_the_stand_ins_first_for_the_serve_worker() {
    // `uv run … arbor-worker serve` becomes a server that runs `claude` and answers each request.
    let uv = r#"
home="${0%/*}/../.."
case "$1" in
  sync) exit 0 ;;
  run)
    for last; do :; done
    if [ "$last" = serve ]; then exec "$home/serve.py"; fi
    echo '{"ran": true}' ;;
esac
"#;
    let world = World::new(uv);
    recording_claude(&world);
    common::standin::python(
        &world.home,
        "serve.py",
        r#"
import json, subprocess, sys
subprocess.run(["claude"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for line in sys.stdin:
    request = json.loads(line)
    reply = {"id": request["id"], "exit": 0, "stdout": "{\"ran\": true}", "stderr": ""}
    sys.stdout.write(json.dumps(reply) + "\n")
    sys.stdout.flush()
"#,
    );
    // The serve worker is on, and `library-show` is one of the commands it answers.
    let bridge = world.own(
        PythonBridge::for_test(&world.home)
            .with_repo_dir(&world.repo)
            .with_env("PATH", &decoy_path(&world)),
    );
    let show = vec![
        "library-show".to_string(),
        "--root".to_string(),
        "/r".to_string(),
    ];
    let value = bridge.run_json(&show, PROMPT).expect("worker call");
    assert_eq!(value["ran"], true);
    assert!(bridge.has_serve_worker(), "the call went through `serve`");
    bridge.shutdown();
    assert_the_stand_in_ran_and_no_decoy(&world, "the serve worker");
}

/// The `PATH` each way of setting it gives the children of a test bridge, as `uv` saw it (for the
/// sync and for the worker): the home's `.local/bin` first and once, then what was set without it,
/// the empty entries dropped. Each row: the values set, in order, and what the children get.
#[test]
fn the_path_a_test_bridge_gives_every_child_starts_with_the_homes_stand_in_folder_whatever_was_set()
{
    let uv = r#"
home="${0%/*}/../.."
case "$1" in
  sync) echo "$PATH" > "$home/path-of-sync"; exit 0 ;;
  run) echo "$PATH" > "$home/path-of-run"; echo '{"ran": true}' ;;
esac
"#;
    let table: [(&[&str], &str); 8] = [
        (&["/usr/bin:/bin"], "BIN:/usr/bin:/bin"),
        (&["/nonexistent-folder"], "BIN:/nonexistent-folder"),
        (&[""], "BIN"),
        (&["::/x::"], "BIN:/x"),
        (&["/x:BIN:/y"], "BIN:/x:/y"),
        (&["BIN"], "BIN"),
        (&["/a", "/b"], "BIN:/b"),
        (&["/a:/b", "/c:BIN"], "BIN:/c"),
    ];
    for (set, expected) in table {
        let world = World::new(uv);
        let bin = world.home.join(".local/bin").display().to_string();
        let mut bridge = world.bridge();
        for value in set {
            bridge = bridge.with_env("PATH", &value.replace("BIN", &bin));
        }
        bridge.run_json(&probe(), PROMPT).expect("worker call");
        let expected = expected.replace("BIN", &bin);
        for name in ["path-of-sync", "path-of-run"] {
            let seen = fs::read_to_string(world.home.join(name)).unwrap();
            assert_eq!(seen.trim_end(), expected, "set {set:?}: {name}");
        }
    }
    // Set after the home was given, or before it, or not at all: the first folder is the same.
    let world = World::new(uv);
    let bin = world.home.join(".local/bin").display().to_string();
    let bridges = [
        (
            "home then path",
            world
                .bridge()
                .with_home(world.home.clone())
                .with_env("PATH", "/x"),
        ),
        (
            "path then home",
            world
                .bridge()
                .with_env("PATH", "/x")
                .with_home(world.home.clone()),
        ),
        ("no path set", world.bridge()),
    ];
    for (what, bridge) in bridges {
        let _ = fs::remove_file(world.home.join("path-of-run"));
        bridge.run_json(&probe(), PROMPT).expect("worker call");
        let seen = fs::read_to_string(world.home.join("path-of-run")).unwrap();
        assert!(
            seen.starts_with(&format!("{bin}:")) || seen.trim_end() == bin,
            "{what}: {seen}"
        );
        assert_eq!(seen.matches(&bin).count(), 1, "{what}: {seen}");
    }
}

// --- a call whose token is already cancelled starts nothing --------------------------------------

#[test]
fn a_streamed_call_whose_token_is_already_cancelled_starts_nothing_not_even_uv_sync() {
    let world = World::new(UV);
    let bridge = world.bridge();
    let token = arbor_core::process::CancelToken::new();
    token.cancel();
    for _ in 0..5 {
        let call = bridge.run_stream_lines(&probe(), None, &token, &mut |_, _| {});
        let error = call.result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
        assert_eq!(error.message, "worker cancelled: probe");
    }
    assert!(
        world.calls().is_empty(),
        "uv was started: {:?}",
        world.calls()
    );
    assert!(!bridge.is_synced());
}

// --- a cancelled call stops waiting for `uv sync`, and the sync goes on for the others -----------

/// A `uv` whose `sync` writes `sync-pid`, tells the test it started, waits to be let go, and then
/// writes `sync-ended` and works (or fails while `sync-fails` is there).
fn held_uv(started: &Fifo, release: &Fifo) -> String {
    UV.replace(
        "  sync)\n",
        &format!(
            "  sync)\n    echo $$ > \"$home/sync-pid\"\n    printf x > '{}'\n    read go < '{}'\n    : > \"$home/sync-ended\"\n",
            started.path().display(),
            release.path().display()
        ),
    )
}

type Streamed = std::sync::mpsc::Receiver<(
    Result<serde_json::Value, arbor_core::ApiError>,
    std::time::Instant,
)>;

/// A streamed call on a thread of its own. What it answered comes through the channel, with when
/// it came back.
fn stream_in_thread(bridge: &PythonBridge, token: &arbor_core::process::CancelToken) -> Streamed {
    let (send, receive) = std::sync::mpsc::channel();
    let (bridge, token) = (bridge.clone(), token.clone());
    std::thread::spawn(move || {
        let call = bridge.run_stream_lines(&probe(), None, &token, &mut |_, _| {});
        let _ = send.send((call.result, std::time::Instant::now()));
    });
    receive
}

fn syncs(world: &World) -> usize {
    world
        .calls()
        .iter()
        .filter(|c| c.starts_with("sync "))
        .count()
}

/// Waits for the sync to have worked: it ends on a thread of its own, after nobody is left.
fn wait_synced(bridge: &PythonBridge) {
    let start = std::time::Instant::now();
    while !bridge.is_synced() {
        assert!(start.elapsed() < PROMPT, "the sync never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How long a cancelled call may take to come back while the sync it waited for still runs.
const CANCEL_BACK: Duration = Duration::from_secs(2);

#[test]
fn a_streamed_call_that_started_the_sync_comes_back_cancelled_and_the_sync_goes_on() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let release = Fifo::new(held.dir.path(), "sync-release");
    let world = World::new(&held_uv(&started, &release));
    let bridge = world.bridge();
    let token = arbor_core::process::CancelToken::new();
    let call = stream_in_thread(&bridge, &token);
    started.wait(PROMPT);
    let cancelled = std::time::Instant::now();
    token.cancel();
    let (result, back) = call.recv_timeout(PROMPT).expect("the call came back");
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
    assert_eq!(error.message, "worker cancelled: probe");
    let took = back.duration_since(cancelled);
    assert!(took < CANCEL_BACK, "came back after {took:?}");
    // The sync is still running: it was not stopped, and the worker was never started.
    assert!(!bridge.is_synced());
    assert!(!world.home.join("sync-ended").exists());
    assert!(common::standin::pid_in(&world.home.join("sync-pid"))
        .is_some_and(common::standin::pid_exists));
    release.signal(PROMPT);
    wait_synced(&bridge);
    assert!(world.home.join("sync-ended").exists());
    assert_eq!(
        world.calls(),
        [format!("sync --project {}", world.project())]
    );
    // The next call finds the work done and starts no second sync.
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ran"], true);
    assert_eq!(syncs(&world), 1, "{:?}", world.calls());
    assert_eq!(world.calls().len(), 2);
}

#[test]
fn a_streamed_call_that_waits_for_another_callers_sync_comes_back_cancelled_and_that_caller_is_answered(
) {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let release = Fifo::new(held.dir.path(), "sync-release");
    let world = World::new(&held_uv(&started, &release));
    let bridge = world.bridge();
    let first = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&probe(), PROMPT))
    };
    started.wait(PROMPT);
    let token = arbor_core::process::CancelToken::new();
    let call = stream_in_thread(&bridge, &token);
    // The second call is waiting for the sync the first one started (the sync is held, so it can
    // do nothing else); the pause only gives it the time to get that far.
    std::thread::sleep(Duration::from_millis(300));
    let cancelled = std::time::Instant::now();
    token.cancel();
    let (result, back) = call.recv_timeout(PROMPT).expect("the call came back");
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
    assert_eq!(error.message, "worker cancelled: probe");
    let took = back.duration_since(cancelled);
    assert!(took < CANCEL_BACK, "came back after {took:?}");
    assert!(
        !first.is_finished(),
        "the other caller's sync was cut short"
    );
    release.signal(PROMPT);
    assert_eq!(first.join().unwrap().unwrap()["ran"], true);
    assert_eq!(syncs(&world), 1, "{:?}", world.calls());
    assert_eq!(world.calls().len(), 2, "the cancelled call ran the worker");
}

#[test]
fn after_a_cancelled_caller_and_a_failed_sync_the_next_call_tries_again_and_gets_its_own_outcome() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let release = Fifo::new(held.dir.path(), "sync-release");
    let world = World::new(&held_uv(&started, &release));
    world.mark("sync-fails");
    let bridge = world.bridge();
    let token = arbor_core::process::CancelToken::new();
    let call = stream_in_thread(&bridge, &token);
    started.wait(PROMPT);
    // A caller that does not cancel waits for the same attempt and shares its failure.
    let other = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&probe(), PROMPT))
    };
    std::thread::sleep(Duration::from_millis(300));
    token.cancel();
    let (result, _) = call.recv_timeout(PROMPT).expect("the call came back");
    assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
    release.signal(PROMPT);
    // The failure is the waiting caller's, not the cancelled one's: the cancel is not remembered.
    let error = other.join().unwrap().unwrap_err();
    assert_eq!(
        error.message,
        format!("{NEEDED}uv sync failed (exit 2): no solution found for the project")
    );
    assert!(!bridge.is_synced());
    // The next call runs the sync again, and now it works: nothing held it, nothing failed it.
    world.unmark("sync-fails");
    // A `uv` that no longer holds the sync back.
    sh(&world.home.join(".local/bin"), "uv", UV);
    assert_eq!(bridge.run_json(&probe(), PROMPT).unwrap()["ran"], true);
    assert!(bridge.is_synced());
    assert_eq!(syncs(&world), 2, "{:?}", world.calls());
}

/// How often the scenario of the next test runs in it. A `shutdown` that does not wait for uv
/// returns before the thread that kills uv has done it in about half the runs, so one round shows
/// it only sometimes.
const SHUTDOWN_ROUNDS: usize = 8;

#[test]
fn shutdown_returns_only_after_a_sync_nobody_waits_for_has_ended_and_its_children_are_gone() {
    for round in 0..SHUTDOWN_ROUNDS {
        let held = Scratch::new();
        let started = Fifo::new(held.dir.path(), "sync-started");
        // A sync that starts a child of its own and waits for it; the `zz)` line only swallows
        // the rest of `UV`'s own `sync` branch.
        let uv = UV.replace(
            "  sync)\n",
            &format!(
                "  sync)\n    sleep 60 &\n    echo $! > \"$home/sync-child\"\n    echo $$ > \"$home/sync-pid\"\n    printf x > '{}'\n    wait\n    exit 0 ;;\n  zz)\n",
                started.path().display()
            ),
        );
        let world = World::new(&uv);
        let bridge = world.bridge();
        let token = arbor_core::process::CancelToken::new();
        let call = stream_in_thread(&bridge, &token);
        started.wait(PROMPT);
        // The only caller leaves; the sync has nobody left.
        token.cancel();
        let (result, _) = call.recv_timeout(PROMPT).expect("the call came back");
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        let sync = common::standin::pid_in(&world.home.join("sync-pid")).expect("sync pid");
        let child = common::standin::pid_in(&world.home.join("sync-child")).expect("child pid");
        assert!(common::standin::pid_exists(sync) && common::standin::pid_exists(child));
        bridge.shutdown();
        // Not a moment later: when `shutdown` returns uv has been killed and waited for, so even
        // a process that is dead and not yet collected (which `pid_exists` finds) is not there.
        // Its child, killed in the same signal, is gone as soon as the kernel has finished it.
        assert!(
            !common::standin::pid_exists(sync),
            "round {round}: uv is still there"
        );
        assert!(
            common::standin::wait_until_dead(child, CHILD_GONE),
            "round {round}: its child is still there"
        );
        assert!(!bridge.is_synced());
    }
}

#[test]
fn shutdown_with_no_sync_running_adds_no_wait() {
    let world = World::new(UV);
    // Never used.
    let bridge = world.bridge();
    let start = std::time::Instant::now();
    bridge.shutdown();
    assert!(
        start.elapsed() < Duration::from_millis(250),
        "{:?}",
        start.elapsed()
    );
    // One that has worked.
    let bridge = world.bridge();
    bridge.run_json(&probe(), PROMPT).unwrap();
    let start = std::time::Instant::now();
    bridge.shutdown();
    assert!(
        start.elapsed() < Duration::from_millis(250),
        "{:?}",
        start.elapsed()
    );
}

/// The sync belongs to no call, but it does belong to the bridge: with every handle gone nobody
/// can use what it makes, and nobody is left to stop it.
#[test]
fn a_sync_nobody_waits_for_is_stopped_when_the_last_handle_of_its_bridge_goes() {
    let held = Scratch::new();
    let started = Fifo::new(held.dir.path(), "sync-started");
    let release = Fifo::new(held.dir.path(), "sync-release");
    let world = World::new(&held_uv(&started, &release));
    // Not kept by the world, which would hold a handle of its own to stop the bridge at the end.
    let bridge = PythonBridge::for_test(&world.home)
        .with_repo_dir(&world.repo)
        .without_serve();
    let token = arbor_core::process::CancelToken::new();
    let call = stream_in_thread(&bridge, &token);
    started.wait(PROMPT);
    token.cancel();
    let (result, _) = call.recv_timeout(PROMPT).expect("the call came back");
    assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
    let sync = common::standin::pid_in(&world.home.join("sync-pid")).expect("sync pid");
    assert!(common::standin::pid_exists(sync));
    drop(bridge);
    let gone = common::standin::wait_until_dead(sync, Duration::from_secs(5));
    if !gone {
        release.signal(PROMPT);
    }
    assert!(gone, "uv sync outlived every handle of its bridge");
}
