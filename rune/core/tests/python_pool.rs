//! The persistent `serve` worker, run against a stand-in that speaks its protocol. The first
//! tests are v0.6.3's tests of `worker_pool.rs` under their own names; the rest are the cases
//! v0.6.3 left to chance (a write sent twice, what the callers waiting behind a timeout get).

mod common;

use std::fs;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use arbor_core::process::Fleet;
use arbor_core::python::PythonBridge;
use arbor_core::{ApiError, ErrorKind, MemorySecretStore, SecretStore, Settings};
use common::standin::{
    is_own_child, python, thread_count, until_written, wait_until_dead, Bridges, Fifo,
};
use common::{child_root, run_in_child, Scratch};
use serde_json::Value;

const PROMPT: Duration = Duration::from_secs(20);

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

fn show() -> Vec<String> {
    args(&["library-show", "--root", "/r"])
}

fn grade() -> Vec<String> {
    args(&[
        "study-progress",
        "--root",
        "/r",
        "--course",
        "c",
        "grade",
        "--id",
        "1",
        "--result",
        "good",
        "--heading",
        "",
    ])
}

/// What every stand-in does first. A run as a one-shot prints `{"ok":"spawn"}`; a run as `serve`
/// writes down its process id, reads a line of JSON per request into `requests`, and makes each
/// one available to the loop that follows. It also tells a test that waits on a pipe named
/// `started` that it is up, and on one named `received` that a request has come in: only the
/// first server does that, and only when the test made the pipe, so the stand-in never waits for
/// a reader nobody started.
const PRELUDE: &str = r#"
import json, os, queue, stat, sys, threading, time
here = os.path.dirname(os.path.abspath(__file__))

def note(name, text):
    with open(os.path.join(here, name), "a") as f:
        f.write(text + "\n")

def answer(req, stdout="", exit_code=0, stderr=""):
    sys.stdout.write(json.dumps({"id": req["id"], "exit": exit_code, "stdout": stdout, "stderr": stderr}) + "\n")
    sys.stdout.flush()

def tell(pipe):
    path = os.path.join(here, pipe)
    if first_server and os.path.exists(path) and stat.S_ISFIFO(os.stat(path).st_mode):
        with open(path, "w") as f:
            f.write("x")

if "serve" not in sys.argv:
    note("oneshots", " ".join(sys.argv[1:]))
    print(json.dumps({"ok": "spawn"}))
    sys.exit(0)

first_server = not os.path.exists(os.path.join(here, "servers"))
note("servers", str(os.getpid()))
tell("started")
requests = queue.Queue()

def read():
    for line in sys.stdin.buffer:
        if not line.strip():
            continue
        req = json.loads(line)
        note("requests", str(os.getpid()) + " " + " ".join(req["argv"]))
        tell("received")
        requests.put(req)
    requests.put(None)

threading.Thread(target=read, daemon=True).start()

def serve(handle):
    while True:
        req = requests.get()
        if req is None:
            break
        handle(req)
"#;

struct World {
    /// Stopped when the test ends; a field is dropped in the order given, so before the scratch
    /// folder goes.
    bridges: Bridges,
    scratch: Scratch,
}

impl World {
    fn new() -> World {
        World {
            bridges: Bridges::default(),
            scratch: Scratch::new(),
        }
    }

    /// A bridge whose worker is the stand-in with this `body` after [`PRELUDE`].
    fn bridge(&self, body: &str) -> PythonBridge {
        let script = python(
            &self.scratch.root,
            "worker.py",
            &format!("{PRELUDE}\n{body}"),
        );
        self.bridges.keep(
            PythonBridge::for_test(&self.scratch.root).with_worker_command(script, Vec::new()),
        )
    }

    /// A bridge whose worker is exactly `script`, with no [`PRELUDE`]: for a server that does
    /// not read the way the prelude does.
    fn bridge_of(&self, script: &str) -> PythonBridge {
        let script = python(&self.scratch.root, "worker.py", script);
        self.bridges.keep(
            PythonBridge::for_test(&self.scratch.root).with_worker_command(script, Vec::new()),
        )
    }

