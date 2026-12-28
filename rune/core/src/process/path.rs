//! The `PATH` a child gets, as v0.6.3 worked it out: an app started from Finder has a short one,
//! so the tools a user installed (`claude`, `codex`, `grok`, `uv`, `git`) wouldn't be found.
//!
//! In order: the login shell's `PATH` (asked once, given 3 seconds), the folders tools are
//! usually installed in under the home folder, Homebrew's two, and last the `PATH` the app has.
//! A folder that is named twice is kept once, where it first appears.
//!
//! The login shell is a child like any other: it starts in the caller's [`Fleet`], unspared, so a
//! quit ends it with the rest and a start after the quit is refused. A shell that a quit ended or
//! refused gives no `PATH`, and that non-answer is not kept: only an answer the shell gave, or a
//! failure it made itself, is the answer for the rest of the run.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use super::{run, Command, End, Fleet, RunOptions, SpawnError, OUTPUT_LIMIT};

/// How long the login shell may take to say its `PATH`.
pub const LOGIN_SHELL_LIMIT: Duration = Duration::from_secs(3);

const MARK: &str = "__ARBOR_PATH__";

/// The folders under the home folder that tools are installed in.
const HOME_FOLDERS: [&str; 7] = [
    ".local/bin",
    ".grok/bin",
    ".claude/local",
    ".npm-global/bin",
    ".bun/bin",
    ".volta/bin",
    ".cargo/bin",
];

fn push_segment(seen: &mut HashSet<String>, parts: &mut Vec<String>, segment: &str) {
    if segment.is_empty() || seen.contains(segment) {
        return;
    }
    seen.insert(segment.to_string());
    parts.push(segment.to_string());
}

/// The `PATH` for a child, from what the pieces say. An empty piece counts as absent.
pub fn augmented_path_from(
    home: Option<&Path>,
    login_shell: Option<&str>,
    current: Option<&str>,
) -> OsString {
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    if let Some(login) = login_shell.filter(|path| !path.is_empty()) {
        for segment in login.split(':') {
            push_segment(&mut seen, &mut parts, segment);
        }
    }
    if let Some(home) = home {
        for sub in HOME_FOLDERS {
            push_segment(&mut seen, &mut parts, &home.join(sub).to_string_lossy());
        }
    }
    push_segment(&mut seen, &mut parts, "/opt/homebrew/bin");
    push_segment(&mut seen, &mut parts, "/usr/local/bin");
    if let Some(current) = current.filter(|path| !path.is_empty()) {
        for segment in current.split(':') {
            push_segment(&mut seen, &mut parts, segment);
        }
    }
    OsString::from(parts.join(":"))
}

