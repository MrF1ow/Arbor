//! The lock files in `.git/arbor-locks/` that the app and the Python worker share: `git.lock`,
//! `jobs-running` and `sync-owed`. Every library is made in the scratch folder, and every process
//! a test starts goes through the spawner.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arbor_core::events::WorkerEvent;
use arbor_core::job_hub::JobHub;
use arbor_core::job_scheduler::{Admit, JobKind, JobScope, JobTicket, LaunchSpec, SyncKind};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::process::{run, CancelToken, Command, End, Group, RunOptions};
use arbor_core::python::PythonBridge;
use arbor_core::repo_locks::{
    acquire_repo_lock, git_dir, jobs_running_marker_path, repo_lock_path, sync_owed_marker_exists,
    sync_owed_marker_path, wait_for_repo_lock_unless, RepoLock, RepoLockWait,
};
use arbor_core::{Git, LogWriter};
use common::real::Home;
use common::standin::{python, sh, Fifo};
use common::{
    assert_library_is_scratch, capture_log, child_command, child_root, fixed_clock, library_in,
    CollectSink, Scratch,
};

const LIMIT: Duration = Duration::from_secs(60);

/// A directory that looks like a git repository, in the scratch folder.
fn git_root(scratch: &Scratch, name: &str) -> PathBuf {
    let root = library_in(scratch, name);
    fs::create_dir_all(root.join(".git")).unwrap();
    root
}

/// Whether `git.lock` of `root` is free within a few seconds. One look is not enough: a lock
/// nothing in the test holds can look held for a moment, because a process another test thread
/// is starting has a copy of every open descriptor between its fork and its exec. A lock a child
/// keeps stays held for as long as the child lives, so it is still held when this gives up.
fn becomes_free(root: &Path, log: &LogWriter) -> bool {
    let start = Instant::now();
    matches!(
        acquire_repo_lock(root, log, || start.elapsed() > Duration::from_secs(10)),
        RepoLockWait::Held(_)
    )
}

fn hold(root: &Path, log: &LogWriter) -> RepoLock {
    match acquire_repo_lock(root, log, || false) {
        RepoLockWait::Held(lock) => lock,
        other => panic!("the lock was not taken: {other:?}"),
    }
}

/// What a waiter thread reports, in order: each time it looked and found the lock held, and how
/// its wait ended.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Looked,
    Returned(bool),
}

/// Waits for `git.lock` of `root` on a thread, as a launch does before it starts a worker. The
/// thread reports every look it takes at a held lock, so a test knows the waiter is waiting
/// without a sleep.
fn start_waiter(
    root: &Path,
    log: Arc<LogWriter>,
    stop: Arc<AtomicBool>,
) -> (Receiver<Seen>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let root = root.to_path_buf();
    let thread = std::thread::spawn(move || {
        let looked = tx.clone();
        let went_on = wait_for_repo_lock_unless(&root, &log, || {
            let _ = looked.send(Seen::Looked);
            stop.load(Ordering::SeqCst)
        });
        let _ = tx.send(Seen::Returned(went_on));
    });
    (rx, thread)
}

fn next(rx: &Receiver<Seen>) -> Seen {
    rx.recv_timeout(LIMIT).expect("the waiter reports")
}

/// The first thing the waiter says is that it looked and found the lock held. If it says it
/// returned first, the launch went on while another holder had the lock.
fn assert_waiting(rx: &Receiver<Seen>) {
    assert_eq!(
        next(rx),
        Seen::Looked,
        "the launch went on while another holder had git.lock"
    );
}

fn finish_waiter(rx: &Receiver<Seen>, thread: JoinHandle<()>) -> bool {
    loop {
        if let Seen::Returned(went_on) = next(rx) {
            thread.join().unwrap();
            return went_on;
        }
    }
}

