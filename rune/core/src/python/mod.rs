//! The bridge to the Python worker, until each of its commands is ported to Rust.
//!
//! Every call runs `uv run --project <repo>/python arbor-worker <command>` as a plain argument
//! list (no shell), through [`crate::process`], so each call starts in a session of its own with
//! the same safe environment as any other child. Around that it keeps what v0.6.3 did:
//!
//! * v0.6.3's `PATH`, deadlines (see [`rules::worker_deadline`]) and error texts;
//! * the persistent `serve` worker for the six commands it answers ([`serve`]);
//! * at most three one-shot workers at once ([`slots`]);
//! * `--now <Core's clock>` for the commands that take it, so a fixed clock reaches Python too.
//!
//! Before its first call of an app run the bridge runs `uv sync --project <repo>/python`, once,
//! with 300 seconds allowed; callers that arrive meanwhile wait for it. If `uv` or `python/` is
//! missing, or the sync fails, the call fails as `The Python worker is needed until the port
//! finishes: <cause>`; a failed sync isn't remembered, so the next call that arrives afterwards
//! tries again, and the calls that were waiting for the failed one get its error. The sync runs on
//! a thread of its own, so it belongs to no call: a streamed call that is cancelled while it waits
//! comes back as `Cancelled` and the sync goes on for the others. [`PythonBridge::shutdown`] stops
//! it, and so does dropping the last handle.
//!
//! What a worker or `uv sync` prints is kept to be parsed or quoted, so it is bounded: past
//! [`OUTPUT_LIMIT`] (for a streamed call, one line that long without an end) the group is killed
//! and the call fails with a message that names the command. A cut-off output is never passed on
//! as the whole.
//!
//! The variables `ARBOR_WORKER_CMD`, `ARBOR_WORKER_NO_SERVE`, `ARBOR_WORKER_NO_SIDECAR`,
//! `ARBOR_PYTHON_DIR` and `ARBOR_PERF`, which v0.6.3 read, are not read: the worker is always
//! `uv run --project <repo>/python arbor-worker`, with the repository found from
//! `ARBOR_REPO_DIR` or the repository the build came from, and there is no packaged worker. A
//! test that needs another worker builds the bridge with [`PythonBridge::with_worker_command`]
//! instead of setting a variable the whole process would see.
//!
//! This module goes away when the last command is ported.

pub mod children;
pub mod parse;
pub mod remote_guard;
pub mod repo;
pub mod rules;
pub mod serve;
pub mod slots;
pub mod sync;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::clock::{Clock, SystemClock};
use crate::error::ApiError;
use crate::events::WorkerEvent;
use crate::git::{Git, REPOSITORY_ENV_VARS};
use crate::guard;
use crate::log::LogWriter;
use crate::process::path::ToolPath;
use crate::process::{
    run, size_text, CancelToken, Command, End, Finished, Fleet, RunOptions, Sequence, SpawnError,
    Started, DRAIN_GRACE, OUTPUT_LIMIT,
};
use crate::redact::{key_forms, redact, redact_keys};
use crate::secrets::SecretStore;
use crate::settings::Settings;
use crate::worker_env::{
    worker_env_for_provider_id, worker_env_for_sub_args, KeyAccess, WorkerEnv,
};

use children::Children;
use parse::{parse_worker_json_output, stderr_tail, ResultLine, STDERR_TAIL_BYTES};
use repo::{project_dir, project_missing, repo_dir};
use rules::{serve_eligible, spared_at_quit, sub_command, with_now};
use serve::{Reply, WorkerPool};
use slots::{SlotCounts, Slots, MAX_ONE_SHOT};

/// What a call that arrives after Arbor began to quit is told.
pub const QUITTING: &str = crate::calls::QUITTING;

/// What an error says when `uv` or `python/` is missing or the sync fails.
pub const WORKER_NEEDED: &str = "The Python worker is needed until the port finishes: ";

/// How long `uv sync` may take.
pub const SYNC_DEADLINE: Duration = Duration::from_secs(300);

/// How long [`PythonBridge::shutdown`] waits for the children it told to stop to be gone.
pub const STOP_WAIT: Duration = Duration::from_millis(500);

/// The variable that gives a child its home folder. This one line is the only place Core names
/// it: a bridge made for a test gives its children the test's folder.
const CHILD_HOME_VAR: &str = "HOME";
const TEST_REAL_HOME_VAR: &str = "ARBOR_TEST_REAL_HOME";

/// The provider tools the real worker looks for on its `PATH`.
const PROVIDER_TOOLS: [&str; 3] = ["claude", "codex", "grok"];

const PATH_VAR: &str = "PATH";

/// Where, under a test's home, its stand-ins for the provider tools are.
const STAND_IN_FOLDER: &str = ".local/bin";

/// `path` with `folder` first and nowhere else, and no empty entry (which would mean the folder
/// the child runs in).
fn stand_ins_first(folder: &Path, path: &std::ffi::OsStr) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut joined = folder.as_os_str().as_bytes().to_vec();
    for entry in path.as_bytes().split(|b| *b == b':') {
        if !entry.is_empty() && entry != folder.as_os_str().as_bytes() {
            joined.push(b':');
            joined.extend_from_slice(entry);
        }
    }
    OsString::from_vec(joined)
}

/// What the bridge needs from the running app to decide the variables of a call and to say when
/// it is. Without it the bridge passes no key and no address, and uses the system clock.
pub struct Links {
    pub secrets: Arc<dyn SecretStore>,
    pub log: Arc<LogWriter>,
    /// The settings as they are now; asked for on every call.
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    pub clock: Arc<dyn Clock>,
    /// True in tests and the golden tool: no key is read or passed.
    pub block_remote_api: bool,
}

/// What a call came to, and what the caller must know besides the answer.
#[derive(Debug)]
pub struct Call {
    pub result: Result<Value, ApiError>,
    /// The providers whose Keychain read was refused, so the call went without their key. A
    /// check that depends on a key reports this (`Check::keychain_denied`) instead of a bare
    /// failure.
    pub denied: Vec<&'static str>,
}

/// How a streamed worker ended, whatever it printed: for a caller that needs the exit code and
/// the last line themselves, such as a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamEnd {
    /// The worker's own exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// The last line it printed, blank ones and spaces included; empty when it printed none.
    pub last_line: String,
    /// The end of what it wrote to standard error.
    pub stderr: String,
}