    fn pipe(&self, name: &str) -> Fifo {
        Fifo::new(&self.scratch.root, name)
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.scratch.root.join(name))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn servers(&self) -> Vec<u32> {
        self.lines("servers")
            .iter()
            .map(|l| l.parse().unwrap())
            .collect()
    }

    /// The requests the stand-in got, as the arguments after the server's process id.
    fn requests(&self) -> Vec<String> {
        self.lines("requests")
            .iter()
            .map(|l| l.split_once(' ').map_or("", |(_, rest)| rest).to_string())
            .collect()
    }
}

/// A server that answers each request with its number.
const COUNTING: &str = r#"
serve(lambda req: (time.sleep(0.02), answer(req, '{"seq":%d}\n' % req["id"])))
"#;

fn seq(value: &Value) -> u64 {
    value["seq"].as_u64().unwrap()
}

// --- v0.6.3's pool tests, ported --------------------------------------------------------------

#[test]
fn pool_shutdown_refuses_new_requests() {
    let world = World::new();
    let bridge = world.bridge(COUNTING);
    bridge.shutdown();
    let error = bridge
        .run_json(&show(), Duration::from_secs(1))
        .unwrap_err();
    assert!(error.message.contains("worker pool shut down"), "{error}");
    assert_eq!(error.kind, ErrorKind::Busy);
    assert!(world.servers().is_empty(), "no server was started");
}

#[test]
fn pool_shutdown_during_request_does_not_respawn() {
    let world = World::new();
    let received = world.pipe("received");
    let bridge = world.bridge("serve(lambda req: time.sleep(600))");
    let thread = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&show(), Duration::from_secs(300)))
    };
    received.wait(PROMPT);
    bridge.shutdown();
    let error = thread.join().unwrap().unwrap_err();
    assert!(error.message.contains("worker pool shut down"), "{error}");
    assert!(!bridge.has_serve_worker());
    // The request that was cut short is not tried again on a new server, and the server is gone.
    assert_eq!(world.servers().len(), 1);
    assert!(wait_until_dead(world.servers()[0], Duration::from_secs(10)));
}

#[test]
fn pool_orders_concurrent_requests() {
    let world = World::new();
    let bridge = world.bridge(COUNTING);
    let handles: Vec<_> = (0..10)
        .map(|_| {
            let bridge = bridge.clone();
            std::thread::spawn(move || bridge.run_json(&show(), PROMPT).unwrap())
        })
        .collect();
    let mut ids: Vec<u64> = handles
        .into_iter()
        .map(|h| seq(&h.join().unwrap()))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=10).collect::<Vec<_>>());
    assert_eq!(world.servers().len(), 1, "ten requests, one server");
}

#[test]
fn pool_timeout_kills_server() {
    // A server that writes its pid down only after a pause, as one does on a busy machine: a
    // deadline shorter than that kills it before it wrote anything.
    let world = World::new();
    let bridge = world.bridge("serve(lambda req: time.sleep(600))");
    let script = world.scratch.root.join("worker.py");
    let text = fs::read_to_string(&script).unwrap().replace(
        "note(\"servers\", str(os.getpid()))",
        "time.sleep(0.5)\nnote(\"servers\", str(os.getpid()))",
    );
    fs::write(&script, text).unwrap();
    until_written(
        Duration::from_millis(200),
        || !world.servers().is_empty(),
        |deadline| {
            let _ = fs::remove_file(world.scratch.root.join("servers"));
            let error = bridge.run_json(&show(), deadline).unwrap_err();
            assert!(error.message.contains("timed out"), "{error}");
            assert!(
                error.message.starts_with(&format!(
                    "worker timed out after {}s: library-show (",
                    deadline.as_secs()
                )),
                "{error}"
            );
            assert!(error.message.ends_with("ms elapsed)"), "{error}");
            assert!(!bridge.has_serve_worker());
        },
    );
    assert!(wait_until_dead(world.servers()[0], Duration::from_secs(10)));
}

#[test]
fn pool_retries_read_after_crash() {
    let world = World::new();
    let bridge = world.bridge(
        r#"
def handle(req):
    if req["id"] == 1:
        os._exit(1)
    answer(req, '{"retry":true}\n')
serve(handle)
"#,
    );
    let value = bridge.run_json(&show(), PROMPT).unwrap();
    assert_eq!(value["retry"], true);
    assert_eq!(world.servers().len(), 2, "a new server answered");
}

