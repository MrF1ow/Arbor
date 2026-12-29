//! A commit or sync that a quit lets finish, against the real Python worker and real `git`, on a
//! library of the scratch folder: its remote is a bare repository beside it, and the provider
//! tools are the stand-ins the scratch home holds.
//!
//! What the worker does when nobody reads its output any more (the app has gone, and the pipe it
//! prints to is closed) is the question of the first tests: the git work is all done before the
//! worker prints anything, so a closed pipe can lose the report but not the commit.

mod common;
mod core_support;

use std::path::{Path, PathBuf};
use std::process::Command as Git;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::Mutex;
use std::time::Duration;

use arbor_core::job_args::commit_written_args;
use arbor_core::process::{Fleet, StartStage};
use arbor_core::python::PythonBridge;
use common::real::{Home, Library};
use common::standin::{sh, KillFleetOnDrop};
use core_support::{until, WAIT};

const PROMPT: Duration = Duration::from_secs(120);

/// The files of the scratch course, as the worker's `commit-written` is given them.
const PATHS: [&str; 4] = [
    "course/arbor-course.json",
    "course/study/flashcards.json",
    "course/digests/x.md",
    "course/sources/s.txt",
];

fn git(home: &Home, root: &Path, args: &[&str]) -> String {
    let out = Git::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        // The scratch home holds no git configuration, so the owner's is never read.
        .env("HOME", &home.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_args(library: &Library) -> Vec<String> {
    let paths: Vec<String> = PATHS.iter().map(|p| p.to_string()).collect();
    commit_written_args(&library.root(), "Add the lecture", false, &paths)
}

/// The real worker, run by a script that gives it a pipe with no reader: the script's own output
/// pipe is closed (a `true` that ends at once reads it), as the app's is when the app has gone.
/// The worker's exit status and its error text are written beside the script.
fn worker_with_no_reader(home: &Home) -> (PathBuf, PathBuf, PathBuf) {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python");
    let project = project.canonicalize().unwrap();
    let dir = home.scratch.dir.path().join("bin");
    let (status, stderr) = (
        home.scratch.dir.path().join("worker-status"),
        home.scratch.dir.path().join("worker-stderr"),
    );
    let script = sh(
        &dir,
        "worker-with-no-reader",
        &format!(
            "{{ uv run --project '{}' arbor-worker \"$@\"; echo $? > '{}'; }} 2> '{}' | true",
            project.display(),
            status.display(),
            stderr.display()
        ),
    );
    (script, status, stderr)
}

#[test]
fn a_commit_whose_output_nobody_reads_is_whole_when_the_worker_ends() {
    let home = Home::new();
    let library = home.library();
    let (script, status, stderr) = worker_with_no_reader(&home);
    let bridge = PythonBridge::for_test(&home.home)
        .without_serve()
        .with_worker_command(script, Vec::new());
    // The answer never arrives: the pipe had no reader. What matters is on disk.
    let answer = bridge.run_json(&commit_args(&library), PROMPT);
    assert!(answer.is_err(), "{answer:?}");
    assert!(
        until(WAIT, || status.exists()),
        "the worker never ended: {}",
        std::fs::read_to_string(&stderr).unwrap_or_default()
    );
    let log = git(&home, &library.root, &["log", "--format=%s"]);
    assert_eq!(log, "Add the lecture");
    let untracked_or_changed = git(
        &home,
        &library.root,
        &["status", "--porcelain", "--", "course"],
    );
    assert_eq!(
        untracked_or_changed, "",
        "the commit left the library unclean"
    );
    assert!(home.cli_calls().is_empty(), "{:?}", home.cli_calls());
}

#[test]
fn a_real_commit_that_a_quit_finds_under_way_is_not_cut_short() {
    let home = Home::new();
    let library = home.library();
    let fleet = Fleet::new();
    let _ends_children = KillFleetOnDrop(fleet.clone());
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    bridge.connect_fleet(fleet.clone());
    let args = commit_args(&library);
    let calling = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&args, PROMPT))
    };
    // The worker is entered as a commit under way; the quit comes while it runs.
    assert!(until(WAIT, || fleet.counts() == (1, 1)));
    bridge.stop_unspared();
    assert!(fleet.close(Duration::from_secs(5)));
    assert_eq!(fleet.counts(), (1, 1));
    let answer = calling.join().unwrap();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(
        git(&home, &library.root, &["log", "--format=%s"]),
        "Add the lecture"
    );
    assert_eq!(
        git(
            &home,
            &library.root,
            &["status", "--porcelain", "--", "course"]
        ),
        ""
    );
    assert_eq!(fleet.counts(), (0, 0));
}