/// How long a call waits for a pipe a grandchild kept open after the worker ended, before it
/// gives what it has read and leaves the grandchild alone.
pub const CAPTURE_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// What a worker printed and how it ended: the three results a command that can do part of its
/// work and then fail needs together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerOutput {
    pub stdout: String,
    pub stderr: String,
    /// The worker's own exit code; `None` when a signal ended it.
    pub code: Option<i32>,
}

#[derive(Clone)]
enum Worker {
    /// `uv run --project <repo>/python arbor-worker`.
    Uv,
    /// A program a test puts in its place; no `uv` is involved.
    Command { program: PathBuf, args: Vec<String> },
}

#[derive(Clone)]
struct Config {
    worker: Worker,
    tool_path: ToolPath,
    repo: Option<PathBuf>,
    child_env: Vec<(OsString, OsString)>,
    clock: Arc<dyn Clock>,
    serve: bool,
    sync_deadline: Duration,
    /// The longest any one call may take, whatever v0.6.3's table says: a test's way to end a
    /// call that never answers in a second, not in a minute.
    deadline_cap: Option<Duration>,
    output_limit: usize,
    test_home: Option<PathBuf>,
}

/// What needs only the settings, so the `uv sync` thread can do it without the bridge.
impl Config {
    /// A command with the bridge's `PATH` and variables for a test or the app. The login shell
    /// that is asked for the `PATH` is a child of `fleet`, when there is one.
    ///
    /// The variables that point `git` at a repository are taken out, as [`Git`] takes them out of
    /// its own calls: the worker works on the library it is given, whatever a shell the app was
    /// started from has set, and its `git` reads the same repository as the look at the remote.
    fn base(&self, program: impl AsRef<std::ffi::OsStr>, fleet: Option<&Fleet>) -> Command {
        let mut path = self.tool_path.value(fleet);
        let mut command = Command::new(program);
        for name in REPOSITORY_ENV_VARS {
            command = command.env_remove(name);
        }
        for (name, value) in &self.child_env {
            if self.test_home.is_some() && name == PATH_VAR {
                // The last `PATH` set is the one the stand-ins are put before, below.
                path = value.clone();
            } else {
                command = command.env(name, value);
            }
        }
        if let Some(home) = &self.test_home {
            // Whatever `PATH` a test set, the home's own folder is the first on it, so the
            // `claude`, `codex` and `grok` a child finds are the stand-ins the check looked for.
            path = stand_ins_first(&home.join(STAND_IN_FOLDER), &path);
            // Last, so a variable a test sets by name can't change which home its children have.
            command = command.env(CHILD_HOME_VAR, home);
        }
        command.path(path)
    }

    /// The error for a worker that couldn't be started or waited for.
    fn spawn_error(&self, error: SpawnError, what: &str) -> ApiError {
        match error {
            SpawnError::Refused(message) => ApiError::invalid(message),
            SpawnError::Start(e) => self.needed(format!("{what}: {e}")),
            SpawnError::Io(e) => ApiError::io(format!("failed waiting on worker: {e}")),
            SpawnError::Quitting => ApiError::busy(QUITTING),
        }
    }

    /// `cause`, as the error for a worker that the port hasn't made unnecessary yet. A stand-in
    /// worker of a test says it as it is.
    fn needed(&self, cause: String) -> ApiError {
        match self.worker {
            Worker::Uv => ApiError::io(format!("{WORKER_NEEDED}{cause}")),
            Worker::Command { .. } => ApiError::io(cause),
        }
    }

    /// Runs `uv sync` to its end. It takes what it needs and not the bridge.
    fn uv_sync(
        &self,
        project: &Path,
        children: &Children,
        quit: &Quit,
        fleet: Option<&Fleet>,
    ) -> Result<(), ApiError> {
        let mut command = self
            .base("uv", fleet)
            .arg("sync")
            .arg("--project")
            .arg(project);
        if let Some(fleet) = fleet {
            command = command.in_fleet(fleet, false);
        }
        let options = RunOptions::new()
            .deadline(self.sync_deadline)
            .output_limit(self.output_limit)
            .cancel(&quit.hard)
            .cancel(&quit.soft);
        let _counted = children.count();
        let finished = run(command, options).map_err(|e| match e {
            SpawnError::Start(e) => self.needed(format!("failed to launch uv sync: {e}")),
            other => self.spawn_error(other, "failed to launch uv sync"),
        })?;
        match finished.end {
            End::Deadline => Err(self.needed(format!(
                "uv sync timed out after {}s",
                self.sync_deadline.as_secs()
            ))),
            End::OutputLimit => Err(self.needed(format!(
                "uv sync printed more than {} of output",
                size_text(self.output_limit)
            ))),
            End::Cancelled => Err(ApiError::busy("worker pool shut down")),
            End::Exited(status) if status.success() => Ok(()),
            End::Exited(status) => {
                let stderr = String::from_utf8_lossy(&finished.stderr);
                let tail = stderr_tail(stderr.trim(), STDERR_TAIL_BYTES);
                let code = status
                    .code()
                    .map_or_else(|| "a signal".to_string(), |c| c.to_string());
                Err(self.needed(format!("uv sync failed (exit {code}): {tail}")))
            }
        }
    }
}

struct Inner {
    /// Shared with the thread that runs `uv sync`, which must not hold the bridge itself: it can
    /// outlive every call, and dropping the last handle is to stop it.
    cfg: Arc<Config>,
    links: Mutex<Option<Arc<Links>>>,
    sync: sync::Once,
    slots: Slots,
    pool: WorkerPool,
    children: Arc<Children>,
    /// The two ends of the bridge's life, see [`Quit`].
    quit: Quit,
    /// Where every child the bridge starts is entered, once the app has given it one.
    fleet: Mutex<Option<Fleet>>,
}

/// How the bridge is told to stop. `hard` is set by [`PythonBridge::shutdown`], and when the last
/// handle goes: every child the bridge started is killed. `soft` is set by
/// [`PythonBridge::stop_unspared`], the first step of a quit: every child is killed but a commit or
/// a sync that is under way (see [`rules::spared_at_quit`]), which only `hard` stops. Once either
/// is set the bridge starts nothing.
#[derive(Clone, Default)]
struct Quit {
    hard: CancelToken,
    soft: CancelToken,
}

impl Quit {
    fn is_set(&self) -> bool {
        self.hard.is_cancelled() || self.soft.is_cancelled()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.quit.hard.cancel();
    }
}