#[test]
fn pool_does_not_retry_grade() {
    let world = World::new();
    let bridge = world.bridge("serve(lambda req: os._exit(1))");
    let error = bridge
        .run_json(&grade(), Duration::from_secs(2))
        .unwrap_err();
    assert!(error.message.contains("worker server"), "{error}");
    assert_eq!(error.message, "worker server exited");
    assert_eq!(world.requests().len(), 1, "the write was sent once");
}

#[test]
fn pool_exit_64_falls_back_to_spawn() {
    let world = World::new();
    let bridge = world.bridge(r#"serve(lambda req: answer(req, "", 64, "not serve-eligible"))"#);
    let value = bridge.run_json(&show(), PROMPT).unwrap();
    assert_eq!(value["ok"], "spawn");
    assert_eq!(world.lines("oneshots"), ["library-show --root /r"]);
}

// pool_real_python_serve_ten_concurrent is rewritten against the real worker in python_real.rs.
// skill_index_is_not_serve_eligible, serve_request_is_write_ignores_course_name_quiz and
// serve_eligible_matches_allow_list are rules, ported in python_rules.rs.

// --- a write is never sent twice --------------------------------------------------------------

/// Each kind of write, once, so each is checked to be sent exactly once whatever happens to the
/// server.
fn writes() -> Vec<(&'static str, Vec<String>)> {
    vec![
        (
            "append-card",
            args(&["append-card", "--root", "/r", "--course", "c"]),
        ),
        ("grade", grade()),
        (
            "quiz",
            args(&[
                "study-progress",
                "--root",
                "/r",
                "--course",
                "c",
                "quiz",
                "--id",
                "1",
                "--result",
                "wrong",
            ]),
        ),
    ]
}

#[test]
fn a_write_is_never_sent_twice_after_a_crash() {
    for (name, write) in writes() {
        let world = World::new();
        let bridge = world.bridge("serve(lambda req: os._exit(1))");
        let error = bridge.run_json(&write, PROMPT).unwrap_err();
        assert_eq!(error.message, "worker server exited", "{name}");
        assert_eq!(world.requests().len(), 1, "{name}: {:?}", world.requests());
        // The next call finds the dead server and starts another.
        let again = bridge
            .run_json(&show(), Duration::from_secs(2))
            .unwrap_err();
        assert_eq!(again.message, "worker server exited");
        assert_eq!(
            world.servers().len(),
            3,
            "{name}: the read ran on a fresh server, twice"
        );
    }
}

#[test]
fn a_write_is_never_sent_twice_after_a_timeout_and_the_next_call_gets_a_new_server() {
    for (name, write) in writes() {
        // The write has to have reached the server before the deadline for it to be cut short
        // there: how soon the server is up depends on the machine, so a deadline that passed
        // first is tried again, on a new world, with twice as long.
        let mut deadline = Duration::from_secs(1);
        let (world, bridge, error) = loop {
            let world = World::new();
            let bridge = world.bridge(
                r#"
def handle(req):
    if req["argv"][0] != "library-show":
        time.sleep(600)
    answer(req, '{"fresh":true}\n')
serve(handle)
"#,
            );
            let error = bridge.run_json(&write, deadline).unwrap_err();
            if !world.requests().is_empty() {
                break (world, bridge, error);
            }
            assert!(deadline < Duration::from_secs(60), "{name}: never reached");
            deadline *= 2;
        };
        assert!(
            error.message.starts_with(&format!(
                "worker timed out after {}s: {} (",
                deadline.as_secs(),
                write[0]
            )),
            "{name}: {error}"
        );
        assert_eq!(world.requests().len(), 1, "{name}: sent once, not again");
        let value = bridge.run_json(&show(), PROMPT).unwrap();
        assert_eq!(value["fresh"], true);
        let servers = world.servers();
        assert_eq!(servers.len(), 2, "{name}");
        assert!(
            wait_until_dead(servers[0], Duration::from_secs(10)),
            "{name}"
        );
    }
}

/// A timeout kills the server under every request waiting on it. The reads among them go again
/// on a new server; the write is reported as failed, though the server may have done it before
/// it was killed.
#[test]
fn a_timeout_ends_the_requests_waiting_behind_it_and_only_the_reads_among_them_go_again() {
    let world = World::new();
    let received = world.pipe("received");
    let bridge = world.bridge(
        r#"
held = os.path.join(here, "held")

def handle(req):
    # The first request this stand-in ever gets, on its first server, is never answered.
    if "--hold" in req["argv"] and not os.path.exists(held):
        open(held, "w").close()
        time.sleep(600)
    answer(req, json.dumps({"served": req["argv"]}) + "\n")

serve(handle)
"#,
    );
    let ask = |sub: Vec<String>, deadline: Duration| {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&sub, deadline))
    };
    let long = Duration::from_secs(300);
    // Each is waited for to reach the server before the next is sent, so all four are waiting
    // behind the first when the fifth, the one with the short deadline, is sent.
    let held = ask(args(&["library-show", "--root", "/held", "--hold"]), long);
    received.wait(PROMPT);
    let read_a = ask(args(&["library-show", "--root", "/a"]), long);
    received.wait(PROMPT);
    let write = ask(grade(), long);
    received.wait(PROMPT);
    let read_b = ask(args(&["list-models", "--provider", "codex"]), long);
    received.wait(PROMPT);
    let slow = ask(
        args(&["library-show", "--root", "/slow"]),
        // Long enough for a busy machine to hand it to the server first.
        Duration::from_secs(4),
    );
    received.wait(PROMPT);

    let slow: ApiError = slow.join().unwrap().unwrap_err();
    assert!(
        slow.message
            .starts_with("worker timed out after 4s: library-show ("),
        "{slow}"
    );
    let write: ApiError = write.join().unwrap().unwrap_err();
    assert_eq!(write.message, "worker server timed out");
    assert_eq!(write.kind, ErrorKind::Io);
    for (name, read, root) in [("held", held, "/held"), ("a", read_a, "/a")] {
        let value = read
            .join()
            .unwrap()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(value["served"][2], root, "{name}");
    }
    let value = read_b.join().unwrap().unwrap();
    assert_eq!(value["served"][0], "list-models");

    // The write reached the first server once and was not sent anywhere again; the reads that
    // were cut short ran again on the second server.
    let grades = world
        .requests()
        .iter()
        .filter(|r| r.starts_with("study-progress"))
        .count();
    assert_eq!(grades, 1);
    assert_eq!(world.servers().len(), 2);
    assert!(wait_until_dead(world.servers()[0], Duration::from_secs(10)));
}

