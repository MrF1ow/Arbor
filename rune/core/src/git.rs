//! Runs `git` for Core, and never waits for a person.
//!
//! Every call goes through [`crate::process`], so `git` starts in a session of its own with no
//! controlling terminal and with `/dev/null` as its input. On top of that:
//!
//! * `GIT_TERMINAL_PROMPT=0`, so a command that needs a user name or password fails with git's
//!   own "terminal prompts disabled" instead of asking;
//! * a deadline per call (120 seconds by default, from [`crate::Timings`]). Past it the whole
//!   group is stopped and the call fails as `git took too long: <command>`. A stop (the deadline,
//!   a cancel, the output limit) is gentle: the group is sent SIGTERM and given half a second to
//!   end, so `git` removes its lock files (`.git/index.lock`), and is killed after that in every
//!   case, in case a hook or `ssh` ignored the first signal. A call whose token is already
//!   cancelled starts nothing;
//! * `GIT_LITERAL_PATHSPECS=1`, so every path is a plain name, never a pattern, and none of the
//!   variables that point git at another repository ([`REPOSITORY_ENV_VARS`]) reaches it;
//! * `--` before every path or URL. The paths are a separate argument of [`Git::run`], so a
//!   caller can't put one among the options, and a name that starts with `-` stays a name.
//!
//! What else could make `git` wait for a person, and what happens with it here. The user's own
//! git setup is left alone beyond what is said above.
//!
//! * A credential helper that asks on a terminal, `ssh` asking about a host key or a key's
//!   passphrase, a hook, an editor: they read `/dev/tty` or standard input, and there is neither a
//!   terminal nor input, so they fail at once and git reports it.
//! * `core.askPass`, `GIT_ASKPASS` and `SSH_ASKPASS` name a program that may show a window. That
//!   program is kept: a window is how a person signs in over https from an app. If nobody
//!   answers, the deadline ends the call.
//! * A signing passphrase (`commit.gpgsign`) asked by a graphical pinentry waits the same way and
//!   ends at the deadline; a terminal pinentry fails at once.
//! * A pager only starts when output is a terminal, and the output here is a pipe.
//!
//! Output is kept as bytes: git's output and the names in it can be anything. [`GitOutput`]
//! decodes lossily when asked for text.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::Path;
use std::time::Duration;

use crate::error::ApiError;
use crate::process::path::ToolPath;
use crate::process::{
    run, size_text, CancelToken, Command, End, Fleet, RunOptions, Sequence, SpawnError,
    OUTPUT_LIMIT,
};
use crate::redact::redact;

/// The variables that point `git` at a repository, a work tree or an index: what
/// `git rev-parse --local-env-vars` lists, less `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT`,
/// which carry a user's own settings. A call is about the folder it is given, so none of them
/// reaches `git`, whatever the shell the app was started from (a hook's, say) has set.
pub const REPOSITORY_ENV_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// The longest command text in a message; more is cut.
const COMMAND_SHOWN: usize = 200;

/// What a finished `git` call wrote. Its `Debug` gives the sizes of what was written, not the text.
#[derive(Clone)]
pub struct GitOutput {
    /// The exit code; `None` if `git` was ended by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl fmt::Debug for GitOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitOutput")
            .field("code", &self.code)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Standard output as text, with anything that isn't UTF-8 replaced by U+FFFD.
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Standard error as text, with anything that isn't UTF-8 replaced by U+FFFD.
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// The way Core runs `git`. Its `Debug` shows the names of the variables it sets, not their values.
#[derive(Clone)]
pub struct Git {
    program: OsString,
    deadline: Duration,
    path: ToolPath,
    env: Vec<(OsString, OsString)>,
    cancel: Option<CancelToken>,
    output_limit: usize,
    /// Where every `git` this starts is entered, so that a quit can end it.
    fleet: Option<Fleet>,
    /// The sequence every call is part of, when it is one.
    sequence: Option<Sequence>,
}

impl fmt::Debug for Git {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&OsStr> = self.env.iter().map(|(name, _)| name.as_os_str()).collect();
        f.debug_struct("Git")
            .field("program", &self.program)
            .field("deadline", &self.deadline)
            .field("path", &self.path)
            .field("variables", &names)
            .field("cancel", &self.cancel)
            .field("output_limit", &self.output_limit)
            .field("fleet", &self.fleet.is_some())
            .field("sequence", &self.sequence.is_some())
            .finish()
    }
}