/// The handle for running the Python worker. Clones share one worker, one `uv sync`, one set of
/// slots, one quit and one set of links. A bridge a builder (`with_*`) makes shares none of them
/// with the one it came from.
#[derive(Clone)]
pub struct PythonBridge {
    inner: Arc<Inner>,
}

impl fmt::Debug for PythonBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PythonBridge")
            .field("test_home", &self.inner.cfg.test_home)
            .field("serve", &self.inner.cfg.serve)
            .finish_non_exhaustive()
    }
}

impl PythonBridge {
    fn build(cfg: Config) -> PythonBridge {
        PythonBridge {
            inner: Arc::new(Inner {
                cfg: Arc::new(cfg),
                links: Mutex::new(None),
                sync: sync::Once::default(),
                slots: Slots::new(MAX_ONE_SHOT),
                pool: WorkerPool::new(),
                children: Arc::default(),
                quit: Quit::default(),
                fleet: Mutex::new(None),
            }),
        }
    }

    /// The bridge the app uses: the login shell's `PATH` first (see [`ToolPath`]). The app gives
    /// the home folder its tool folders are under with [`PythonBridge::with_home`].
    ///
    /// There is no `Default` for the bridge: it would be a second way to build the app's bridge,
    /// one that asks the login shell for a `PATH` with the owner's own tools in it, in a place a
    /// test's checks for the name `PythonBridge` don't see.
    #[allow(clippy::new_without_default)]
    pub fn new() -> PythonBridge {
        Self::build(Config {
            worker: Worker::Uv,
            tool_path: ToolPath::app(None),
            repo: None,
            child_env: Vec::new(),
            clock: Arc::new(SystemClock),
            serve: true,
            sync_deadline: SYNC_DEADLINE,
            deadline_cap: None,
            output_limit: OUTPUT_LIMIT,
            test_home: None,
        })
    }

    /// A bridge for tests: its children get `home` as their `HOME`, the real `uv` cache and
    /// Python folders (found from `ARBOR_TEST_REAL_HOME`, which the test harness sets), and a
    /// `PATH` that starts with `<home>/.local/bin`, where a test puts stand-ins for `claude`,
    /// `codex` and `grok`. It never asks the login shell for its `PATH`, which holds the
    /// owner's own tools, and no call made after it (not [`PythonBridge::with_home`], not
    /// [`PythonBridge::with_env`] of `HOME`) changes that or its home. It passes no key until it
    /// is [connected](PythonBridge::connect) with a store, and then only if remote APIs aren't
    /// blocked.
    ///
    /// The `PATH` of its children still ends with the one the test was started with, which may
    /// hold the owner's own `claude`, `codex` and `grok`. So a bridge made for a test that would
    /// start the real worker (that is, one without [`PythonBridge::with_worker_command`])
    /// refuses to, with an error, unless `<home>/.local/bin` holds an executable of each of the
    /// three names. That folder is always the first on the `PATH` every child gets, the worker,
    /// `uv sync` and `serve` alike, whatever [`PythonBridge::with_env`] sets as `PATH`, so they
    /// are what the worker finds.
    pub fn for_test(home: impl Into<PathBuf>) -> PythonBridge {
        let home = home.into();
        let mut child_env = Vec::new();
        if let Some(real) = std::env::var_os(TEST_REAL_HOME_VAR) {
            let real = PathBuf::from(real);
            child_env.push((
                "UV_CACHE_DIR".into(),
                real.join(".cache/uv").into_os_string(),
            ));
            child_env.push((
                "UV_PYTHON_INSTALL_DIR".into(),
                real.join(".local/share/uv/python").into_os_string(),
            ));
        }
        Self::build(Config {
            worker: Worker::Uv,
            tool_path: ToolPath::without_login_shell(home.clone()),
            repo: None,
            child_env,
            clock: Arc::new(SystemClock),
            serve: true,
            sync_deadline: SYNC_DEADLINE,
            deadline_cap: None,
            output_limit: OUTPUT_LIMIT,
            test_home: Some(home),
        })
    }

    /// A new bridge with the settings of this one, changed by `change`. The builders below
    /// (`with_*` and [`PythonBridge::without_serve`]) all come through here, and each one makes
    /// a separate bridge, unlike [`Clone`]: its own quit token, `uv sync`, slots, `serve` worker
    /// and links. So a call on the derived bridge is not stopped by the original's
    /// [`PythonBridge::shutdown`], does not count against the original's three slots, and has no
    /// links until it is [connected](PythonBridge::connect). They are for building a bridge
    /// before it is used, and not for changing one that is.
    fn edit(&self, change: impl FnOnce(&mut Config)) -> PythonBridge {
        let mut cfg = Config::clone(&self.inner.cfg);
        change(&mut cfg);
        Self::build(cfg)
    }

    pub fn test_home(&self) -> Option<&Path> {
        self.inner.cfg.test_home.as_deref()
    }

    // --- builders -----------------------------------------------------------------------------
    //
    // Each `with_*` below, and `without_serve`, builds a separate bridge from this one's settings:
    // unlike `clone`, the new bridge has its own quit token, `uv sync`, slots, `serve` worker and
    // links. A call on it is not stopped by this bridge's `shutdown`, does not count against its
    // three slots, and has no links until it is connected. Build the bridge before using it.

    /// The folder the tool folders (`~/.local/bin`, …) are under. For the app, from its dirs.
    ///
    /// On a bridge made for a test it does not turn the bridge into the app's: the new folder
    /// replaces the test's home, and the bridge still never asks the login shell and still gives
    /// its children this folder as their `HOME`, whatever is called after.
    pub fn with_home(&self, home: PathBuf) -> PythonBridge {
        self.edit(|cfg| {
            if cfg.test_home.is_some() {
                cfg.tool_path = ToolPath::without_login_shell(home.clone());
                cfg.test_home = Some(home);
            } else {
                cfg.tool_path = ToolPath::app(Some(home));
            }
        })
    }

