//! The one place Core starts a child process.
//!
//! Every child (the Python worker, `uv`, `git`, the login shell that is asked for the `PATH`, the
//! program that opens a System Settings pane) starts here, so the rules that make a child safe
//! hold for all of them and no caller has to remember them:
//!
//! * the child leads a new session (`setsid`), so it has no controlling terminal and nothing it
//!   starts can prompt on one, and a deadline kills the whole group it leads;
//! * its standard input is `/dev/null`, unless the caller gives it bytes to read;
//! * it never gets the 14 variables a Claude Code terminal sets, nor a key variable from the shell
//!   the app was started in (see [`env`]);
//! * the program, its arguments and its variables are passed as they are, with no shell.
//!
//! [`run`] drives one child to its end with both output pipes drained, an optional deadline and
//! an optional [`CancelToken`]. [`Command::start`] hands back a long-lived child for the one
//! caller that keeps one (the worker's `serve` loop).
//!
//! A reader of a pipe never outlives the call: [`run`] reads in the calling thread, with `poll`,
//! so there are no reader threads to leak. When the child ends while a grandchild still holds a
//! pipe open, the call goes on reading for [`DRAIN_GRACE`], then returns what it has and closes
//! its end; the grandchild is left alone, as it would be after a plain `wait`.
//!
//! A call is bounded by its limits however the child behaves. The deadline, the cancel token and
//! the drain grace are looked at after every chunk read and between the lines of a chunk, so a
//! child that never stops printing, or a callback that is slow, can't hold a call past them; no
//! line is passed once one is reached. (One call of the callback itself is the caller's own.) And
//! what a call keeps is bounded too: past [`OUTPUT_LIMIT`] of standard output, or one line that
//! long without an end, the group is killed and the call ends as [`End::OutputLimit`], with
//! nothing of the output given, so a cut-off output is never taken for a whole one.
//!
//! A child can also be entered in a [`Fleet`] when it starts ([`Command::in_fleet`]), which is how
//! a quit ends the children of a Core without waiting for the threads that drive them.
//!
//! No descriptor of ours reaches a child but its standard three. Between the fork and the
//! program's start every descriptor above them is marked close-on-exec (see [`Command::start`]),
//! so a pipe or a socket any thread of the app made, and has not yet marked itself, is closed in
//! the child when its program starts.
//!
//! On macOS the first `fork` of a process waits, on the forking thread, until the system's
//! notification library has finished its set-up (the crate's `fork_ready` module says why): a
//! `fork` made while another thread is in that set-up kills its child inside `fork`.

mod drive;
pub mod env;
mod fleet;
mod group;
pub mod path;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::worker_env::WorkerEnv;

pub use drive::{End, Finished, RunOptions, DRAIN_GRACE, GENTLE_GRACE, OUTPUT_LIMIT, STDERR_KEEP};
#[doc(hidden)]
pub use fleet::StartStage;
pub use fleet::{Fleet, Sequence};
pub use group::Group;
/// The write end of a long-lived child's standard input, for the one caller that keeps one.
pub use std::process::ChildStdin;

/// The most descriptors the child's closure between fork and exec looks at. The limit of the
/// process is read before the fork, and the closure looks at no more than this of it, so what it
/// costs is bounded however high the limit is set (it may be unlimited). The app opens a few
/// dozen descriptors; one numbered at or above this stays as its maker made it.
const FD_SCAN_CAP: libc::c_int = 4096;