// --- the server dies under more than one request ------------------------------------------------

#[test]
fn reads_that_lose_their_server_together_all_succeed_on_the_next_one() {
    let world = World::new();
    let received = world.pipe("received");
    // The first server takes three requests and dies; the next one answers.
    let bridge = world.bridge(
        r#"
count = 0
def handle(req):
    global count
    count += 1
    if first_server:
        if count == 3:
            os._exit(1)
        return
    answer(req, '{"again":true}\n')
serve(handle)
"#,
    );
    let handles: Vec<_> = (0..3)
        .map(|_| {
            let bridge = bridge.clone();
            let thread = std::thread::spawn(move || bridge.run_json(&show(), PROMPT));
            received.wait(PROMPT);
            thread
        })
        .collect();
    for handle in handles {
        assert_eq!(handle.join().unwrap().unwrap()["again"], true);
    }
    assert_eq!(
        world.servers().len(),
        2,
        "one replacement, not one per caller"
    );
}

// --- what is not served and what the server is not given ----------------------------------------

#[test]
fn a_command_that_is_not_served_or_that_carries_input_runs_as_a_one_shot_beside_the_server() {
    let world = World::new();
    let bridge = world.bridge(COUNTING);
    assert_eq!(
        bridge.run_json(&args(&["list-providers"]), PROMPT).unwrap()["ok"],
        "spawn"
    );
    assert_eq!(
        bridge
            .run_json(&args(&["sync", "--root", "/r"]), PROMPT)
            .unwrap()["ok"],
        "spawn"
    );
    assert_eq!(
        bridge.run_json_with_stdin(&show(), "{}", PROMPT).unwrap()["ok"],
        "spawn"
    );
    assert!(world.servers().is_empty(), "none of these started a server");
    assert_eq!(seq(&bridge.run_json(&show(), PROMPT).unwrap()), 1);
    assert_eq!(world.servers().len(), 1);
}

