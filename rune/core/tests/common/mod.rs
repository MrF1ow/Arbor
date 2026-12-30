//! Shared by Core's integration tests (and the rows that extend them).
//!
//! A test never touches the real home folder: [`Scratch`] makes a folder tree of its own, and
//! [`run_in_child`] runs a scenario in a child process of the test binary whose `HOME` is an
//! empty decoy folder, so a Core that found its files through `HOME` instead of its
//! [`AppDirs`] leaves them in the decoy, where [`Scratch::assert_decoy_empty`] sees them.
#![allow(dead_code)]

pub mod api_values;
pub mod awkward;
pub mod dictation;
pub mod fds;
pub mod files;
pub mod import_world;
pub mod log_pipe;
pub mod real;
pub mod scratch_home;
pub mod second_process;
pub mod source;
pub mod standin;
pub mod write_lock;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::events::{CoreEvent, EventSink};
use arbor_core::log::LogOutput;
use arbor_core::{
    CoreConfig, FixedClock, Level, LogWriter, MainThread, MemorySecretStore, Notifier,
    PythonBridge, Timings,
};
use chrono::{DateTime, TimeZone, Utc};
use rune_core::dirs::AppDirs;
use tempfile::TempDir;

pub const APP_ID: &str = "com.arbor.app";
/// Set in the child process of [`run_in_child`]: the scratch folder it works in.
pub const CHILD_ROOT_ENV: &str = "ARBOR_CORE_TEST_CHILD_ROOT";

/// What a library a test makes has in its own git config so that no commit starts `git
/// maintenance run --auto --detach`: that makes and removes files in `.git` while a test reads the
/// tree. It is the library's config and not a global one, so Core's own git calls, their
/// environment and the libraries Core makes are as they are, and the scratch `HOME` holds nothing
/// of it.
pub const NO_BACKGROUND_GIT: &str =
    "[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n\tautoDetach = false\n";

/// Puts [`NO_BACKGROUND_GIT`] in the config of the library at `root`, after what is there.
pub fn stop_background_git(root: &Path) {
    use std::io::Write;
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git").join("config"))
        .unwrap();
    config.write_all(NO_BACKGROUND_GIT.as_bytes()).unwrap();
}

/// A scratch folder with the pieces of a Core run in it. Dropping it deletes everything.
pub struct Scratch {
    pub dir: TempDir,
    /// The folder `AppDirs` puts everything under.
    pub root: PathBuf,
    /// An empty folder a child process gets as its `HOME`.
    pub decoy_home: PathBuf,
}