/// A bare repository beside the library, made its `arbor` remote, which is the name the worker syncs with, with the library's commit on it.
fn library_with_a_remote(home: &Home, library: &Library) -> PathBuf {
    let remote = home.scratch.dir.path().join("remote.git");
    let made = Git::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .env("HOME", &home.home)
        .status()
        .expect("git runs");
    assert!(made.success());
    git(
        home,
        &library.root,
        &["remote", "add", "arbor", &remote.display().to_string()],
    );
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    bridge
        .run_json(&commit_args(library), PROMPT)
        .expect("the first commit");
    remote
}

#[test]
fn a_sync_whose_output_nobody_reads_has_pushed_when_the_worker_ends() {
    let home = Home::new();
    let library = home.library();
    let remote = library_with_a_remote(&home, &library);
    let (script, status, stderr) = worker_with_no_reader(&home);
    let bridge = PythonBridge::for_test(&home.home)
        .without_serve()
        .with_worker_command(script, Vec::new());
    let args = vec!["sync".to_string(), "--root".to_string(), library.root()];
    let _ = bridge.run_json(&args, PROMPT);
    assert!(
        until(WAIT, || status.exists()),
        "the worker never ended: {}",
        std::fs::read_to_string(&stderr).unwrap_or_default()
    );
    let pushed = git(&home, &remote, &["log", "--all", "--format=%s"]);
    assert_eq!(pushed, "Add the lecture");
}

#[test]
fn a_real_sync_that_a_quit_finds_under_way_is_not_cut_short() {
    let home = Home::new();
    let library = home.library();
    let remote = library_with_a_remote(&home, &library);
    let fleet = Fleet::new();
    let _ends_children = KillFleetOnDrop(fleet.clone());
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    bridge.connect_fleet(fleet.clone());
    let args = vec!["sync".to_string(), "--root".to_string(), library.root()];
    let calling = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&args, PROMPT))
    };
    assert!(until(WAIT, || fleet.counts() == (1, 1)));
    bridge.stop_unspared();
    assert!(fleet.close(Duration::from_secs(5)));
    let answer = calling.join().unwrap();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(
        git(&home, &remote, &["log", "--all", "--format=%s"]),
        "Add the lecture"
    );
}

/// The sync is under way from the look at the library's remote on: the quit comes while the first
/// `git` of that look is being made.
#[test]
fn a_real_sync_whose_remote_a_quit_finds_being_looked_at_is_not_cut_short() {
    let home = Home::new();
    let library = home.library();
    let remote = library_with_a_remote(&home, &library);
    let fleet = Fleet::new();
    let _ends_children = KillFleetOnDrop(fleet.clone());
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    // `uv sync` is a start of its own: done before the hold, so the look's `git` is the next one.
    let show = vec![
        "sync".to_string(),
        "--root".to_string(),
        library.root(),
        "--show".to_string(),
    ];
    bridge.run_json(&show, PROMPT).expect("the worker is ready");
    bridge.connect_fleet(fleet.clone());
    let (held_tx, held_rx) = channel();
    let (make_tx, make_rx) = channel::<()>();
    let make_rx = Mutex::new(make_rx);
    let seen = AtomicBool::new(false);
    fleet.on_start(move |stage| {
        if stage == StartStage::Making && !seen.swap(true, Ordering::SeqCst) {
            let _ = held_tx.send(());
            let _ = make_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    let args = vec!["sync".to_string(), "--root".to_string(), library.root()];
    let calling = {
        let bridge = bridge.clone();
        std::thread::spawn(move || bridge.run_json(&args, PROMPT))
    };
    held_rx.recv_timeout(WAIT).unwrap();
    bridge.stop_unspared();
    assert!(fleet.close(Duration::from_secs(5)));
    make_tx.send(()).unwrap();
    let answer = calling.join().unwrap();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(
        git(&home, &remote, &["log", "--all", "--format=%s"]),
        "Add the lecture"
    );
}