#[test]
fn markers_live_in_the_git_dir_a_gitfile_points_to_like_the_worker_reads_them() {
    let scratch = Scratch::new();
    let base = library_in(&scratch, "gitfile");
    let real = base.join("main.git").join("worktrees").join("lib");
    fs::create_dir_all(&real).unwrap();
    let lib = base.join("lib");
    fs::create_dir_all(&lib).unwrap();

    // A worktree or submodule checkout: `.git` is a file naming the git dir.
    fs::write(lib.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
    assert_eq!(
        jobs_running_marker_path(&lib),
        Some(real.join("arbor-locks").join("jobs-running"))
    );
    // The repo lock the launch waits on is the file the worker's repo_lock flocks.
    assert_eq!(
        repo_lock_path(&lib),
        Some(real.join("arbor-locks").join("git.lock"))
    );

    // A relative gitdir resolves against the checkout.
    fs::write(lib.join(".git"), "gitdir: ../main.git/worktrees/lib\n").unwrap();
    let marker = sync_owed_marker_path(&lib).unwrap();
    assert_eq!(
        fs::canonicalize(marker.parent().unwrap().parent().unwrap()).unwrap(),
        fs::canonicalize(&real).unwrap()
    );
    assert_eq!(
        fs::canonicalize(git_dir(&lib).unwrap()).unwrap(),
        fs::canonicalize(&real).unwrap()
    );

    // A plain `.git` directory is unchanged; no `.git` means no markers.
    let plain = base.join("plain");
    fs::create_dir_all(plain.join(".git")).unwrap();
    assert_eq!(
        jobs_running_marker_path(&plain),
        Some(plain.join(".git").join("arbor-locks").join("jobs-running"))
    );
    assert_eq!(jobs_running_marker_path(&base.join("nothing")), None);
}

#[test]
fn a_cancel_ends_the_wait_for_a_repo_lock_another_holder_keeps() {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "lock-cancel");
    let (log, _lines) = capture_log();
    let holder = hold(&root, &log);

    let cancelled = Arc::new(AtomicBool::new(false));
    let (rx, waiter) = start_waiter(&root, log.clone(), cancelled.clone());
    assert_waiting(&rx);
    cancelled.store(true, Ordering::SeqCst);
    assert!(
        !finish_waiter(&rx, waiter),
        "a cancelled wait reports that it gave up"
    );

    // Without a cancel, the wait goes on once the holder lets go.
    let (rx, waiter) = start_waiter(&root, log, Arc::new(AtomicBool::new(false)));
    assert_waiting(&rx);
    drop(holder);
    assert!(finish_waiter(&rx, waiter));
}

#[test]
fn launch_waits_for_a_sync_that_holds_the_repo_lock_and_goes_on_once_it_is_released() {
    // v0.6.3's test of this timed the wait in milliseconds and failed now and then on a loaded
    // machine. This one states the claim: the wait looks at a held lock and does not return, and
    // returns when the holder lets go.
    let scratch = Scratch::new();
    let root = git_root(&scratch, "repo-lock-wait");
    let (log, _lines) = capture_log();
    let holder = hold(&root, &log);
    let (rx, waiter) = start_waiter(&root, log.clone(), Arc::new(AtomicBool::new(false)));

    assert_waiting(&rx);
    drop(holder);
    assert!(
        finish_waiter(&rx, waiter),
        "the launch goes on once the sync lets go"
    );

    // It only waits its turn: the lock is free again for the job's own commits.
    assert!(
        becomes_free(&root, &log),
        "the launch must not keep git.lock"
    );
}

#[test]
fn launch_creates_a_missing_lock_file_and_never_waits_for_a_folder_that_is_not_a_repo() {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "repo-lock-create");
    let (log, lines) = capture_log();
    assert!(wait_for_repo_lock_unless(&root, &log, || true));
    assert!(
        repo_lock_path(&root).unwrap().is_file(),
        "the worker flocks the same file"
    );

    let plain = library_in(&scratch, "repo-lock-plain");
    assert!(wait_for_repo_lock_unless(&plain, &log, || true));
    assert!(!plain.join(".git").exists());
    assert!(lines.lines().is_empty(), "{:?}", lines.lines());
}

// --- a process that holds git.lock -------------------------------------------------------------

/// A stand-in for the worker's commit: takes `git.lock` with `flock` as the worker does, writes
/// `jobs-running` with its own process id as the worker's neighbour (the app) would, says it is
/// ready, and then waits to be told to go.
const HOLDER: &str = r#"
import fcntl, os, sys
lock, marker, mode, ready, release = sys.argv[1:6]
if "lock" in mode:
    fd = os.open(lock, os.O_CREAT | os.O_RDWR, 0o644)
    fcntl.flock(fd, fcntl.LOCK_EX)
if "marker" in mode:
    with open(marker, "w") as f:
        f.write(str(os.getpid()) + "\n")
with open(ready, "w") as f:
    f.write("x")