#[test]
fn the_server_gets_a_providers_key_in_the_request_and_never_in_its_own_environment() {
    let world = World::new();
    let bridge = world.bridge(
        r#"
own = sorted(k for k in os.environ if "KEY" in k or "ALLOW_REMOTE" in k or k == "CLAUDECODE")
exact = lambda req: req["env"].get("ARBOR_OPENAI_API_KEY") == "sk-test-arbor-not-a-real-key"
serve(lambda req: answer(req, json.dumps({"own": own, "request": req["env"], "key_is_exact": exact(req)}) + "\n"))
"#,
    );
    let store = MemorySecretStore::new();
    store
        .set("openai_api", "sk-test-arbor-not-a-real-key")
        .unwrap();
    connect(&bridge, &world, Arc::new(store), false);
    let value = bridge
        .run_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
        .unwrap();
    assert_eq!(value["own"], serde_json::json!([]));
    // The server got the key exactly as it is kept; the answer, which the call hides keys in,
    // has it as `***`.
    assert_eq!(value["key_is_exact"], true);
    assert_eq!(value["request"]["ARBOR_OPENAI_API_KEY"], "***");
    assert_eq!(value["request"]["ARBOR_ALLOW_REMOTE_API"], "1");
    // The same call with remote APIs blocked sends no key at all.
    connect(&bridge, &world, Arc::new(MemorySecretStore::new()), true);
    let value = bridge
        .run_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
        .unwrap();
    assert_eq!(value["request"], serde_json::json!({}));
}

fn connect(bridge: &PythonBridge, world: &World, store: Arc<dyn SecretStore>, block: bool) {
    use arbor_core::python::Links;
    use arbor_core::{Level, LogWriter};
    let log = LogWriter::open(&world.scratch.dirs(), Level::Info, common::fixed_clock());
    bridge.connect(Links {
        secrets: store,
        log,
        settings: Arc::new(Settings::default),
        clock: common::fixed_clock(),
        block_remote_api: block,
    });
}

// --- the server's answers ---------------------------------------------------------------------

#[test]
fn a_served_answer_that_fails_or_is_not_json_fails_like_a_one_shot_does() {
    let world = World::new();
    let bridge = world.bridge(
        r#"
def handle(req):
    root = req["argv"][2]
    if root == "/fails":
        answer(req, "", 2, "boom")
    elif root == "/text":
        answer(req, "not json\n")
    elif root == "/silent":
        answer(req, "", 0, "some words")
    elif root == "/garbage":
        sys.stdout.write("this is not an answer\n")
        sys.stdout.flush()
    else:
        answer(req, '{"fine":1}\n')
serve(handle)
"#,
    );
    let ask = |root: &str| bridge.run_json(&args(&["library-show", "--root", root]), PROMPT);
    assert_eq!(
        ask("/fails").unwrap_err().message,
        "worker failed to start (exit 2): boom"
    );
    assert!(ask("/text")
        .unwrap_err()
        .message
        .starts_with("invalid worker json: "));
    assert_eq!(
        ask("/silent").unwrap_err().message,
        "worker produced no output (stderr: some words)"
    );
    assert_eq!(ask("/ok").unwrap()["fine"], 1);
    // A line that is not an answer ends the server for everyone, and a read is tried once more.
    let garbage = ask("/garbage").unwrap_err();
    assert!(
        garbage.message.starts_with("worker server parse error: "),
        "{garbage}"
    );
    assert_eq!(
        ask("/ok").unwrap()["fine"],
        1,
        "and the next call has a new server"
    );
}

