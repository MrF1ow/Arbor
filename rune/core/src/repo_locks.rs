//! The three lock files a library keeps in `.git/arbor-locks/`, shared with the Python worker.
//!
//! * `git.lock` is an `flock` that the worker takes for every commit and every sync of the
//!   library, so those take turns, in either app. The kernel frees it when its holder dies.
//! * `jobs-running` holds the process id of the app that has a job running in the library. The
//!   worker reads it to put off a sync that would rebase under that job, and counts it only while
//!   that process is alive. Only the app writes and removes it. It is no lock between apps: each
//!   app writes its own process id over the other's, and the app never reads whose it is.
//! * `sync-owed` is left by a worker that put a sync off. The app reads it once the library has no
//!   job running, and runs the sync.
//!
//! Where `.git` is a file (a worktree or a submodule checkout), the folder it names is used, the
//! same rule as the worker's, so both sides find one `arbor-locks` folder.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::ApiError;
use crate::library_paths::resolve_for_write;
use crate::log::{Level, LogWriter};

const LOCKS_DIRNAME: &str = "arbor-locks";
const JOBS_RUNNING_MARKER: &str = "jobs-running";
const SYNC_OWED_MARKER: &str = "sync-owed";
const REPO_LOCK_NAME: &str = "git.lock";

/// How often the wait for `git.lock` looks again, and so how soon it notices a stop.
pub const LOCK_POLL: Duration = Duration::from_millis(100);

/// The git directory of `root`: `.git` itself, or where a `.git` file points.
pub fn git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = std::fs::read_to_string(&git).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?.trim();
    let target = Path::new(target);
    Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        root.join(target)
    })
}

fn locks_dir(root: &Path) -> Option<PathBuf> {
    git_dir(root).map(|git| git.join(LOCKS_DIRNAME))
}

/// The file whose content is the process id of the app with a job running in `root`; `None` when
/// `root` is no git repository.
pub fn jobs_running_marker_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(JOBS_RUNNING_MARKER))
}

/// The file a worker leaves when it puts a sync off while a job runs.
pub fn sync_owed_marker_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(SYNC_OWED_MARKER))
}

/// Whether a worker left the sync-owed marker.
pub fn sync_owed_marker_exists(root: &Path) -> bool {
    sync_owed_marker_path(root).is_some_and(|path| path.is_file())
}

/// The file the worker's `repo_lock` flocks to serialise every commit and sync of a library.
pub fn repo_lock_path(root: &Path) -> Option<PathBuf> {
    locks_dir(root).map(|dir| dir.join(REPO_LOCK_NAME))
}

/// `git.lock`, held. Dropping it lets go. The file is opened close-on-exec, so no child process
/// the app starts gets a copy of the descriptor: a copy would keep the lock after the holder let
/// go of it.
#[derive(Debug)]
pub struct RepoLock {
    file: File,
}