impl Git {
    /// `deadline` is how long one call may take; the app uses [`crate::Timings::git_deadline`].
    pub fn new(deadline: Duration, path: ToolPath) -> Git {
        Git {
            program: OsString::from("git"),
            deadline,
            path,
            env: Vec::new(),
            cancel: None,
            output_limit: OUTPUT_LIMIT,
            fleet: None,
            sequence: None,
        }
    }

    /// For tests: finds programs under `home` first and never asks the login shell, and reads no
    /// system-wide git configuration (the user's own is under `HOME`, which tests have scratch).
    pub fn for_test(home: &Path, deadline: Duration) -> Git {
        let mut git = Git::new(deadline, ToolPath::without_login_shell(home.to_path_buf()));
        git.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        git
    }

    /// Sets `name` for every call, for a test that gives git its own configuration file.
    pub fn with_env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Git {
        self.env
            .push((name.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    /// Runs this program in place of `git`: a stand-in in a test.
    pub fn with_program(mut self, program: impl AsRef<OsStr>) -> Git {
        self.program = program.as_ref().to_os_string();
        self
    }

    /// Allows a call this much output instead of [`OUTPUT_LIMIT`]: for a test.
    pub fn with_output_limit(mut self, bytes: usize) -> Git {
        self.output_limit = bytes;
        self
    }

    /// Enters every `git` this starts in `fleet`, so that a quit can end it, and refuses to start
    /// one once the fleet is closed (`Busy` "Arbor is quitting."). A call that commits or syncs
    /// ([`changes_the_library`]) is spared by a quit that is under way and ends only at the
    /// fleet's last kill.
    pub fn with_fleet(mut self, fleet: Fleet) -> Git {
        self.fleet = Some(fleet);
        self
    }

    /// Makes every call of this runner a call of `sequence`: spared by a quit, and made even after
    /// the quit's grace, until the sequence is dropped (see [`Fleet::sequence`]).
    pub(crate) fn in_sequence(&self, sequence: &Sequence) -> Git {
        let mut git = self.clone();
        git.sequence = Some(sequence.clone());
        git
    }

    /// Ends calls in flight, and every later one, as cancelled: used when Arbor quits.
    pub fn with_cancel(mut self, token: CancelToken) -> Git {
        self.cancel = Some(token);
        self
    }

    /// Runs `git <args> [-- <paths>]` in `dir` (as `git -C <dir>`; `dir` must be an absolute
    /// path), or where the app is when there is no `dir`.
    ///
    /// `args` holds the subcommand and its options and arguments that aren't paths, and may not
    /// hold `--`. `paths` holds every file path and URL, and goes after a `--` that is added when
    /// there is any; each is a plain name, never a pattern (`GIT_LITERAL_PATHSPECS=1`). A path
    /// that is an option's value (`rev-parse --git-path info/exclude`, `-C`, `--git-dir`) can't
    /// go in `paths`, as no `--` can come before an option's value: it goes in `args`, and the
    /// caller makes sure it can't start with `-` (an absolute path, or a constant). A non-zero
    /// exit is not an error here: the output says what git said.
    ///
    /// Errors: `Invalid` for a `--` in `args`, a relative `dir` or a NUL byte; `Io` with the
    /// system's text when `git` can't be started; `Io` "git took too long: <command>" at the
    /// deadline; `Io` "git printed more than <limit> of output: <command>" when its output grows
    /// past the limit (the output is cut off and is not given); `Cancelled` once cancelled.
    pub fn run(
        &self,
        dir: Option<&Path>,
        args: &[&str],
        paths: &[&OsStr],
    ) -> Result<GitOutput, ApiError> {
        if args.contains(&"--") {
            return Err(ApiError::invalid(
                "git's arguments can't hold `--`; give the paths separately",
            ));
        }
        let mut command = Command::new(&self.program).path(self.path.value(self.fleet.as_ref()));
        if let Some(dir) = dir {
            if !dir.is_absolute() {
                return Err(ApiError::invalid(format!(
                    "the git folder must be an absolute path: {}",
                    dir.display()
                )));
            }
            command = command.arg("-C").arg(dir);
        }
        command = command.args(args);
        if !paths.is_empty() {
            command = command.arg("--").args(paths);
        }
        // A path is a plain name, never a pattern (`:(exclude)a`, `*.md`), and the call is about
        // the folder it was given, not a repository the app's own environment names.
        command = command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LITERAL_PATHSPECS", "1");
        for name in REPOSITORY_ENV_VARS {
            command = command.env_remove(name);
        }
        for (name, value) in &self.env {
            command = command.env(name, value);
        }
        if let Some(sequence) = &self.sequence {
            command = command.in_sequence(sequence);
        } else if let Some(fleet) = &self.fleet {
            command = command.in_fleet(fleet, changes_the_library(args));
        }
        let shown = shown_command(args, paths);
        // `git` is asked to stop before it is killed: killed outright in the middle of a write it
        // can't remove its lock files, and the next call, ours or the user's, then fails.
        let mut options = RunOptions::new()
            .deadline(self.deadline)
            .output_limit(self.output_limit)
            .stop_gently();
        if let Some(token) = &self.cancel {
            options = options.cancel(token);
        }
        let finished = run(command, options).map_err(|e| match e {
            SpawnError::Refused(message) => ApiError::invalid(message),
            SpawnError::Quitting => ApiError::busy(crate::calls::QUITTING),
            other => ApiError::io(format!("failed to run git: {other}")),
        })?;
        match finished.end {
            End::Exited(status) => Ok(GitOutput {
                code: status.code(),
                stdout: finished.stdout,
                stderr: finished.stderr,
            }),
            End::Deadline => Err(ApiError::io(format!("git took too long: {shown}"))),
            End::OutputLimit => Err(ApiError::io(format!(
                "git printed more than {} of output: {shown}",
                size_text(self.output_limit)
            ))),
            End::Cancelled => Err(ApiError::cancelled(format!("git was cancelled: {shown}"))),
        }
    }
}

/// The subcommands that write to a repository or talk to its remote: what a commit or a sync runs.
/// A quit lets one that is under way finish, since `git` killed in the middle of one leaves the
/// repository half changed (a lock file, a merge not finished) and the next sync has to recover.
const CHANGING_SUBCOMMANDS: [&str; 16] = [
    "add",
    "am",
    "checkout",
    "cherry-pick",
    "commit",
    "fetch",
    "merge",
    "pull",
    "push",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
];

/// Whether `git <args>` is a commit or a sync (or a step of one): see [`CHANGING_SUBCOMMANDS`].
/// A `git` that only reads (`config`, `rev-parse`, `status`, `log`, `diff`, …) is not, and a quit
/// ends it.
pub fn changes_the_library(args: &[&str]) -> bool {
    args.first()
        .is_some_and(|subcommand| CHANGING_SUBCOMMANDS.contains(subcommand))
}

/// The command as a message shows it: `git`, the arguments and the paths, with the user name and
/// password of a URL hidden and a long one cut.
fn shown_command(args: &[&str], paths: &[&OsStr]) -> String {
    let mut line = String::from("git");
    for arg in args {
        line.push(' ');
        line.push_str(arg);
    }
    if !paths.is_empty() {
        line.push_str(" --");
        for path in paths {
            line.push(' ');
            line.push_str(&path.to_string_lossy());
        }
    }
    let line = redact(&line, &[]);
    if line.chars().count() > COMMAND_SHOWN {
        let cut: String = line.chars().take(COMMAND_SHOWN).collect();
        format!("{cut}…")
    } else {
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shown_command_hides_a_urls_credentials_and_is_cut_when_long() {
        let url = OsStr::new("https://me:hunter2@example.com/a.git");
        let shown = shown_command(&["fetch", "--prune"], &[url]);
        assert_eq!(shown, "git fetch --prune -- https://***@example.com/a.git");
        let long = "x".repeat(500);
        let shown = shown_command(&["add"], &[OsStr::new(&long)]);
        assert_eq!(shown.chars().count(), COMMAND_SHOWN + 1);
        assert!(shown.ends_with('…'));
    }
}