/// How many descriptors, from 3 up, the closure between fork and exec looks at: the process's
/// limit on open files, at most [`FD_SCAN_CAP`].
fn fd_scan_limit() -> libc::c_int {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` stores a `rlimit` at the pointer given, which is valid for it.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    if got == -1 || limit.rlim_cur > FD_SCAN_CAP as libc::rlim_t {
        return FD_SCAN_CAP;
    }
    limit.rlim_cur as libc::c_int
}

/// What a child's standard input is.
enum Stdin {
    Null,
    Pipe,
    Bytes(Vec<u8>),
}

/// Why a child could not be started or driven.
#[derive(Debug)]
pub enum SpawnError {
    /// The call asked for something no child can be given: a NUL byte in an argument, or a
    /// variable that is never passed.
    Refused(String),
    /// The system could not start the program (it is missing, not executable, ...).
    Start(io::Error),
    /// Waiting for the child or reading its output failed.
    Io(io::Error),
    /// The [`Fleet`] the child was to be entered in is closed: Arbor is quitting, and no child
    /// starts any more.
    Quitting,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpawnError::Refused(message) => f.write_str(message),
            SpawnError::Start(e) | SpawnError::Io(e) => write!(f, "{e}"),
            SpawnError::Quitting => f.write_str("Arbor is quitting."),
        }
    }
}

impl std::error::Error for SpawnError {}

/// A child to start. Nothing runs until [`run`] or [`Command::start`].
///
/// Its `Debug` shows the program, the arguments, the folder, the names of the variables and the
/// size of the input, and never a value of a variable nor the input itself: a command is built
/// with keys in its variables and a prompt in its input.
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
    /// Variables taken out of what the child inherits, besides the withheld ones.
    unset: Vec<OsString>,
    path: Option<OsString>,
    stdin: Stdin,
    refused: Option<String>,
    /// The fleet the child is entered in, and whether a quit spares it.
    fleet: Option<(Fleet, bool)>,
    /// Whether the child is a call of a [`Sequence`].
    in_sequence: bool,
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&OsStr> = self.env.iter().map(|(name, _)| name.as_os_str()).collect();
        if self.path.is_some() {
            names.push(OsStr::new("PATH"));
        }
        let input = match &self.stdin {
            Stdin::Null => "/dev/null".to_string(),
            Stdin::Pipe => "a pipe".to_string(),
            Stdin::Bytes(bytes) => format!("{} bytes", bytes.len()),
        };
        f.debug_struct("Command")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("variables", &names)
            .field("stdin", &format_args!("{input}"))
            .field("refused", &self.refused)
            .finish()
    }
}

impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Command {
        Command {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            unset: Vec::new(),
            path: None,
            stdin: Stdin::Null,
            refused: None,
            fleet: None,
            in_sequence: false,
        }
    }

    /// Enters the child in `fleet` when it starts, so a quit can end it. `spared` is for a commit
    /// or a sync, which a quit lets finish (see [`Fleet`]). A child that is started after the
    /// fleet closed is not made: the start fails as [`SpawnError::Quitting`].
    pub fn in_fleet(mut self, fleet: &Fleet, spared: bool) -> Command {
        self.fleet = Some((fleet.clone(), spared));
        self
    }

    /// Enters the child in the fleet of `sequence`, spared, as a call of that sequence: a quit
    /// that comes while the sequence is held lets this call start and finish.
    pub(crate) fn in_sequence(mut self, sequence: &Sequence) -> Command {
        self.fleet = Some((sequence.fleet(), true));
        self.in_sequence = true;
        self
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Command {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    pub fn current_dir(mut self, dir: impl AsRef<Path>) -> Command {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Sets a variable for the child. A name from [`env::AGENT_ENV_VARS`] or
    /// [`env::KEY_ENV_VARS`] is refused when the child is started: the first group is never
    /// passed, and the second only through [`Command::worker_env`].
    pub fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Command {
        let name = name.as_ref();
        if env::is_withheld(&name.to_string_lossy()) {
            self.refuse(format!(
                "the variable {} is never passed to a child process",
                name.to_string_lossy()
            ));
        } else {
            self.env
                .push((name.to_os_string(), value.as_ref().to_os_string()));
        }
        self
    }

    /// Takes `name` out of the variables the child inherits from the app, for a variable the
    /// child must not get from the shell the app was started in. A variable set by name with
    /// [`Command::env`] is still passed.
    pub fn env_remove(mut self, name: impl AsRef<OsStr>) -> Command {
        self.unset.push(name.as_ref().to_os_string());
        self
    }

    /// Sets what the Python worker is given for one command: the provider's address, and (when
    /// not blocked) its key. These are the only key variables any child gets.
    pub fn worker_env(self, worker: &WorkerEnv) -> Command {
        self.worker_pairs(worker.pairs())
    }

    /// The pairs of [`Command::worker_env`]: the worker's three key variables go in as they are,
    /// any other name as with [`Command::env`], which refuses a withheld one.
    fn worker_pairs(mut self, pairs: &[(String, String)]) -> Command {
        for (name, value) in pairs {
            if env::WORKER_KEY_VARS.contains(&name.as_str()) {
                self.env.push((name.into(), value.into()));
            } else {
                self = self.env(name, value);
            }
        }
        self
    }

    /// The child's `PATH`, instead of the one the app has.
    pub fn path(mut self, path: impl AsRef<OsStr>) -> Command {
        self.path = Some(path.as_ref().to_os_string());
        self
    }

    /// Gives the child these bytes on standard input, then end of file. Without this (and
    /// without [`Command::stdin_pipe`]) its standard input is `/dev/null`.
    pub fn stdin_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Command {
        self.stdin = Stdin::Bytes(bytes.into());
        self
    }

    /// Gives the caller the child's standard input, for a child that is talked to over time.
    pub fn stdin_pipe(mut self) -> Command {
        self.stdin = Stdin::Pipe;
        self
    }

    fn refuse(&mut self, message: String) {
        self.refused.get_or_insert(message);
    }

    /// The program and arguments as one line, for a message. Arguments are shown as they are.
    pub fn display(&self) -> String {
        let mut line = self.program.to_string_lossy().into_owned();
        for arg in &self.args {
            line.push(' ');
            line.push_str(&arg.to_string_lossy());
        }
        line
    }

    fn check(&self) -> Result<(), SpawnError> {
        if let Some(message) = &self.refused {
            return Err(SpawnError::Refused(message.clone()));
        }
        let has_nul = |s: &OsStr| s.as_bytes().contains(&0);
        let bad = has_nul(&self.program)
            || self.args.iter().any(|a| has_nul(a))
            || self.cwd.as_ref().is_some_and(|d| has_nul(d.as_os_str()))
            || self.path.as_ref().is_some_and(|p| has_nul(p))
            || self.unset.iter().any(|n| has_nul(n))
            || self.env.iter().any(|(k, v)| has_nul(k) || has_nul(v));
        if bad {
            return Err(SpawnError::Refused(
                "an argument or variable has a NUL byte in it, which no process can be given"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Starts the child, in a session of its own.
    pub fn start(self) -> Result<Started, SpawnError> {
        self.check()?;
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args);
        for name in env::AGENT_ENV_VARS.iter().chain(env::KEY_ENV_VARS.iter()) {
            command.env_remove(name);
        }
        for name in &self.unset {
            command.env_remove(name);
        }
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        for (name, value) in &self.env {
            command.env(name, value);
        }
        if let Some(dir) = &self.cwd {
            command.current_dir(dir);
        }
        command
            .stdin(match self.stdin {
                Stdin::Null => Stdio::null(),
                Stdin::Pipe | Stdin::Bytes(_) => Stdio::piped(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The descriptors the closure looks at, read before the fork: the closure may only call
        // what is async-signal-safe.
        let scan_to = fd_scan_limit();
        // SAFETY: the closure runs between fork and exec, where only async-signal-safe calls are
        // allowed: `setsid` and `fcntl` are, and the closure allocates and locks nothing. A
        // failure is reported as the raw OS error, which builds no string. `process_group` is not
        // also used (a process that already leads a group can't start a session).
        //
        // Why the loop: the standard library makes a pipe and only then marks it close-on-exec,
        // in two steps, on macOS, and a socket another thread of the app is making is the same.
        // A fork between the steps keeps that descriptor open in the child, and a child that
        // lives long (a grandchild left on purpose, the worker's `serve`) then keeps a port
        // bound or a connection open for as long as it runs. So after `setsid` every descriptor
        // from 3 up to the limit (at most `FD_SCAN_CAP`) is marked close-on-exec: the flag is set,
        // not the descriptor closed, because the standard library's own pipe that reports a
        // failed start must stay open until the program starts, and it already has the flag. A
        // descriptor that is not open is skipped, and one that already has the flag is left.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let mut fd = 3;
                while fd < scan_to {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                    fd += 1;
                }
                Ok(())
            });
        }
        // A `fork` while another thread is in the first use of the system's notification library
        // kills the child inside `fork` (see the crate's `fork_ready` module).
        crate::fork_ready::before_fork();
        // The one call that starts the child: a fleet, when there is one, makes it and enters it,
        // so a close that comes meanwhile does not miss it.
        let mut start = || command.spawn();
        let (mut child, lease) = match &self.fleet {
            Some((fleet, spared)) => {
                let (child, lease) =
                    fleet
                        .start(*spared, self.in_sequence, start)
                        .map_err(|error| match error {
                            fleet::StartError::Closed => SpawnError::Quitting,
                            fleet::StartError::Spawn(e) => SpawnError::Start(e),
                        })?;
                (child, Some(lease))
            }
            None => (start().map_err(SpawnError::Start)?, None),
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let input = match self.stdin {
            Stdin::Bytes(bytes) => bytes,
            _ => Vec::new(),
        };
        let group = group::Group::new(child, lease);
        match (stdout, stderr) {
            (Some(stdout), Some(stderr)) => Ok(Started {
                group,
                stdin,
                stdout,
                stderr,
                input,
            }),
            // Both were asked for as pipes; the child is killed and waited for by `group`'s drop.
            _ => Err(SpawnError::Io(io::Error::other("a child pipe is missing"))),
        }
    }
}

/// A running child: its group, and the ends of its pipes.
pub struct Started {
    pub group: Group,
    /// Present when the caller asked for [`Command::stdin_pipe`] or [`Command::stdin_bytes`].
    pub stdin: Option<ChildStdin>,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
    /// What [`run`] writes to `stdin` (empty for a child talked to over time).
    input: Vec<u8>,
}

/// Whether the step every child's start takes before the fork is done in this process: the
/// system's notification library has finished its set-up. For the test that a start takes it.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn fork_step_done() -> bool {
    crate::fork_ready::is_done()
}

/// Starts `command` and runs it to its end, or until the deadline or the cancel in `options`.
///
/// A cancel token that is already set is looked at before anything is started: no child is
/// started, and the call ends as [`End::Cancelled`] with no process id.
pub fn run(command: Command, options: RunOptions<'_>) -> Result<Finished, SpawnError> {
    if options.is_cancelled() {
        command.check()?;
        return Ok(Finished {
            pid: None,
            end: End::Cancelled,
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
    }
    drive::drive(command.start()?, options)
}

/// Asks a call to stop, at any moment: before it starts, nothing is started; while the child runs,
/// its group is killed within a few milliseconds; after the child has ended, while its lines are
/// being passed and while the drain grace runs, no signal is sent (the leader was waited for, so
/// its number is no longer ours) and the call ends at once. In every case the call returns
/// [`End::Cancelled`]. A call that asked for [`RunOptions::stop_gently`] gives its group
/// [`GENTLE_GRACE`] to end before the kill.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A size as a message says it: `64 MiB`, `8 KiB`, or `1000 bytes` for what is neither.
pub fn size_text(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// How often a call that waits for a child looks at the clock, the cancel token and the child.
pub const TICK: Duration = Duration::from_millis(10);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_withheld_variable_is_refused_when_the_child_starts() {
        let result = Command::new("true").env("CLAUDECODE", "1").start();
        assert!(matches!(result, Err(SpawnError::Refused(_))));
        let result = Command::new("true").env("OPENAI_API_KEY", "x").start();
        assert!(matches!(result, Err(SpawnError::Refused(_))));
    }

    #[test]
    fn a_worker_env_passes_the_workers_three_variables_and_refuses_any_other_withheld_name() {
        let pair = |name: &str| vec![(name.to_string(), "x".to_string())];
        for name in env::WORKER_KEY_VARS {
            let command = Command::new("true").worker_pairs(&pair(name));
            assert!(command.refused.is_none(), "{name}");
            assert_eq!(command.env.len(), 1, "{name}");
        }
        for name in env::KEY_ENV_VARS
            .iter()
            .chain(env::AGENT_ENV_VARS.iter())
            .filter(|name| !env::WORKER_KEY_VARS.contains(name))
        {
            let command = Command::new("true").worker_pairs(&pair(name));
            assert!(command.refused.is_some(), "{name} was passed");
            assert!(command.env.is_empty(), "{name} was set");
        }
        let command = Command::new("true").worker_pairs(&pair("ARBOR_OLLAMA_BASE_URL"));
        assert!(command.refused.is_none());
        assert_eq!(command.env.len(), 1);
    }

    #[test]
    fn a_size_is_said_in_the_biggest_unit_it_is_a_whole_number_of() {
        let table = [
            (64 * 1024 * 1024, "64 MiB"),
            (1024 * 1024, "1 MiB"),
            (3 * 1024 * 1024, "3 MiB"),
            (8 * 1024, "8 KiB"),
            (1024, "1 KiB"),
            (1000, "1000 bytes"),
            (1024 * 1024 + 1, "1048577 bytes"),
            (1024 * 1024 + 1024, "1025 KiB"),
            (0, "0 bytes"),
            (1, "1 bytes"),
        ];
        for (bytes, said) in table {
            assert_eq!(size_text(bytes), said, "{bytes}");
        }
    }

    #[test]
    fn a_nul_byte_is_refused_not_a_panic() {
        let result = Command::new("true").arg("a\0b").start();
        assert!(matches!(result, Err(SpawnError::Refused(_))));
    }
}