with open(release) as f:
    f.read(1)
"#;

struct Holder {
    group: Group,
    release: Fifo,
    pid: u32,
}

impl Holder {
    /// Starts the stand-in on `root` and returns once it has done what `mode` says (`lock`,
    /// `marker`, or both words).
    fn start(scratch: &Scratch, root: &Path, mode: &str) -> Holder {
        let dir = scratch.dir.path().join("holder");
        let script = python(&dir, "holder.py", HOLDER);
        let ready = Fifo::new(&dir, "ready");
        let release = Fifo::new(&dir, "release");
        let lock = repo_lock_path(root).unwrap();
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let started = Command::new(&script)
            .arg(&lock)
            .arg(jobs_running_marker_path(root).unwrap())
            .arg(mode)
            .arg(ready.path())
            .arg(release.path())
            .start()
            .expect("the holder starts");
        ready.wait(LIMIT);
        Holder {
            pid: started.group.pid(),
            group: started.group,
            release,
        }
    }

    /// Lets the stand-in go and waits for it to end: its lock is gone with it.
    fn let_go(mut self) {
        self.release.signal(LIMIT);
        self.group.wait().unwrap();
    }
}

#[test]
fn a_python_process_that_holds_git_lock_and_wrote_jobs_running_keeps_the_launch_waiting_until_it_lets_go(
) {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "python-holds");
    let (log, _lines) = capture_log();
    let holder = Holder::start(&scratch, &root, "lock marker");
    let marker = jobs_running_marker_path(&root).unwrap();
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        holder.pid.to_string()
    );

    // The step a launch goes through before it starts a worker: the wait for git.lock.
    let (rx, waiter) = start_waiter(&root, log, Arc::new(AtomicBool::new(false)));
    assert_waiting(&rx);
    // The wait is for the lock, and leaves the marker alone: it still names the holder.
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        holder.pid.to_string()
    );

    holder.let_go();
    assert!(
        finish_waiter(&rx, waiter),
        "the launch goes on once the lock is free"
    );
}

#[test]
fn jobs_running_alone_naming_a_live_process_that_is_not_ours_does_not_hold_a_job_back() {
    // v0.6.3's behaviour, kept: `jobs-running` tells the Python worker to put off a sync, and
    // only the worker reads it. It is no lock between two apps: each app writes its own process
    // id over the other's and never looks whose it is. What makes a job wait for a commit or a
    // sync is `git.lock`, and nothing holds it here.
    let scratch = Scratch::new();
    let root = git_root(&scratch, "marker-alone");
    let (log, _lines) = capture_log();
    let holder = Holder::start(&scratch, &root, "marker");
    let marker = jobs_running_marker_path(&root).unwrap();
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        holder.pid.to_string()
    );
    let hub = JobHub::new(
        3,
        Arc::new(CollectSink::default()),
        log.clone(),
        fixed_clock(),
    );

    assert_eq!(
        hub.submit(job_ticket("a", &root), job_spec(&root)),
        Admit::Started,
        "the job waits for nothing: no one holds git.lock"
    );
    // The hub wrote its own process id over the other's, as it did in v0.6.3.
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        std::process::id().to_string()
    );

    // The other app writes its id again, after our submit, as it would when it starts its own
    // job: the launch's wait is for the lock, and the lock is free whoever's id the marker names.
    // A wait that honours the marker would look until `stop` ends it, which it does after a few
    // seconds, so a wrong wait fails this test and does not hang it.
    fs::write(&marker, format!("{}\n", holder.pid)).unwrap();
    let start = Instant::now();
    let looks = AtomicUsize::new(0);
    let went_on = wait_for_repo_lock_unless(&root, &log, || {
        looks.fetch_add(1, Ordering::SeqCst);
        start.elapsed() > Duration::from_secs(3)
    });
    assert_eq!(
        looks.load(Ordering::SeqCst),
        0,
        "the launch's wait looked again after finding git.lock free"
    );
    assert!(
        went_on,
        "the launch's wait gave up on a marker that is not a lock"
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        holder.pid.to_string(),
        "the wait leaves the marker alone"
    );

    // The last job's end removes the file, whoever wrote it last.
    hub.finish("a");
    assert!(!marker.exists());
    holder.let_go();
}