    /// Runs this program, then the command's own arguments, in place of
    /// `uv run --project … arbor-worker`. For a test; no `uv sync` happens.
    pub fn with_worker_command(
        &self,
        program: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> PythonBridge {
        let program = program.into();
        self.edit(|cfg| cfg.worker = Worker::Command { program, args })
    }

    /// The repository folder, instead of `ARBOR_REPO_DIR` or the repository the build came from.
    pub fn with_repo_dir(&self, repo: impl Into<PathBuf>) -> PythonBridge {
        let repo = repo.into();
        self.edit(|cfg| cfg.repo = Some(repo))
    }

    /// The clock `--now` comes from, until the bridge is connected (which brings its own).
    pub fn with_clock(&self, clock: Arc<dyn Clock>) -> PythonBridge {
        self.edit(|cfg| cfg.clock = clock)
    }

    /// Sets a variable on every child, for a test. A name that no child may have is refused when
    /// the child starts. On a bridge made for a test `HOME` stays the test's home, whatever is
    /// set here, and a `PATH` set here has the home's `.local/bin` put before it (and taken out
    /// of the rest, with the empty entries), so the stand-ins found first are the test's own.
    pub fn with_env(&self, name: &str, value: &str) -> PythonBridge {
        let (name, value) = (name.to_string(), value.to_string());
        self.edit(|cfg| cfg.child_env.push((name.into(), value.into())))
    }

    /// Turns the persistent `serve` worker off: every call is a one-shot process.
    pub fn without_serve(&self) -> PythonBridge {
        self.edit(|cfg| cfg.serve = false)
    }

    /// No call of the worker may take longer than `cap`, whatever its command's deadline is. For a
    /// test of a worker that never answers.
    pub fn with_deadline_cap(&self, cap: Duration) -> PythonBridge {
        self.edit(|cfg| cfg.deadline_cap = Some(cap))
    }

    /// How long `uv sync` may take, instead of [`SYNC_DEADLINE`].
    pub fn with_sync_deadline(&self, deadline: Duration) -> PythonBridge {
        self.edit(|cfg| cfg.sync_deadline = deadline)
    }

    /// How much output a worker or `uv sync` may print (or, for a streamed call, how long one
    /// line may be) instead of [`OUTPUT_LIMIT`].
    pub fn with_output_limit(&self, bytes: usize) -> PythonBridge {
        self.edit(|cfg| cfg.output_limit = bytes)
    }

    /// Connects the running app: from now on a call gets the provider's address and key (unless
    /// blocked) and `--now` is the app's clock. Connecting again replaces the links.
    pub fn connect(&self, links: Links) {
        self.inner.pool.set_log(links.log.clone());
        *self.inner.links.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(links));
    }

    fn links(&self) -> Option<Arc<Links>> {
        self.inner
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn now(&self) -> DateTime<Utc> {
        match self.links() {
            Some(links) => links.clock.now(),
            None => self.inner.cfg.clock.now(),
        }
    }

    /// How many one-shot workers run, wait for a slot, and ran at most at once.
    pub fn slot_counts(&self) -> SlotCounts {
        self.inner.slots.counts()
    }

    /// Whether the `serve` worker is held.
    pub fn has_serve_worker(&self) -> bool {
        self.inner.pool.has_server()
    }

    /// Whether `uv sync` has worked.
    pub fn is_synced(&self) -> bool {
        self.inner.sync.is_done()
    }

    /// Stops everything the bridge started: the `serve` worker, a `uv sync` in progress, and
    /// every one-shot or streamed worker. Later calls fail as `Busy`. Meant for the last step of
    /// a quit, after the jobs have been given their grace.
    ///
    /// The app may exit as soon as this returns, so it waits until they are gone: their groups are
    /// killed within a few milliseconds. It gives up after [`STOP_WAIT`], which it reaches only
    /// when a caller is still busy with a line it was given, or the system is very slow. With
    /// nothing running it waits for nothing. A start of the `serve` worker that is still making
    /// its process is not waited for either: it ends the worker itself once it has it (see
    /// [`serve`]).
    pub fn shutdown(&self) {
        self.shutdown_by(Instant::now() + STOP_WAIT);
    }

    /// [`PythonBridge::shutdown`] that stops waiting for the children by `end` at the latest, and
    /// after [`STOP_WAIT`] at the latest: with `end` passed it waits for none, and the children are
    /// told all the same.
    pub fn shutdown_by(&self, end: Instant) {
        self.stop_all();
        self.inner.pool.shutdown();
        self.inner
            .children
            .wait_none(STOP_WAIT.min(end.saturating_duration_since(Instant::now())));
    }

    /// Tells every child of the bridge to end, without waiting: the flags of
    /// [`PythonBridge::shutdown`] and nothing else. A quit sets them before it kills what is left,
    /// so a thread that sees its child killed knows it was the quit and tells it so, rather than
    /// as a worker that failed.
    pub fn stop_all(&self) {
        self.inner.quit.hard.cancel();
        self.inner.quit.soft.cancel();
    }

    /// The first step of a quit: no call starts from now on, and every child ends but a commit or
    /// a sync that is under way ([`rules::spared_at_quit`]), which goes on until it ends or
    /// [`PythonBridge::shutdown`] stops it. It sets a flag and nothing else (no lock, no wait):
    /// a start of the `serve` worker can take as long as the login shell's question for the
    /// `PATH`, and is not waited for. The children are ended by the fleet they are entered in
    /// ([`PythonBridge::connect_fleet`]), and a `serve` request that finds the bridge stopped is
    /// refused.
    pub fn stop_unspared(&self) {
        self.inner.quit.soft.cancel();
    }

    /// Whether [`PythonBridge::shutdown`] or [`PythonBridge::stop_unspared`] has been called: no
    /// call starts, and one that was running was cut short (a commit or a sync under way, which
    /// the second spares, may not have been).
    pub fn is_shut_down(&self) -> bool {
        self.inner.quit.is_set()
    }

    /// Enters every child the bridge starts from now on in `fleet`, so that a quit can end them
    /// without waiting for the threads that drive them.
    pub fn connect_fleet(&self, fleet: Fleet) {
        *self.inner.fleet.lock().unwrap_or_else(|e| e.into_inner()) = Some(fleet);
    }

    fn fleet(&self) -> Option<Fleet> {
        self.inner
            .fleet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `command`, as a call of `sequence`, or else entered in the fleet when there is one.
    fn entered(&self, command: Command, sequence: Option<&Sequence>) -> Command {
        match (sequence, self.fleet()) {
            (Some(sequence), _) => command.in_sequence(sequence),
            (None, Some(fleet)) => command.in_fleet(&fleet, false),
            (None, None) => command,
        }
    }

    /// Starts the `serve` worker in the background, so the first short call doesn't wait for
    /// Python.
    pub fn prewarm(&self) {
        if !self.inner.cfg.serve {
            return;
        }
        let bridge = self.clone();
        let log = self.links().map(|links| links.log.clone());
        std::thread::spawn(move || {
            let warm = || {
                if bridge.ready(&CancelToken::new(), "serve").is_ok() {
                    let launch = || bridge.launch_serve();
                    let _ = bridge.inner.pool.warm(&launch);
                }
            };
            // A panic ends this one start of the worker: logged when there is a log, and the first
            // call that needs the worker starts it.
            match &log {
                Some(log) => {
                    guard::catch_event(
                        log,
                        "starting the Python worker ahead of its first call",
                        warm,
                    );
                }
                None => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(warm));
                }
            }
        });
    }