impl AsRawFd for RepoLock {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

/// How a wait for `git.lock` ended.
#[derive(Debug)]
pub enum RepoLockWait {
    /// Nothing held it any more, and now this does.
    Held(RepoLock),
    /// The lock file could not be opened or locked (the reason is logged). The wait goes on as if
    /// the lock were free: a library whose lock can't be used is no reason to stall its jobs.
    Unavailable,
    /// `stop` said so while another holder kept the lock.
    Cancelled,
}

/// Waits for `git.lock` of `root` and takes it, looking again every [`LOCK_POLL`] and asking
/// `stop` each time it finds the lock held. A folder without a `.git` has no lock: the answer is
/// `Unavailable` at once, with nothing logged and nothing created. A `.git` file is followed to
/// the folder it names without asking whether that is still a repository, and the lock's folder
/// is made there, as v0.6.3 and the Python worker do.
pub fn acquire_repo_lock(root: &Path, log: &LogWriter, stop: impl Fn() -> bool) -> RepoLockWait {
    let Some(path) = repo_lock_path(root) else {
        return RepoLockWait::Unavailable;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            log.log(
                Level::Warn,
                "jobs",
                &format!("could not open the repo lock {}: {error}", path.display()),
            );
            return RepoLockWait::Unavailable;
        }
    };
    loop {
        match file.try_lock() {
            Ok(()) => return RepoLockWait::Held(RepoLock { file }),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => {
                log.log(
                    Level::Warn,
                    "jobs",
                    &format!(
                        "could not wait for the repo lock {}: {error}",
                        path.display()
                    ),
                );
                return RepoLockWait::Unavailable;
            }
        }
        if stop() {
            return RepoLockWait::Cancelled;
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// How often [`hold_repo_lock_within`] looks at the lock again.
const LIMITED_POLL: Duration = Duration::from_millis(50);

/// What a caller is told when it waited for `git.lock` as long as it would and a sync or a commit
/// still held it.
pub const LIBRARY_BUSY: &str = "The library is busy. Try again in a moment.";

/// Where `git.lock` of `root` is when the caller is going to make it: through the library's
/// resolver when `.git` is a folder (a link that leaves the library is "Invalid path"), and where
/// the worker keeps it when `.git` is a file that names a folder. `None` for a folder with no git.
fn lock_file_to_make(root: &Path) -> Result<Option<PathBuf>, ApiError> {
    if root.join(".git").is_dir() {
        let relative = Path::new(".git").join(LOCKS_DIRNAME).join(REPO_LOCK_NAME);
        return resolve_for_write(root, relative).map(Some);
    }
    Ok(repo_lock_path(root))
}

/// Takes `git.lock` of `root` and holds it, looking every [`LIMITED_POLL`] and giving up when
/// `timeout` has passed. `Ok(None)` for a library with no git folder, which has no lock.
///
/// Errors: `Busy` [`LIBRARY_BUSY`] at the timeout; `Invalid` "Invalid path" when the lock's place
/// leads out of the library; `Io` when the lock file can't be made, opened or locked.
pub fn hold_repo_lock_within(root: &Path, timeout: Duration) -> Result<Option<RepoLock>, ApiError> {
    let Some(path) = lock_file_to_make(root)? else {
        return Ok(None);
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| ApiError::io(e.to_string()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| ApiError::io(format!("Couldn't open the library's lock: {e}")))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(RepoLock { file })),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(ApiError::busy(LIBRARY_BUSY));
                }
                std::thread::sleep(LIMITED_POLL);
            }
            Err(TryLockError::Error(error)) => {
                return Err(ApiError::io(format!("Couldn't lock the library: {error}")));
            }
        }
    }
}

/// Waits until nothing holds `git.lock` of `root`, then lets go of it at once. False when `stop`
/// ended the wait (the job was cancelled while a sync held the lock), true when the lock was
/// free or could not be used.
///
/// A committer in the worker checks `jobs-running` and syncs while holding that lock. The hub
/// writes `jobs-running` first and then calls this before it starts a worker, so either an
/// in-flight sync finishes before the job starts, or the committer sees the marker and puts its
/// sync off. The lock is not kept: the job's own commits take it later, and a sync waits for them
/// there. A slow or hung fetch never pins a job that the user cancelled.
pub fn wait_for_repo_lock_unless(root: &Path, log: &LogWriter, stop: impl Fn() -> bool) -> bool {
    !matches!(acquire_repo_lock(root, log, stop), RepoLockWait::Cancelled)
}

fn write_jobs_running_marker(root: &Path, log: &LogWriter) {
    let Some(path) = jobs_running_marker_path(root) else {
        return;
    };
    let ours = format!("{}\n", std::process::id());
    if std::fs::read_to_string(&path).is_ok_and(|text| text == ours) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(&path, ours) {
        log.log(
            Level::Warn,
            "jobs",
            &format!("could not write the jobs-running marker: {error}"),
        );
    }
}

fn remove_jobs_running_marker(root: &Path) -> bool {
    jobs_running_marker_path(root).is_some_and(|path| std::fs::remove_file(path).is_ok())
}

/// Which libraries carry the marker, and which this process has already checked for one a crash
/// left behind.
#[derive(Default)]
pub struct JobMarkers {
    written: HashSet<String>,
    cleaned: HashSet<String>,
}

impl JobMarkers {
    /// Makes the markers match the libraries with a running job: writes the missing ones and
    /// removes the ones whose library went idle, whoever wrote them last.
    pub fn sync_to(&mut self, running_roots: &[String], log: &LogWriter) {
        for root in running_roots {
            write_jobs_running_marker(Path::new(root), log);
            self.written.insert(root.clone());
            self.cleaned.insert(root.clone());
        }
        let idle: Vec<String> = self
            .written
            .iter()
            .filter(|root| !running_roots.contains(root))
            .cloned()
            .collect();
        for root in idle {
            remove_jobs_running_marker(Path::new(&root));
            self.written.remove(&root);
        }
    }

    /// The first look at a library this process: a marker with no job behind it was left by an
    /// app that crashed, so remove it. Later calls, and any call while a job runs there, leave
    /// it alone. True when a marker was removed.
    pub fn crash_cleanup(&mut self, root: &str, running_in_library: usize) -> bool {
        if !self.cleaned.insert(root.to_string()) || running_in_library > 0 {
            return false;
        }
        remove_jobs_running_marker(Path::new(root))
    }
}