/// A job is admitted while a sync holds `git.lock`, and its marker is in place when `submit`
/// answers, before the launch waits for the lock. A committer that checks `jobs-running` under
/// the lock therefore either finished before the job started or sees the marker and puts its sync
/// off. Starting a job never waits for the lock itself: only the launch's wait does.
#[test]
fn the_marker_is_in_place_when_a_job_is_admitted_and_before_the_launch_waits_for_the_lock() {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "marker-first");
    let (log, _lines) = capture_log();
    let holder = Holder::start(&scratch, &root, "lock");
    let hub = JobHub::new(
        3,
        Arc::new(CollectSink::default()),
        log.clone(),
        fixed_clock(),
    );
    let marker = jobs_running_marker_path(&root).unwrap();
    assert!(!marker.exists());

    assert_eq!(
        hub.submit(job_ticket("a", &root), job_spec(&root)),
        Admit::Started,
        "admitting a job does not wait for git.lock"
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        std::process::id().to_string(),
        "the marker is not in place when the job is admitted"
    );

    let (rx, waiter) = start_waiter(&root, log, Arc::new(AtomicBool::new(false)));
    assert_waiting(&rx);
    assert!(
        marker.exists(),
        "the wait for the lock leaves the marker alone"
    );
    holder.let_go();
    assert!(finish_waiter(&rx, waiter));
    hub.finish("a");
    assert!(!marker.exists());
}

fn job_ticket(id: &str, root: &Path) -> JobTicket {
    JobTicket {
        id: id.to_string(),
        scope: JobScope::Class {
            root: root.to_string_lossy().into_owned(),
            course: "A".to_string(),
        },
        selected_at: 1,
        kind: JobKind::Update,
        trigger: JobTrigger::Manual,
    }
}

fn job_spec(root: &Path) -> LaunchSpec {
    LaunchSpec::Update {
        root: root.to_string_lossy().into_owned(),
        model: "m".to_string(),
        provider: "claude".to_string(),
        selections: Vec::new(),
        courses: vec!["A".to_string()],
        trigger: JobTrigger::Manual,
    }
}

#[test]
fn a_holder_that_is_killed_frees_git_lock_for_the_next_one() {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "killed-holder");
    let (log, _lines) = capture_log();
    let mut holder = Holder::start(&scratch, &root, "lock");
    assert!(
        matches!(
            acquire_repo_lock(&root, &log, || true),
            RepoLockWait::Cancelled
        ),
        "the lock is held while the process lives"
    );

    holder.group.kill_and_wait().unwrap();

    assert!(
        becomes_free(&root, &log),
        "the kernel frees a dead holder's lock"
    );
}

const SLEEPER: &str = r#"
import sys
with open(sys.argv[2], "w") as f:
    f.write("x")
with open(sys.argv[1]) as f:
    f.read(1)
"#;

#[test]
fn the_lock_descriptor_is_not_inherited_by_a_child_and_a_child_does_not_keep_the_lock() {
    let scratch = Scratch::new();
    let root = git_root(&scratch, "cloexec");
    let (log, _lines) = capture_log();
    let lock = hold(&root, &log);
    // The descriptor is close-on-exec: a copy in a child would keep the lock after we let go.
    // SAFETY: `fcntl` with F_GETFD reads the flags of a descriptor this test owns.
    let flags = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags, -1);
    assert_ne!(
        flags & libc::FD_CLOEXEC,
        0,
        "the lock's descriptor would reach a child"
    );

    // A child that is still running when the lock is let go does not keep it.
    let dir = scratch.dir.path().join("sleeper");
    let script = python(&dir, "sleeper.py", SLEEPER);
    let ready = Fifo::new(&dir, "ready");
    let release = Fifo::new(&dir, "release");
    let mut child = Command::new(&script)
        .arg(release.path())
        .arg(ready.path())
        .start()
        .unwrap();
    ready.wait(LIMIT);
    drop(lock);
    assert!(
        becomes_free(&root, &log),
        "a child kept the lock after its holder let go"
    );
    release.signal(LIMIT);
    child.group.wait().unwrap();
}

// --- two processes commit to one library --------------------------------------------------------

const COMMITS_FROM_THE_WORKER: usize = 6;