    // --- calls ---------------------------------------------------------------------------

    /// Runs one worker command and returns its JSON answer. `deadline` is how long it may take;
    /// [`rules::worker_deadline`] has v0.6.3's for each command. This call's keys are hidden in
    /// the answer (in its strings and field names) and in an error's text; an answer that holds
    /// none is as the worker printed it.
    pub fn run_json(&self, sub_args: &[String], deadline: Duration) -> Result<Value, ApiError> {
        self.call_json(sub_args, deadline).result
    }

    /// Like [`PythonBridge::run_json`], and also says which providers' keys the Keychain refused.
    pub fn call_json(&self, sub_args: &[String], deadline: Duration) -> Call {
        self.call(sub_args, None, deadline, &|| {})
    }

    /// Like [`PythonBridge::run_json`] for a command that always has a process of its own.
    /// `starting` is called once, right before that process is started: after the wait for a slot,
    /// `uv sync` and the look at the remote, however long they took. It is not called when one of
    /// those ends the call, so then no worker ran.
    pub fn run_json_starting(
        &self,
        sub_args: &[String],
        deadline: Duration,
        starting: &dyn Fn(),
    ) -> Result<Value, ApiError> {
        self.call(sub_args, None, deadline, starting).result
    }

    /// Like [`PythonBridge::run_json`] for a command that reads its request from standard input.
    pub fn run_json_with_stdin(
        &self,
        sub_args: &[String],
        stdin: &str,
        deadline: Duration,
    ) -> Result<Value, ApiError> {
        self.call(sub_args, Some(stdin.as_bytes()), deadline, &|| {})
            .result
    }

    /// Runs one worker command that prints a line of JSON per event, calls `on_line` for each as
    /// it arrives and returns the last JSON line, as [`PythonBridge::run_json`] would. There is
    /// no deadline, as in v0.6.3. The events and the answer have this call's keys hidden (see
    /// [`PythonBridge::run_stream_lines`]). That one also gives the lines, and stops the run.
    pub fn run_stream(
        &self,
        sub_args: &[String],
        on_line: &dyn Fn(WorkerEvent),
    ) -> Result<Value, ApiError> {
        self.run_stream_lines(sub_args, None, &CancelToken::new(), &mut |_, event| {
            on_line(event)
        })
        .result
    }

    /// The streamed run in full: `on_line` gets each line as the worker printed it and as an event,
    /// with this call's keys hidden in both (a line that holds none is exactly as the worker
    /// printed it, and so is its event), as are they in the answer's strings and field names and in
    /// an error's text; `cancel` ends the call as `Cancelled` and kills the worker's whole group if
    /// it is running (a token set before the call starts nothing, `uv sync` included, and one set
    /// while the call waits for `uv sync` ends the wait within about 50 ms and leaves the sync
    /// running for the others); `stdin` is what the worker reads, for `chat`.
    pub fn run_stream_lines(
        &self,
        sub_args: &[String],
        stdin: Option<&[u8]>,
        cancel: &CancelToken,
        on_line: &mut dyn FnMut(&str, WorkerEvent),
    ) -> Call {
        let (env, denied) = self.env_for(sub_args);
        let hider = Hider::of(&env);
        let mut hidden_line = |line: &str, event: WorkerEvent| {
            let hidden = hider.text(line);
            if hidden == line {
                on_line(line, event);
            } else {
                on_line(&hidden, WorkerEvent::parse(&hidden));
            }
        };
        let result = self
            .stream_with_env(sub_args, &env, stdin, cancel, &mut hidden_line)
            .map(|value| hider.value(value))
            .map_err(|e| hider.error(e));
        Call { result, denied }
    }