/// A healthy server's own answer is not a lost server, whatever words its text holds. What decides a
/// second try is that the server was lost (it ended, was stopped, or spoke nonsense), not what an
/// error says: an answer that fails and holds "worker server" leaves the server running and the
/// request sent once.
#[test]
fn an_answer_from_a_healthy_server_that_says_worker_server_does_not_stop_it_or_send_the_read_again()
{
    let world = World::new();
    let bridge = world.bridge(
        r#"
def handle(req):
    root = req["argv"][2]
    if root == "/says-so-in-text":
        answer(req, "worker server says hi\n")
    elif root == "/says-so-in-an-error":
        answer(req, "", 3, "worker server could not open the file")
    elif root == "/says-so-in-a-note":
        answer(req, "", 0, "worker server note")
    else:
        answer(req, '{"fine":1}\n')
serve(handle)
"#,
    );
    let ask = |root: &str| bridge.run_json(&args(&["library-show", "--root", root]), PROMPT);
    assert_eq!(ask("/ok").unwrap()["fine"], 1);
    let server = world.servers();
    assert_eq!(server.len(), 1);
    // (what the server is asked, what the failure must start with)
    let table = [
        ("/says-so-in-text", "invalid worker json: "),
        (
            "/says-so-in-an-error",
            "worker failed to start (exit 3): worker server could not open the file",
        ),
        (
            "/says-so-in-a-note",
            "worker produced no output (stderr: worker server note)",
        ),
    ];
    for (root, failure) in table {
        let before = world.requests().len();
        let error = ask(root).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{root}");
        assert!(error.message.starts_with(failure), "{root}: {error}");
        assert!(error.message.contains("worker server"), "{root}: {error}");
        assert_eq!(
            world.requests().len(),
            before + 1,
            "{root}: sent more than once"
        );
        assert_eq!(world.servers(), server, "{root}: the server was replaced");
    }
    // The same server is still there for the next request.
    assert_eq!(ask("/ok").unwrap()["fine"], 1);
    assert_eq!(world.servers(), server);
}

/// A server that prints what is not an answer is lost: the read is sent once more, to a new server,
/// and a write is not.
#[test]
fn a_server_that_prints_what_is_not_an_answer_is_lost_and_a_read_goes_to_a_new_server_a_write_does_not(
) {
    let world = World::new();
    let bridge = world.bridge(
        r#"
spoilt = os.path.join(here, "spoilt")

def handle(req):
    # The first server's first request gets a line that is not an answer.
    if first_server and not os.path.exists(spoilt):
        open(spoilt, "w").close()
        sys.stdout.write("this is not an answer\n")
        sys.stdout.flush()
        return
    answer(req, '{"fine":1}\n')
serve(handle)
"#,
    );
    assert_eq!(bridge.run_json(&show(), PROMPT).unwrap()["fine"], 1);
    assert_eq!(world.servers().len(), 2, "the read went to a new server");
    assert_eq!(world.requests().len(), 2, "and was sent a second time");

    let world = World::new();
    let bridge = world.bridge(
        r#"
def handle(req):
    sys.stdout.write("this is not an answer\n")
    sys.stdout.flush()
serve(handle)
"#,
    );
    let error = bridge.run_json(&grade(), PROMPT).unwrap_err();
    assert!(
        error.message.starts_with("worker server parse error: "),
        "{error}"
    );
    assert_eq!(world.requests().len(), 1, "a write is sent once");
}

// --- stopping and starting the server ---------------------------------------------------------

#[test]
fn shutdown_leaves_no_server_and_no_process_the_server_started() {
    let world = World::new();
    let bridge = world.bridge(
        r#"
import subprocess
child = subprocess.Popen(["sleep", "600"])
note("grandchildren", str(child.pid))
serve(lambda req: answer(req, '{"ok":true}\n'))
"#,
    );
    bridge.run_json(&show(), PROMPT).unwrap();
    assert!(bridge.has_serve_worker());
    bridge.shutdown();
    assert!(!bridge.has_serve_worker());
    let server = world.servers()[0];
    let child: u32 = world.lines("grandchildren")[0].parse().unwrap();
    assert!(wait_until_dead(server, Duration::from_secs(10)));
    assert!(wait_until_dead(child, Duration::from_secs(10)));
}