/// The process that takes `git.lock` as Core does, and commits under it, again and again until
/// the parent says stop. It only runs as the child of the test below.
#[test]
fn lock_fight_child_commits_under_git_lock() {
    let Some(root) = child_root() else { return };
    let library = root.parent().unwrap().join("library");
    let (log, _lines) = capture_log();
    let git = Git::for_test(&root, LIMIT);
    let mut made = 0;
    let started = Instant::now();
    // Tells the parent that this process is up. Opening a pipe for writing waits for its reader.
    fs::write(root.join("ready"), "x").unwrap();
    while made < 3 || !root.join("stop").exists() {
        // A parent that died without saying stop leaves no one to say it.
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "no stop from the parent"
        );
        let lock = hold(&library, &log);
        let name = format!("course/rust-{made}.txt");
        fs::write(library.join(&name), format!("{made}\n")).unwrap();
        let add = git
            .run(Some(&library), &["add"], &[OsStr::new(&name)])
            .unwrap();
        assert!(add.success(), "git add: {}", add.stderr_lossy());
        let commit = git
            .run(
                Some(&library),
                &[
                    "-c",
                    "user.name=Core",
                    "-c",
                    "user.email=core@example.invalid",
                    "commit",
                    "-q",
                    "-m",
                    "core commit",
                ],
                &[OsStr::new(&name)],
            )
            .unwrap();
        assert!(commit.success(), "git commit: {}", commit.stderr_lossy());
        drop(lock);
        made += 1;
    }
    println!("commits={made}");
}

/// Tells the second process to stop when the test ends, however it ends: one that fails would
/// otherwise leave it committing.
struct StopOnDrop(PathBuf);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "");
    }
}