    /// A streamed run for a caller that ends it itself, as a job's worker is: no deadline, and the
    /// worker is never killed by the caller. `on_line` gets each line as the worker printed it,
    /// with this call's keys hidden, and `stop_waiting` ends the wait for `uv sync` when it says
    /// so (asked about every 50 ms; the wait ends as `Cancelled`, the sync goes on for the others)
    /// and, before anything starts, prevents the start. Once the worker runs, `stop_waiting`
    /// does nothing: a job's worker is stopped by its own cancel file, so it can end gently and
    /// what it wrote is kept. The call's answer is how the worker ended; a worker that couldn't be
    /// started, or was stopped by the bridge's [`PythonBridge::shutdown`], is an error. Its text
    /// has this call's keys hidden, as does the standard error in the answer.
    pub fn run_job_stream(
        &self,
        sub_args: &[String],
        stop_waiting: &dyn Fn() -> bool,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<StreamEnd, ApiError> {
        let (env, _) = self.env_for(sub_args);
        let hider = Hider::of(&env);
        let mut last_line = String::new();
        let ended = self
            .stream_ended(
                sub_args,
                &env,
                None,
                stop_waiting,
                &CancelToken::new(),
                &mut |line, _| {
                    let line = hider.text(line);
                    on_line(&line);
                    last_line = line;
                },
            )
            .map_err(|e| hider.error(e))?;
        Ok(StreamEnd {
            code: ended.code,
            last_line,
            stderr: hider.text(&ended.stderr),
        })
    }

    /// The worker of one chat answer: `chat`, with `request` on its standard input, the keys and
    /// addresses of `provider` and no deadline. `on_line` gets each line the worker printed with
    /// this call's keys hidden, and the forms of those keys (none when the call has none), so a
    /// caller that joins lines can hide a key that came in two of them. `cancel` ends the call as
    /// `Cancelled` and kills the worker's whole group (a token set before the call starts nothing).
    /// The answer is the worker's own exit code, `None` when a signal ended it; what the worker
    /// wrote to its standard error and its last line are not given, since either can hold the
    /// answer.
    ///
    /// Errors: those of a streamed call that did not get to run to its end (a worker that can't be
    /// started, one a quit or `cancel` ended, a line past the limit), never a failure of the
    /// worker's own.
    pub fn run_chat(
        &self,
        provider: &str,
        request: &[u8],
        cancel: &CancelToken,
        on_line: &mut dyn FnMut(&str, &[String]),
    ) -> Result<Option<i32>, ApiError> {
        let env = match self.links() {
            None => WorkerEnv::default(),
            Some(links) => {
                let settings = (links.settings)();
                let keys = KeyAccess {
                    store: &*links.secrets,
                    log: &links.log,
                    block_remote_api: links.block_remote_api,
                };
                worker_env_for_provider_id(provider, &keys, &settings)
            }
        };
        let hider = Hider::of(&env);
        let ended = self
            .stream_ended(
                &["chat".to_string()],
                &env,
                Some(request),
                &|| cancel.is_cancelled(),
                cancel,
                &mut |line, _| on_line(&hider.text(line), &hider.forms),
            )
            .map_err(|e| hider.error(e))?;
        Ok(ended.code)
    }

    fn env_for(&self, sub_args: &[String]) -> (WorkerEnv, Vec<&'static str>) {
        let env = match self.links() {
            None => WorkerEnv::default(),
            Some(links) => {
                let refs: Vec<&str> = sub_args.iter().map(String::as_str).collect();
                let settings = (links.settings)();
                let keys = KeyAccess {
                    store: &*links.secrets,
                    log: &links.log,
                    block_remote_api: links.block_remote_api,
                };
                worker_env_for_sub_args(&refs, &keys, &settings)
            }
        };
        let denied = env.denied().to_vec();
        (env, denied)
    }

    fn call(
        &self,
        sub_args: &[String],
        stdin: Option<&[u8]>,
        deadline: Duration,
        starting: &dyn Fn(),
    ) -> Call {
        let (env, denied) = self.env_for(sub_args);
        let hider = Hider::of(&env);
        let result = self
            .json_with_env(sub_args, &env, stdin, deadline, starting)
            .map(|value| hider.value(value))
            .map_err(|e| hider.error(e));
        Call { result, denied }
    }

    fn json_with_env(
        &self,
        sub_args: &[String],
        env: &WorkerEnv,
        stdin: Option<&[u8]>,
        deadline: Duration,
        starting: &dyn Fn(),
    ) -> Result<Value, ApiError> {
        self.check_open()?;
        let deadline = self
            .inner
            .cfg
            .deadline_cap
            .map_or(deadline, |cap| deadline.min(cap));
        let args = with_now(sub_args, self.now());
        if self.inner.cfg.serve && stdin.is_none() && serve_eligible(&args) {
            let env = self.guarded_env(&args, stdin, env, None)?;
            self.ready(&CancelToken::new(), sub_command(&args))?;
            let request_env: HashMap<String, String> = env.pairs().iter().cloned().collect();
            let launch = || self.launch_serve();
            match self
                .inner
                .pool
                .request(&launch, &args, &request_env, deadline)
            {
                Ok(Reply::Json(value)) => return Ok(value),
                Ok(Reply::NotServed) => {}
                Err(message) => return Err(self.pool_error(message)),
            }
        }
        self.one_shot(&args, env, stdin, deadline, starting)
    }

    /// The variables `args` runs with once the library's remote has been looked at, or the error
    /// that stops it (see [`remote_guard`]). The look is part of `sequence` when the call has one.
    fn guarded_env<'a>(
        &self,
        args: &[String],
        stdin: Option<&[u8]>,
        env: &'a WorkerEnv,
        sequence: Option<&Sequence>,
    ) -> Result<std::borrow::Cow<'a, WorkerEnv>, ApiError> {
        let mut git = self.guard_git();
        if let Some(sequence) = sequence {
            git = git.in_sequence(sequence);
        }
        remote_guard::guard(&git, args, stdin, env)
    }

    /// For a call that a quit lets finish ([`rules::spared_at_quit`]), the hold that makes the look
    /// at the remote and the worker after it one thing to the quit: it waits for both, or neither
    /// begins. Without it a quit that came during the look would refuse the commit the look was
    /// for. `None` for any other call, and for a bridge with no fleet.
    ///
    /// Errors: `Busy` when the quit has already closed the fleet.
    fn sequence_for(&self, args: &[String]) -> Result<Option<Sequence>, ApiError> {
        match self.fleet() {
            Some(fleet) if spared_at_quit(args) => fleet
                .sequence()
                .map(Some)
                .ok_or_else(|| ApiError::busy("worker pool shut down")),
            _ => Ok(None),
        }
    }

    /// The `git` the remote check asks: the worker's own `PATH` for programs, `HOME` and
    /// variables, so it reads the configuration the worker's `git` reads. It belongs to the
    /// fleet, so a quit ends it, and to the bridge's own stop.
    fn guard_git(&self) -> Git {
        let cfg = &self.inner.cfg;
        let mut git = Git::new(remote_guard::GIT_DEADLINE, cfg.tool_path.clone());
        for (name, value) in &cfg.child_env {
            if name != PATH_VAR && !crate::process::env::is_withheld(&name.to_string_lossy()) {
                git = git.with_env(name, value);
            }
        }
        if let Some(home) = &cfg.test_home {
            git = git.with_env(CHILD_HOME_VAR, home);
        }
        if let Some(fleet) = self.fleet() {
            git = git.with_fleet(fleet);
        }
        git.with_cancel(self.inner.quit.hard.clone())
    }

    fn check_open(&self) -> Result<(), ApiError> {
        if self.inner.quit.is_set() {
            return Err(ApiError::busy("worker pool shut down"));
        }
        Ok(())
    }

    fn pool_error(&self, message: String) -> ApiError {
        if message == "worker pool shut down" {
            ApiError::busy(message)
        } else {
            ApiError::io(message)
        }
    }

    /// One worker process, run to its end, and its answer. See [`PythonBridge::one_shot_ended`].
    fn one_shot(
        &self,
        args: &[String],
        env: &WorkerEnv,
        stdin: Option<&[u8]>,
        deadline: Duration,
        starting: &dyn Fn(),
    ) -> Result<Value, ApiError> {
        let (code, finished) =
            self.one_shot_ended(args, env, stdin, deadline, DRAIN_GRACE, starting)?;
        parse_worker_json_output(
            &String::from_utf8_lossy(&finished.stdout),
            &String::from_utf8_lossy(&finished.stderr),
            code,
        )
        .map_err(ApiError::io)
    }

    /// One worker process, run to its end: its exit code (`None` when a signal ended it) and what
    /// it printed. It waits for one of three slots first, and that wait is not part of `deadline`;
    /// then `uv sync` is waited for and the library's remote looked at ([`remote_guard`]).
    ///
    /// Errors: `Io` when the deadline passed or the output went past the limit (the group is
    /// killed, and what was printed is not given), `Busy` "worker pool shut down" when a quit
    /// ended it, and what starting the worker fails with.
    fn one_shot_ended(
        &self,
        args: &[String],
        env: &WorkerEnv,
        stdin: Option<&[u8]>,
        deadline: Duration,
        drain_grace: Duration,
        starting: &dyn Fn(),
    ) -> Result<(Option<i32>, Finished), ApiError> {
        let _slot = self.inner.slots.acquire();
        self.check_open()?;
        // A call with a deadline has no token of its own: it waits for the sync outside its
        // deadline. A quit ends the sync, so the wait comes before the sequence, not in it.
        self.ready(&CancelToken::new(), sub_command(args))?;
        let sequence = self.sequence_for(args)?;
        let env = &*self.guarded_env(args, stdin, env, sequence.as_ref())?;
        let cfg = &self.inner.cfg;
        let spared = spared_at_quit(args);
        let command = self.worker_command(args).worker_env(env);
        let mut command = self.entered(command, sequence.as_ref());
        if let Some(bytes) = stdin {
            command = command.stdin_bytes(bytes);
        }
        let mut options = RunOptions::new()
            .deadline(deadline)
            .output_limit(self.inner.cfg.output_limit)
            .drain_grace(drain_grace)
            .cancel(&self.inner.quit.hard);
        if !spared {
            options = options.cancel(&self.inner.quit.soft);
        }
        let finished = {
            let _counted = self.inner.children.count();
            starting();
            run(command, options).map_err(|e| cfg.spawn_error(e, "failed to launch worker"))?
        };
        match finished.end {
            End::Deadline => Err(ApiError::io(format!(
                "worker timed out after {}s: {}",
                deadline.as_secs(),
                sub_command(args)
            ))),
            End::OutputLimit => Err(ApiError::io(format!(
                "worker printed more than {} of output: {}",
                size_text(self.inner.cfg.output_limit),
                sub_command(args)
            ))),
            End::Cancelled => Err(ApiError::busy("worker pool shut down")),
            End::Exited(status) => Ok((status.code(), finished)),
        }
    }

    /// Runs one worker command to its end and gives all three of its results: what it printed on
    /// each stream and how it ended, whatever the code. [`PythonBridge::run_json`] keeps only the
    /// last JSON line, which loses the failure lines of a command that did part of its work and
    /// then failed. The call has the bridge's own rules: a slot of the three, the deadline (the
    /// group is killed), the output limit, the fleet, `--now`, and every key the call carries
    /// hidden in both streams and in an error.
    ///
    /// A grandchild that kept a pipe open past the worker's end is waited for
    /// [`CAPTURE_DRAIN_GRACE`], then left; what was read by then is given.
    ///
    /// Errors: as `run_json`'s for a worker that can't be started, a deadline and the output
    /// limit; none for a worker that exits with a code.
    pub fn run_captured(
        &self,
        sub_args: &[String],
        deadline: Duration,
    ) -> Result<WorkerOutput, ApiError> {
        let (env, _) = self.env_for(sub_args);
        let hider = Hider::of(&env);
        let output = self
            .captured_with_env(sub_args, &env, deadline)
            .map_err(|e| hider.error(e))?;
        Ok(WorkerOutput {
            stdout: hider.text(&output.stdout),
            stderr: hider.text(&output.stderr),
            code: output.code,
        })
    }

    /// What [`PythonBridge::run_captured`] gives, with no key hidden yet.
    fn captured_with_env(
        &self,
        sub_args: &[String],
        env: &WorkerEnv,
        deadline: Duration,
    ) -> Result<WorkerOutput, ApiError> {
        self.check_open()?;
        let deadline = self
            .inner
            .cfg
            .deadline_cap
            .map_or(deadline, |cap| deadline.min(cap));
        let args = with_now(sub_args, self.now());
        let (code, finished) =
            self.one_shot_ended(&args, env, None, deadline, CAPTURE_DRAIN_GRACE, &|| {})?;
        Ok(WorkerOutput {
            stdout: String::from_utf8_lossy(&finished.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&finished.stderr).into_owned(),
            code,
        })
    }

    fn stream_with_env(
        &self,
        sub_args: &[String],
        env: &WorkerEnv,
        stdin: Option<&[u8]>,
        cancel: &CancelToken,
        on_line: &mut dyn FnMut(&str, WorkerEvent),
    ) -> Result<Value, ApiError> {
        let ended = self.stream_ended(
            sub_args,
            env,
            stdin,
            &|| cancel.is_cancelled(),
            cancel,
            on_line,
        )?;
        ended
            .result
            .finish(&ended.stderr, ended.code)
            .map_err(ApiError::io)
    }

    /// Runs a streamed call to the worker's end. `wait_stop` ends the wait for `uv sync` and, when
    /// it says so before anything starts, stops the call from starting a worker; `kill` kills the
    /// worker's group once it is cancelled, as the bridge's own quit does.
    fn stream_ended(
        &self,
        sub_args: &[String],
        env: &WorkerEnv,
        stdin: Option<&[u8]>,
        wait_stop: &dyn Fn() -> bool,
        kill: &CancelToken,
        on_line: &mut dyn FnMut(&str, WorkerEvent),
    ) -> Result<Ended, ApiError> {
        self.check_open()?;
        let args = with_now(sub_args, self.now());
        if wait_stop() {
            // Nothing is started for a call that was cancelled before it began, `uv sync` included.
            return Err(ApiError::cancelled(format!(
                "worker cancelled: {}",
                sub_command(&args)
            )));
        }
        // The wait for `uv sync` ends when the caller says so; the sync goes on.
        self.ready_unless(wait_stop, sub_command(&args))?;
        let sequence = self.sequence_for(&args)?;
        let env = &*self.guarded_env(&args, stdin, env, sequence.as_ref())?;
        let cfg = &self.inner.cfg;
        let spared = spared_at_quit(&args);
        let command = self.worker_command(&args).worker_env(env);
        let mut command = self.entered(command, sequence.as_ref());
        if let Some(bytes) = stdin {
            command = command.stdin_bytes(bytes);
        }
        let mut result = ResultLine::default();
        let mut each = |bytes: &[u8]| {
            let line = String::from_utf8_lossy(bytes);
            result.feed(&line);
            on_line(&line, WorkerEvent::parse(&line));
        };
        let mut options = RunOptions::new()
            .cancel(kill)
            .cancel(&self.inner.quit.hard)
            .output_limit(self.inner.cfg.output_limit)
            .on_line(&mut each);
        if !spared {
            options = options.cancel(&self.inner.quit.soft);
        }
        let finished = {
            let _counted = self.inner.children.count();
            run(command, options).map_err(|e| cfg.spawn_error(e, "failed to launch worker"))?
        };
        match finished.end {
            End::Cancelled if kill.is_cancelled() => Err(ApiError::cancelled(format!(
                "worker cancelled: {}",
                sub_command(&args)
            ))),
            End::Cancelled | End::Deadline => Err(ApiError::busy("worker pool shut down")),
            End::OutputLimit => Err(ApiError::io(format!(
                "worker printed a line of more than {} without ending it: {}",
                size_text(self.inner.cfg.output_limit),
                sub_command(&args)
            ))),
            End::Exited(status) => Ok(Ended {
                result,
                stderr: String::from_utf8_lossy(&finished.stderr).into_owned(),
                code: status.code(),
            }),
        }
    }

    // --- starting the worker ---------------------------------------------------------------

    fn worker_command(&self, tail: &[String]) -> Command {
        let fleet = self.fleet();
        match &self.inner.cfg.worker {
            Worker::Uv => {
                let project = project_dir(&repo_dir(self.inner.cfg.repo.as_deref()));
                self.inner
                    .cfg
                    .base("uv", fleet.as_ref())
                    .args(["run", "--project"])
                    .arg(project)
                    .arg("arbor-worker")
                    .args(tail)
            }
            Worker::Command { program, args } => self
                .inner
                .cfg
                .base(program, fleet.as_ref())
                .args(args)
                .args(tail),
        }
    }

    fn launch_serve(&self) -> Result<Started, String> {
        self.ready(&CancelToken::new(), "serve")
            .map_err(|e| e.message)?;
        self.entered(self.worker_command(&["serve".to_string()]), None)
            .stdin_pipe()
            .start()
            .map_err(|e| {
                self.inner
                    .cfg
                    .spawn_error(e, "failed to launch worker serve")
                    .message
            })
    }

    /// Before the first call of the run: the project is there and `uv sync` has worked. The wait
    /// for the sync ends, as `Cancelled` with `command` in its text, when `cancel` is cancelled;
    /// the sync itself is not stopped by it.
    fn ready(&self, cancel: &CancelToken, command: &str) -> Result<(), ApiError> {
        self.ready_unless(&|| cancel.is_cancelled(), command)
    }

    /// [`PythonBridge::ready`] for a caller whose reason to stop waiting is a question, not a
    /// token.
    fn ready_unless(&self, stop: &dyn Fn() -> bool, command: &str) -> Result<(), ApiError> {
        let cfg = &self.inner.cfg;
        if !matches!(cfg.worker, Worker::Uv) {
            return Ok(());
        }
        // Before anything starts, `uv sync` included, and asked again on every call: a test that
        // puts the stand-ins in place later gets a bridge that works.
        self.check_stand_in_tools()?;
        let project = project_dir(&repo_dir(self.inner.cfg.repo.as_deref()));
        if let Some(cause) = project_missing(&project) {
            return Err(cfg.needed(cause));
        }
        let (cfg, children) = (Arc::clone(cfg), Arc::clone(&self.inner.children));
        let (quit, fleet) = (self.inner.quit.clone(), self.fleet());
        self.inner
            .sync
            .ensure_unless(stop, move || {
                cfg.uv_sync(&project, &children, &quit, fleet.as_ref())
            })
            .map_err(|stop| match stop {
                sync::Stop::Failed(error) => error,
                sync::Stop::Cancelled => {
                    ApiError::cancelled(format!("worker cancelled: {command}"))
                }
            })
    }

    /// For a bridge made for a test: the real worker starts only when the test's home holds an
    /// executable `claude`, `codex` and `grok` in `.local/bin`, the first folder of the `PATH`
    /// the worker gets. Without them the worker would find the owner's own, further along that
    /// path, and could start them.
    fn check_stand_in_tools(&self) -> Result<(), ApiError> {
        let Some(home) = &self.inner.cfg.test_home else {
            return Ok(());
        };
        let bin = home.join(STAND_IN_FOLDER);
        let missing: Vec<&str> = PROVIDER_TOOLS
            .into_iter()
            .filter(|name| !is_executable_file(&bin.join(name)))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "a bridge made for a test starts the real worker only when {} holds a stand-in \
             (an executable file) for each of claude, codex and grok; missing: {}",
            bin.display(),
            missing.join(", ")
        )))
    }
}