#[test]
fn a_quit_that_cannot_wait_for_any_thread_ends_the_serve_worker_by_the_fleet_alone() {
    let world = World::new();
    let bridge = world.bridge("serve(lambda req: answer(req, json.dumps({'ok': 'serve'})))");
    let fleet = Fleet::new();
    bridge.connect_fleet(fleet.clone());
    assert_eq!(bridge.run_json(&show(), PROMPT).unwrap()["ok"], "serve");
    let pid = world.servers()[0];
    assert!(is_own_child(pid), "{pid} is not a child of this test");
    // Entered, and not spared: only a commit or a sync under way is let run on.
    assert_eq!(fleet.counts(), (1, 0));
    // The bridge is told to stop and the fleet is closed; nothing waits for a thread of the
    // bridge's, which is all a quit that must return at once has.
    bridge.stop_unspared();
    assert!(fleet.close(PROMPT));
    assert!(
        wait_until_dead(pid, Duration::from_secs(10)),
        "the serve worker outlived the quit"
    );
    let next = bridge.run_json(&show(), PROMPT);
    bridge.shutdown();
    assert_eq!(next.unwrap_err().kind, ErrorKind::Busy);
}

#[test]
fn prewarm_starts_the_server_before_the_first_request() {
    let world = World::new();
    let started = world.pipe("started");
    let bridge = world.bridge(COUNTING);
    bridge.prewarm();
    started.wait(PROMPT);
    assert_eq!(world.servers().len(), 1);
    let value = bridge.run_json(&show(), PROMPT).unwrap();
    assert_eq!(seq(&value), 1);
    assert_eq!(
        world.servers().len(),
        1,
        "the request found the server it warmed"
    );
    bridge.shutdown();
}

// --- a request that cannot be written ------------------------------------------------------------
//
// The line of a request is written by a thread of the server's own, so a caller only queues it and
// its deadline covers the write. A server that stops reading holds back that thread and no caller.

/// What these stand-ins start with: a one-shot prints a line, and a server writes its process id
/// down. What they do next is up to the test.
const SERVER_HEAD: &str = r#"
import json, os, sys, time
here = os.path.dirname(os.path.abspath(__file__))

def note(name, text):
    with open(os.path.join(here, name), "a") as f:
        f.write(text + "\n")

def tell(pipe):
    with open(os.path.join(here, pipe), "w") as f:
        f.write("x")

if "serve" not in sys.argv:
    note("oneshots", " ".join(sys.argv[1:]))
    print(json.dumps({"ok": "spawn"}))
    sys.exit(0)

first = not os.path.exists(os.path.join(here, "servers"))
note("servers", str(os.getpid()))
"#;

/// A server that answers each request it reads with the first word of its arguments.
const ANSWER_LOOP: &str = r#"
for line in sys.stdin.buffer:
    if not line.strip():
        continue
    req = json.loads(line)
    note("requests", str(os.getpid()) + " " + " ".join(req["argv"])[:40])
    sys.stdout.write(json.dumps({"id": req["id"], "exit": 0, "stdout": json.dumps({"served": req["argv"][:1]}) + "\n", "stderr": ""}) + "\n")
    sys.stdout.flush()
"#;

/// Stops the bridge when a test ends, whatever way it ends, so a stand-in that waits is never left
/// behind by a test that failed.
struct StopOnDrop(PythonBridge);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn big_request() -> Vec<String> {
    args(&["library-show", "--root", &"x".repeat(1024 * 1024)])
}

#[test]
fn a_request_bigger_than_the_pipe_to_a_server_that_reads_nothing_ends_at_its_deadline_and_holds_nobody_up(
) {
    let world = World::new();
    let bridge = StopOnDrop(world.bridge_of(&format!("{SERVER_HEAD}\ntime.sleep(60)")));
    let (tx, rx) = mpsc::channel();
    let ask = |name: &'static str, sub: Vec<String>| {
        let (bridge, tx) = (bridge.0.clone(), tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((name, bridge.run_json(&sub, Duration::from_secs(1))));
        });
    };
    ask("big", big_request());
    // The big request is in the writer's hands, stuck, long before this: a small one comes
    // behind it, and must not wait for it.
    std::thread::sleep(Duration::from_millis(300));
    ask("small", show());
    let start = Instant::now();
    let mut answers = std::collections::HashMap::new();
    for _ in 0..2 {
        let (name, result) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("both calls end: a request that can't be written holds nobody up");
        answers.insert(name, result);
    }
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    let big: ApiError = answers.remove("big").unwrap().unwrap_err();
    assert_eq!(big.kind, ErrorKind::Io);
    assert!(
        big.message
            .starts_with("worker timed out after 1s: library-show ("),
        "{big}"
    );
    let small: ApiError = answers.remove("small").unwrap().unwrap_err();
    assert_eq!(small.kind, ErrorKind::Io);
    assert!(small.message.contains("timed out"), "{small}");
    // Each server it started is gone.
    for server in world.servers() {
        assert!(wait_until_dead(server, Duration::from_secs(10)), "{server}");
    }
}