/// Two processes commit to one library at the same time: the real Python worker (which takes
/// `git.lock` itself) and a second process that takes it as Core's `acquire_repo_lock` does. No
/// commit is lost and none fails. Without the lock on the second side they would meet on git's
/// own `index.lock`, and one of them would fail.
#[test]
fn commits_of_the_worker_and_of_a_process_that_takes_the_lock_as_core_does_take_turns() {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let root = library.root();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let ready = Fifo::new(&home.scratch.root, "ready");
    let git = Git::for_test(&home.scratch.root, LIMIT);
    let at = |args: &[&str]| {
        let out = git.run(Some(&library.root), args, &[]).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
        out
    };
    at(&["config", "user.name", "Setup"]);
    at(&["config", "user.email", "setup@example.invalid"]);
    at(&["add", "-A"]);
    at(&["commit", "-q", "-m", "setup"]);

    let stop = StopOnDrop(home.scratch.root.join("stop"));
    let child = child_command("lock_fight_child_commits_under_git_lock", &home.scratch);
    let second = std::thread::spawn(move || {
        run(child, RunOptions::new().deadline(Duration::from_secs(120))).expect("the child runs")
    });
    ready.wait(LIMIT);

    for n in 0..COMMITS_FROM_THE_WORKER {
        let name = format!("course/worker-{n}.txt");
        fs::write(library.root.join(&name), format!("{n}\n")).unwrap();
        let args: Vec<String> = [
            "commit-written",
            "--root",
            &root,
            "--message",
            "worker commit",
            "--no-sync",
            "--",
            &name,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut events = Vec::new();
        let call = bridge.run_stream_lines(&args, None, &CancelToken::new(), &mut |_, event| {
            events.push(event)
        });
        // A commit with `--no-sync` prints nothing when all goes well, which the bridge reports
        // as "no output". A failed one prints an error event and exits with 1.
        if let Err(error) = &call.result {
            assert!(
                error.message.starts_with("worker produced no output"),
                "the worker's commit {n} failed: {error}"
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, WorkerEvent::Error { .. })),
            "the worker's commit {n} failed: {events:?}"
        );
    }
    drop(stop);

    let done = second.join().unwrap();
    let stdout = String::from_utf8_lossy(&done.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&done.stderr).into_owned();
    let End::Exited(status) = done.end else {
        panic!("the second process did not end: {:?}", done.end);
    };
    assert!(
        status.success(),
        "the second process failed: {stdout}\n{stderr}"
    );
    // The test harness starts the line with the test's name, so the count is looked for inside it.
    let made: usize = stdout
        .split_once("commits=")
        .map(|(_, rest)| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .unwrap_or_else(|| panic!("the second process counted nothing: {stdout}"))
        .parse()
        .unwrap_or_else(|_| panic!("the second process counted nothing: {stdout}"));
    assert!(made >= 3);

    let counted = at(&["rev-list", "--count", "HEAD"]).stdout_lossy();
    assert_eq!(
        counted.trim().parse::<usize>().unwrap(),
        1 + COMMITS_FROM_THE_WORKER + made,
        "a commit was lost: {stdout}"
    );
    assert!(at(&["status", "--porcelain", "--untracked-files=no"])
        .stdout_lossy()
        .trim()
        .is_empty());
}

// --- the worker puts off its sync while a job of ours runs ---------------------------------------

/// A library that has a remote and syncs after every commit. With `peer_edit_and_slow_remote`, a
/// peer has since changed `Bio/course.md` and the remote takes 3 s to answer a fetch.
fn synced_library(
    scratch: &Scratch,
    bridge: &PythonBridge,
    name: &str,
    peer_edit_and_slow_remote: bool,
) -> PathBuf {
    let git = Git::for_test(&scratch.root, LIMIT);
    let at = |dir: &Path, args: &[&str]| {
        let out = git.run(Some(dir), args, &[]).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
        out.stdout_lossy().trim().to_string()
    };
    let lib = library_in(scratch, name);
    let remote = library_in(scratch, &format!("{name}-remote"));
    fs::create_dir_all(lib.join("Bio")).unwrap();
    fs::create_dir_all(lib.join(".arbor")).unwrap();
    at(&remote, &["init", "--bare", "-q", "-b", "main"]);
    at(&lib, &["init", "-q", "-b", "main"]);
    at(&lib, &["config", "user.name", "Me"]);
    at(&lib, &["config", "user.email", "me@example.invalid"]);
    fs::write(lib.join("Bio/course.md"), "# Bio v1\n").unwrap();
    fs::write(
        lib.join(".arbor/settings.json"),
        r#"{"sync_after_commit": true}"#,
    )
    .unwrap();
    at(&lib, &["add", "-A"]);
    at(&lib, &["commit", "-q", "-m", "init"]);
    let root = lib.to_string_lossy().into_owned();
    let args = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    bridge
        .run_json(
            &args(&[
                "sync",
                "--root",
                &root,
                "--set-remote",
                &remote.to_string_lossy(),
            ]),
            LIMIT,
        )
        .expect("the remote is set");
    bridge
        .run_json(&args(&["sync", "--root", &root]), LIMIT)
        .expect("the first sync");
    if peer_edit_and_slow_remote {
        let peer = library_in(scratch, &format!("{name}-peer"));
        at(&peer, &["clone", "-q", &remote.to_string_lossy(), "."]);
        at(&peer, &["config", "user.name", "Peer"]);
        at(&peer, &["config", "user.email", "peer@example.invalid"]);
        fs::write(peer.join("Bio/course.md"), "# Bio v2 from peer\n").unwrap();
        at(&peer, &["commit", "-qam", "peer edit"]);
        at(&peer, &["push", "-q", "origin", "main"]);
        let slow = sh(
            &scratch.dir.path().join("bin"),
            "slow-upload-pack.sh",
            "sleep 3\nexec git-upload-pack \"$@\"",
        );
        let remote_name = at(&lib, &["remote"]);
        at(
            &lib,
            &[
                "config",
                &format!("remote.{remote_name}.uploadpack"),
                &slow.to_string_lossy(),
            ],
        );
    }
    lib
}

/// A grading-style UI commit that syncs after it commits: the worker's lines it printed.
fn ui_commit(bridge: &PythonBridge, root: &Path, note: &str) -> Result<Vec<WorkerEvent>, String> {
    fs::write(root.join("Bio/notes.md"), note).unwrap();
    let root = root.to_string_lossy().into_owned();
    let args: Vec<String> = [
        "commit-written",
        "--root",
        &root,
        "--message",
        "ui: grade",
        "--",
        "Bio/notes.md",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let lines = std::sync::Mutex::new(Vec::new());
    bridge
        .run_stream(&args, &|event| lines.lock().unwrap().push(event))
        .map_err(|e| e.to_string())?;
    Ok(lines.into_inner().unwrap())
}

#[test]
fn the_real_worker_puts_off_its_sync_while_a_job_of_ours_runs_and_leaves_sync_owed() {
    let home = Home::new();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let root = synced_library(&home.scratch, &bridge, "defer", false);
    let (log, _lines) = capture_log();
    let hub = JobHub::new(
        3,
        Arc::new(CollectSink::default()),
        log.clone(),
        fixed_clock(),
    );
    assert_eq!(
        hub.submit(job_ticket("a", &root), job_spec(&root)),
        Admit::Started
    );
    assert!(jobs_running_marker_path(&root).unwrap().exists());
    assert!(wait_for_repo_lock_unless(&root, &log, || false));

    // A UI commit while the job runs: it commits, sees jobs-running and puts its sync off.
    let lines = ui_commit(&bridge, &root, "my note\n").expect("the commit");

    assert!(
        lines
            .iter()
            .any(|line| matches!(line, WorkerEvent::SyncDeferred { .. })),
        "{lines:?}"
    );
    assert!(sync_owed_marker_exists(&root));
    // The job ends: the hub reads sync-owed and runs the owed sync.
    let next = hub.finish("a");
    assert_eq!(
        next.syncs,
        vec![(root.to_string_lossy().into_owned(), SyncKind::Commit)]
    );
    assert!(home.cli_calls().is_empty());
}

#[test]
#[ignore = "needs uv, git and the Python worker; run with --ignored"]
fn real_worker_a_sync_already_running_finishes_before_the_job_starts() {
    let home = Home::new();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let lib = synced_library(&home.scratch, &bridge, "sync-first", true);
    let course = lib.join("Bio/course.md");
    let (log, _lines) = capture_log();
    let ui = {
        let (bridge, lib) = (bridge.clone(), lib.clone());
        std::thread::spawn(move || ui_commit(&bridge, &lib, "my note\n"))
    };
    // The committer's slow fetch is under way once it holds git.lock.
    while !matches!(
        acquire_repo_lock(&lib, &log, || true),
        RepoLockWait::Cancelled
    ) {
        std::thread::yield_now();
    }

    // The user presses Update: the hub admits the job and writes jobs-running, then the launch
    // waits for the committer's sync.
    let hub = JobHub::new(
        3,
        Arc::new(CollectSink::default()),
        log.clone(),
        fixed_clock(),
    );
    assert_eq!(
        hub.submit(job_ticket("a", &lib), job_spec(&lib)),
        Admit::Started
    );
    assert!(jobs_running_marker_path(&lib).unwrap().exists());
    assert!(wait_for_repo_lock_unless(&lib, &log, || false));

    let at_job_start = fs::read_to_string(&course).unwrap();
    let lines = ui.join().unwrap().expect("the committer");
    assert!(
        lines
            .iter()
            .any(|line| matches!(line, WorkerEvent::SyncDone { .. })),
        "the committer's sync ran: {lines:?}"
    );
    assert_eq!(
        fs::read_to_string(&course).unwrap(),
        at_job_start,
        "course.md changed while the job runs"
    );
    assert_eq!(
        at_job_start, "# Bio v2 from peer\n",
        "the sync landed before the job began"
    );
}

#[test]
#[ignore = "needs uv, git and the Python worker; run with --ignored"]
fn real_worker_a_committer_after_the_job_marker_defers_its_sync_to_the_jobs_end() {
    let home = Home::new();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let lib = synced_library(&home.scratch, &bridge, "job-first", true);
    let root = lib.to_string_lossy().into_owned();
    let course = lib.join("Bio/course.md");
    let (log, _lines) = capture_log();
    let hub = JobHub::new(
        3,
        Arc::new(CollectSink::default()),
        log.clone(),
        fixed_clock(),
    );
    assert_eq!(
        hub.submit(job_ticket("a", &lib), job_spec(&lib)),
        Admit::Started
    );
    assert!(wait_for_repo_lock_unless(&lib, &log, || false));
    let at_job_start = fs::read_to_string(&course).unwrap();

    // A UI commit while the job runs: it commits, sees jobs-running and defers.
    let lines = ui_commit(&bridge, &lib, "my note\n").expect("the committer");

    assert!(
        lines
            .iter()
            .any(|line| matches!(line, WorkerEvent::SyncDeferred { .. })),
        "{lines:?}"
    );
    assert!(sync_owed_marker_exists(&lib));
    assert_eq!(
        fs::read_to_string(&course).unwrap(),
        at_job_start,
        "course.md changed under the job"
    );
    // The job ends: the hub reads sync-owed and runs the owed sync.
    let next = hub.finish("a");
    assert_eq!(next.syncs, vec![(root, SyncKind::Commit)]);
}