/// The `PATH` between the two marks in what a login shell printed, or `None` if it printed none.
pub fn extract_login_shell_path(raw: &str) -> Option<String> {
    let start = raw.find(MARK)? + MARK.len();
    let end = raw[start..].find(MARK)? + start;
    let path = raw[start..end].trim();
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// What asking the login shell came to.
enum Asked {
    /// The shell answered, or failed by itself (it is missing, it printed no `PATH`, it ran past
    /// the limit): this is the answer, and it is kept.
    Answer(Option<String>),
    /// A quit ended the shell or refused to start it: there is no answer, and none is kept.
    Cut,
}

/// Asks `shell`, as an interactive login shell, for its `PATH`, and says what that came to.
fn ask(shell: &Path, limit: Duration, output_limit: usize, fleet: Option<&Fleet>) -> Asked {
    let mut command = Command::new(shell)
        .arg("-ilc")
        .arg(format!("printf \"{MARK}%s{MARK}\" \"$PATH\""));
    if let Some(fleet) = fleet {
        command = command.in_fleet(fleet, false);
    }
    let options = RunOptions::new().deadline(limit).output_limit(output_limit);
    let ended_by_a_quit = || fleet.is_some_and(Fleet::is_closed);
    match run(command, options) {
        Err(SpawnError::Quitting) => Asked::Cut,
        Err(_) => Asked::Answer(None),
        Ok(finished) => match finished.end {
            End::Exited(status) if status.success() => Asked::Answer(extract_login_shell_path(
                &String::from_utf8_lossy(&finished.stdout),
            )),
            // A shell that was killed by the quit looks like one that failed: if the fleet is
            // closed, it was not the shell's own doing.
            _ if ended_by_a_quit() => Asked::Cut,
            _ => Asked::Answer(None),
        },
    }
}

/// Asks `shell`, as an interactive login shell, for its `PATH`, in `fleet` when there is one. `None`
/// if it fails, prints none, takes longer than `limit` (it is killed then), prints more than
/// [`OUTPUT_LIMIT`] (the shell is killed, and what it printed is cut off, so none of it is taken
/// for the `PATH`), or a quit ends it or refuses to start it.
pub fn login_shell_path_with(
    shell: &Path,
    limit: Duration,
    fleet: Option<&Fleet>,
) -> Option<String> {
    login_shell_path_capped(shell, limit, OUTPUT_LIMIT, fleet)
}

/// [`login_shell_path_with`] with a smaller output limit, for a test.
pub fn login_shell_path_capped(
    shell: &Path,
    limit: Duration,
    output_limit: usize,
    fleet: Option<&Fleet>,
) -> Option<String> {
    match ask(shell, limit, output_limit, fleet) {
        Asked::Answer(path) => path,
        Asked::Cut => None,
    }
}

/// The login shell's `PATH`, asked once and kept. A holder of its own is for a test with a
/// stand-in shell; the app's is the one [`ToolPath`] asks.
pub struct LoginShellPath {
    /// `None` until the shell has given an answer; then the answer, which may be none.
    kept: Mutex<Option<Option<String>>>,
}

impl LoginShellPath {
    pub const fn new() -> LoginShellPath {
        LoginShellPath {
            kept: Mutex::new(None),
        }
    }

    /// The `PATH` `shell` says, asked the first time and kept from then on, whoever asks. The
    /// question has a limit of `limit`, and a quit that comes meanwhile ends the shell, when
    /// `fleet` is the quitting Core's: the answer is none then, and it is not kept, so a caller
    /// that asks after a start that was refused is not told the quit's non-answer is the shell's.
    /// A caller that comes while the shell is being asked waits for that one question, whose limit
    /// counts from the shell's start: a start that hangs in the system holds those callers until
    /// it returns. Nothing a quit does asks for the `PATH`, so a quit waits for none of them.
    pub fn get(&self, shell: &Path, limit: Duration, fleet: Option<&Fleet>) -> Option<String> {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(answer) = kept.as_ref() {
            return answer.clone();
        }
        match ask(shell, limit, OUTPUT_LIMIT, fleet) {
            Asked::Answer(path) => {
                *kept = Some(path.clone());
                path
            }
            Asked::Cut => None,
        }
    }
}

impl Default for LoginShellPath {
    fn default() -> LoginShellPath {
        LoginShellPath::new()
    }
}

static LOGIN_SHELL_PATH: LoginShellPath = LoginShellPath::new();

/// The program asked for the login shell's `PATH`: `$SHELL`, which is `variable`, or `/bin/zsh`
/// when it is not set.
pub fn login_shell_program(variable: Option<OsString>) -> PathBuf {
    variable
        .filter(|shell| !shell.is_empty())
        .map_or_else(|| PathBuf::from("/bin/zsh"), PathBuf::from)
}

/// The login shell's `PATH`, asked once for the whole run. Only macOS asks: an app started from
/// Finder is the only case where it has less than the user's shell.
///
/// The question has a limit of [`LOGIN_SHELL_LIMIT`] (3 seconds). It is a child of the caller's
/// `fleet` (see [`LoginShellPath::get`]), so a quit that comes while the shell is still starting
/// ends it at once, and the question ends with none; and that is not kept, so only the run's
/// first real answer is.
fn cached_login_shell_path(fleet: Option<&Fleet>) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let shell = login_shell_program(std::env::var_os("SHELL"));
    LOGIN_SHELL_PATH.get(&shell, LOGIN_SHELL_LIMIT, fleet)
}

/// Where a child looks for programs.
#[derive(Clone, Debug, Default)]
pub struct ToolPath {
    home: Option<PathBuf>,
    login_shell: bool,
}

impl ToolPath {
    /// What the app uses: the login shell's `PATH` first. `home` is the folder whose tool
    /// folders (`~/.local/bin`, ...) come next; the app gives it from its `AppDirs`.
    pub fn app(home: Option<PathBuf>) -> ToolPath {
        ToolPath {
            home,
            login_shell: true,
        }
    }

    /// Never asks the login shell, which holds the owner's own tools. Tests and tools use this,
    /// with a scratch folder as `home`, so only what that folder holds comes first.
    pub fn without_login_shell(home: PathBuf) -> ToolPath {
        ToolPath {
            home: Some(home),
            login_shell: false,
        }
    }

    /// The `PATH` value, from the `PATH` the app has now. The login shell, when this asks it,
    /// is a child of `fleet` (the caller's, when it has one), so a quit ends it.
    pub fn value(&self, fleet: Option<&Fleet>) -> OsString {
        let login = if self.login_shell {
            cached_login_shell_path(fleet)
        } else {
            None
        };
        let current = std::env::var("PATH").ok();
        augmented_path_from(self.home.as_deref(), login.as_deref(), current.as_deref())
    }
}
