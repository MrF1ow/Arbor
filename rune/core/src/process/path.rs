//! The `PATH` a child gets, as v0.6.3 worked it out: an app started from Finder has a short one,
//! so the tools a user installed (`claude`, `codex`, `grok`, `uv`, `git`) wouldn't be found.
//!
//! In order: the login shell's `PATH` (asked once, given 3 seconds), the folders tools are
//! usually installed in under the home folder, Homebrew's two, and last the `PATH` the app has.
//! A folder that is named twice is kept once, where it first appears.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use super::{run, Command, End, RunOptions, OUTPUT_LIMIT};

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

/// Asks `shell`, as an interactive login shell, for its `PATH`. `None` if it fails, prints none,
/// takes longer than `limit` (it is killed then), or prints more than [`OUTPUT_LIMIT`] (the shell
/// is killed, and what it printed is cut off, so none of it is taken for the `PATH`).
pub fn login_shell_path_with(shell: &Path, limit: Duration) -> Option<String> {
    login_shell_path_capped(shell, limit, OUTPUT_LIMIT)
}

/// [`login_shell_path_with`] with a smaller output limit, for a test.
pub fn login_shell_path_capped(
    shell: &Path,
    limit: Duration,
    output_limit: usize,
) -> Option<String> {
    let command = Command::new(shell)
        .arg("-ilc")
        .arg(format!("printf \"{MARK}%s{MARK}\" \"$PATH\""));
    let finished = run(
        command,
        RunOptions::new().deadline(limit).output_limit(output_limit),
    )
    .ok()?;
    match finished.end {
        End::Exited(status) if status.success() => {
            extract_login_shell_path(&String::from_utf8_lossy(&finished.stdout))
        }
        _ => None,
    }
}

static LOGIN_SHELL_PATH: OnceLock<Option<String>> = OnceLock::new();

/// The login shell's `PATH`, asked once for the whole run. Only macOS asks: an app started from
/// Finder is the only case where it has less than the user's shell.
///
/// The question has a limit of [`LOGIN_SHELL_LIMIT`] (3 seconds), and that is the only thing that
/// stops it: it takes no [`super::CancelToken`], so a quit that comes while the shell is still
/// starting waits for the shell or the limit. That is left as it is here; making a quit cut it
/// short is the business of the code that quits.
fn cached_login_shell_path() -> Option<&'static str> {
    LOGIN_SHELL_PATH
        .get_or_init(|| {
            if !cfg!(target_os = "macos") {
                return None;
            }
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
            login_shell_path_with(Path::new(&shell), LOGIN_SHELL_LIMIT)
        })
        .as_deref()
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

    /// The `PATH` value, from the `PATH` the app has now.
    pub fn value(&self) -> OsString {
        let login = if self.login_shell {
            cached_login_shell_path()
        } else {
            None
        };
        let current = std::env::var("PATH").ok();
        augmented_path_from(self.home.as_deref(), login, current.as_deref())
    }
}