impl Scratch {
    pub fn new() -> Scratch {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let root = dir.path().join("app-root");
        let decoy_home = dir.path().join("decoy-home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&decoy_home).unwrap();
        Scratch {
            dir,
            root,
            decoy_home,
        }
    }

    pub fn dirs(&self) -> AppDirs {
        AppDirs::rooted(&self.root, APP_ID)
    }

    pub fn log_path(&self) -> PathBuf {
        self.dirs().logs().join("arbor-rune.log")
    }

    pub fn assert_decoy_empty(&self) {
        let found: Vec<_> = fs::read_dir(&self.decoy_home)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(found.is_empty(), "the decoy HOME was written to: {found:?}");
    }
}

/// A library folder of its own inside the scratch folder. Every test that touches library files
/// makes its libraries here: the path is checked to be under the scratch folder and nowhere near
/// the real home, so a mistake in a test can't reach a real library.
pub fn library_in(scratch: &Scratch, name: &str) -> PathBuf {
    let path = scratch.dir.path().join("libraries").join(name);
    fs::create_dir_all(&path).unwrap();
    assert_library_is_scratch(scratch, &path);
    path
}

/// A folder outside the library, with an empty file in it (the one a database would be made in),
/// and a link to what is in it
/// where the library keeps `at` (`.arbor` itself, or a file in it): what a library someone else
/// shaped can do to steer Core's work out of it. Returns the folder outside, for [`tree_of`].
pub fn link_out(scratch: &Scratch, root: &Path, at: &str) -> PathBuf {
    let outside = scratch
        .dir
        .path()
        .join(format!("outside-{}", at.replace(['.', '/'], "_")));
    fs::create_dir_all(&outside).unwrap();
    let victim = outside.join("victim");
    fs::write(&victim, "").unwrap();
    let place = root.join(at);
    fs::create_dir_all(place.parent().unwrap()).unwrap();
    let target = if at == ".arbor" { &outside } else { &victim };
    std::os::unix::fs::symlink(target, &place).unwrap();
    outside
}

/// Every file under `dir` with its bytes, by name, and every folder: what a test compares to see
/// that nothing was made, changed or removed there.
pub fn tree_of(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    fn walk(dir: &Path, base: &Path, into: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(base).unwrap().to_path_buf();
            if path.is_dir() {
                into.push((name, None));
                walk(&path, base, into);
            } else {
                into.push((name, Some(fs::read(&path).unwrap())));
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

/// `path` with `suffix` written after its text (`"/"` for a trailing slash): another spelling of
/// the same folder. Tests that work on libraries make no path of their own; this is how one
/// gets a spelling that is not what `join` gives.
pub fn spelled(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

/// Fails unless `path` lies inside `scratch`'s folder and outside the real home. Both sides are
/// resolved, so a link or `..` can't hide a way out.
pub fn assert_library_is_scratch(scratch: &Scratch, path: &Path) {
    let inside = fs::canonicalize(scratch.dir.path()).unwrap();
    let found = fs::canonicalize(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        found.starts_with(&inside),
        "a test library lies outside the scratch folder: {}",
        found.display()
    );
    if let Some(real) = std::env::var_os(scratch_home::REAL_HOME_VAR) {
        // Compared as written: the real home is never looked at on disk.
        let real = PathBuf::from(real);
        assert!(
            !real.starts_with(&found),
            "a test library is the real home or a folder above it: {}",
            found.display()
        );
    }
}

/// A writer that keeps every line it is given.
#[derive(Clone, Default)]
pub struct LogLines(pub Arc<Mutex<Vec<String>>>);

impl LogLines {
    pub fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl LogOutput for LogLines {
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        self.0.lock().unwrap().push(line.to_string());
        Ok(())
    }
}

/// A log writer that keeps its lines in memory, and the lines.
pub fn capture_log() -> (Arc<LogWriter>, LogLines) {
    let lines = LogLines::default();
    let log = LogWriter::with_output(
        Ok(Box::new(lines.clone())),
        "the test log",
        Level::Debug,
        fixed_clock(),
        Box::new(|_| {}),
    );
    (log, lines)
}

/// A time the tests agree on.
pub fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 10, 11, 12).unwrap() + chrono::Duration::milliseconds(345)
}

pub fn fixed_clock() -> Arc<FixedClock> {
    Arc::new(FixedClock(fixed_time()))
}

/// Keeps every event it is sent.
#[derive(Default)]
pub struct CollectSink(Mutex<Vec<CoreEvent>>);

impl CollectSink {
    pub fn events(&self) -> Vec<CoreEvent> {
        self.0.lock().unwrap().clone()
    }
}

impl EventSink for CollectSink {
    fn send(&self, ev: CoreEvent) {
        self.0.lock().unwrap().push(ev);
    }
}

/// Keeps every notification it is asked to show.
#[derive(Default)]
pub struct RecordingNotifier(pub Mutex<Vec<(String, String)>>);

impl Notifier for RecordingNotifier {
    fn notify(&self, title: &str, body: &str) {
        self.0
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
    }
}

/// A `CoreConfig` made only of test pieces, with every folder under `scratch`.
pub fn test_config(scratch: &Scratch, sink: Arc<dyn EventSink>) -> CoreConfig {
    CoreConfig {
        dirs: scratch.dirs(),
        secrets: Arc::new(MemorySecretStore::new()),
        sink,
        notifier: Arc::new(RecordingNotifier::default()),
        main: MainThread::inline(),
        python: PythonBridge::for_test(&scratch.decoy_home),
        quit_grace: Duration::from_millis(100),
        timings: Timings::fast(),
        clock: fixed_clock(),
        block_remote_api: true,
    }
}

/// The scratch folder a child process works in, or `None` in the parent. A scenario test starts
/// with `let Some(root) = child_root() else { return };`.
pub fn child_root() -> Option<PathBuf> {
    std::env::var_os(CHILD_ROOT_ENV).map(PathBuf::from)
}

/// Runs the test named `test` of this binary in a child process whose `HOME` is the scratch's
/// decoy folder and whose scratch root is `scratch.root`.
pub fn run_in_child(test: &str, scratch: &Scratch, extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(std::env::current_exe().expect("the test binary"));
    cmd.args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("HOME", &scratch.decoy_home)
        .env(CHILD_ROOT_ENV, &scratch.root)
        .env_remove("RUNE_DIRS_ROOT");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("the child process starts")
}

/// The command that runs the test named `test` of this binary in a child process of its own,
/// started through the spawner, with the decoy folder as its `HOME` and `scratch.root` as its
/// scratch root: for a test that runs a scenario in the child while the parent does something else.
pub fn child_command(test: &str, scratch: &Scratch) -> arbor_core::process::Command {
    arbor_core::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("HOME", &scratch.decoy_home)
        .env(CHILD_ROOT_ENV, &scratch.root)
        .env_remove("RUNE_DIRS_ROOT")
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// How a child ended: `status` is `None` when it was still running after `limit` and was killed.
pub struct ChildEnd {
    pub status: Option<ExitStatus>,
    pub stdout: String,
}

/// Like [`run_in_child`], but the reader of the child's stderr is closed, so every write of the
/// child to stderr fails. The child waits for [`wait_for_go`] before it starts, so none of its
/// writes can land before the pipe is closed.
pub fn run_in_child_with_stderr_closed(test: &str, scratch: &Scratch, limit: Duration) -> ChildEnd {
    let mut child = Command::new(std::env::current_exe().expect("the test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("HOME", &scratch.decoy_home)
        .env(CHILD_ROOT_ENV, &scratch.root)
        .env_remove("RUNE_DIRS_ROOT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the child process starts");
    drop(child.stderr.take());
    fs::write(scratch.root.join(GO_FILE), "").unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > limit {
            // Our own child, by handle.
            child.kill().unwrap();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        std::io::Read::read_to_string(&mut out, &mut stdout).unwrap();
    }
    ChildEnd { status, stdout }
}

const GO_FILE: &str = "go";

/// In a child of [`run_in_child_with_stderr_closed`]: waits until its stderr is closed.
pub fn wait_for_go(root: &Path) {
    let start = Instant::now();
    while !root.join(GO_FILE).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "no go from the parent"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