/// Whether `path` is a file (or a link to one) that someone may execute.
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// What a streamed call found once the worker ended.
struct Ended {
    result: ResultLine,
    stderr: String,
    code: Option<i32>,
}

/// The keys one call carries, in every form [`key_forms`] gives, and what hides them from what the
/// call hands back. A key never reaches a line, an event, an answer or an error text; a text that
/// holds none stays as it was, byte for byte.
struct Hider {
    forms: Vec<String>,
}

impl Hider {
    fn of(env: &WorkerEnv) -> Hider {
        let forms = env
            .pairs()
            .iter()
            .filter(|(name, _)| name.ends_with("_API_KEY"))
            .flat_map(|(_, value)| key_forms(value))
            .collect();
        Hider { forms }
    }

    /// `text` with every key the call carried replaced by `***`, and nothing else changed.
    fn text(&self, text: &str) -> String {
        if self.forms.is_empty() {
            return text.to_string();
        }
        redact_keys(text, &self.forms)
    }

    /// `error` with every key the call carried replaced by `***`. No error text holds a key, even
    /// when the worker echoes one in its own message.
    fn error(&self, error: ApiError) -> ApiError {
        if self.forms.is_empty() {
            return error;
        }
        ApiError {
            kind: error.kind,
            message: redact(&error.message, &self.forms),
        }
    }

    /// `value` with every key in a string of it, or in the name of a field, replaced by `***`.
    /// The strings are what the JSON says, with its escapes undone.
    fn value(&self, value: Value) -> Value {
        if self.forms.is_empty() {
            return value;
        }
        match value {
            Value::String(text) => Value::String(self.text(&text)),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.value(v)).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(name, v)| (self.text(&name), self.value(v)))
                    .collect(),
            ),
            other => other,
        }
    }
}