#[test]
fn shutdown_is_as_quick_with_a_request_stuck_in_the_writer_as_without_one() {
    let world = World::new();
    let bridge = StopOnDrop(world.bridge_of(&format!("{SERVER_HEAD}\ntime.sleep(60)")));
    let stuck = {
        let bridge = bridge.0.clone();
        std::thread::spawn(move || bridge.run_json(&big_request(), Duration::from_secs(300)))
    };
    // The server is up (it wrote its pid down) before the request is given time to be stuck.
    let up = Instant::now();
    while world.servers().is_empty() {
        assert!(up.elapsed() < PROMPT, "the server never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(300));
    let begun = Instant::now();
    bridge.0.shutdown();
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "{:?}",
        begun.elapsed()
    );
    let error = stuck.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(error.message, "worker pool shut down");
    assert!(wait_until_dead(world.servers()[0], Duration::from_secs(10)));
}

/// The write that fails says so, in v0.6.3's words, and is not tried again. A request that was
/// waiting behind it gets what the callers of a dead server get: that the server exited, and a read
/// goes again on a new one.
#[test]
fn a_write_that_fails_says_so_and_is_not_retried_and_the_request_behind_it_goes_to_a_new_server() {
    let world = World::new();
    let received = world.pipe("received");
    let go = world.pipe("go");
    let bridge = StopOnDrop(world.bridge_of(&format!(
        r#"{SERVER_HEAD}
if first:
    os.read(0, 4096)
    tell("received")
    open(os.path.join(here, "go")).read()
    os.close(0)
    time.sleep(60)
    sys.exit(0)
{ANSWER_LOOP}"#
    )));
    let big = {
        let bridge = bridge.0.clone();
        std::thread::spawn(move || bridge.run_json(&big_request(), PROMPT))
    };
    // The server has taken the start of the big request and reads no more: the rest is stuck.
    received.wait(PROMPT);
    let small = {
        let bridge = bridge.0.clone();
        std::thread::spawn(move || {
            bridge.run_json(&args(&["library-show", "--root", "/b"]), PROMPT)
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    go.signal(PROMPT);
    let big: ApiError = big.join().unwrap().unwrap_err();
    assert_eq!(big.kind, ErrorKind::Io);
    assert!(
        big.message.starts_with("worker serve write failed: "),
        "{big}"
    );
    let small = small
        .join()
        .unwrap()
        .expect("the read went again on a new server");
    assert_eq!(small["served"][0], "library-show");
    assert_eq!(world.servers().len(), 2);
    assert_eq!(
        world.requests(),
        ["library-show --root /b"],
        "the request that failed to be written was not sent again"
    );
}

/// In a child of this test binary, which has no other threads of its own to come and go: runs
/// requests through a server, stops it, and says how many threads it has left over.
#[test]
fn scenario_the_threads_of_a_server_end_with_it() {
    let Some(root) = child_root() else { return };
    let script = python(&root, "worker.py", &format!("{SERVER_HEAD}\n{ANSWER_LOOP}"));
    let baseline = thread_count();
    let bridge = PythonBridge::for_test(&root).with_worker_command(script, Vec::new());
    for _ in 0..3 {
        assert_eq!(
            bridge.run_json(&show(), PROMPT).unwrap()["served"][0],
            "library-show"
        );
    }
    assert!(
        thread_count() > baseline,
        "the server has threads of its own"
    );
    bridge.shutdown();
    let start = Instant::now();
    while thread_count() > baseline && start.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(
        root.join("left"),
        (thread_count() - baseline.min(thread_count())).to_string(),
    )
    .unwrap();
}

#[test]
fn no_thread_of_a_stopped_server_is_left_over() {
    let world = World::new();
    let out = run_in_child(
        "scenario_the_threads_of_a_server_end_with_it",
        &world.scratch,
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(world.lines("left"), ["0"]);
}
