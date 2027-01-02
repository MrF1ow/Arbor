//! The sync group: a library's remote and shared mode, Sync now, and the conflict a sync can stop
//! on (reading it, resolving each file, continuing or giving up).
//!
//! Each function that asks the worker looks first at every file the worker will read or write
//! for that command ([`worker_files`]), so a link that leaves the library is "Invalid path" and the
//! worker is not asked. The library is named to the hub and to the worker by one path, the one
//! [`paths::existing_library`] gives.
//!
//! # Sync now
//!
//! An idle library is held for the sync, the worker syncs it, and the hub is told how it ended
//! whatever the worker did, so what waited starts and the library is never left held
//! ([`JobRunner::sync_now`]). A library with jobs running or waiting owes the sync, which runs
//! when they end; one held for a conflict refuses it as `Busy`.
//!
//! # A viewer
//!
//! A viewer of a shared library may sync: the worker fetches and pulls for them and refuses only
//! the push, with v0.6.3's "Viewers cannot run write jobs or push…" (`Invalid`). Nothing here asks
//! for the role first, since a sync that has nothing to push is not refused.
//!
//! # Errors
//!
//! The worker's answer is typed and the kind of its error is set from its text, as the bridge's
//! errors allow ([`worker_error`]). Git refusing credentials is read from the worker's exit code
//! (1) and git's own words in its standard error, and is `Auth`; a sync that can't reach the
//! remote is `Io`, as every other git error is.

use std::fs;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::api::{
    call, paths, run_noting_the_hub, typed, worker_error, worker_files, READ_SYNC_CONFLICT,
    SYNC_ABORT, SYNC_CONTINUE, SYNC_NOW, SYNC_RESOLVE, SYNC_SET_REMOTE, SYNC_SET_SHARED, SYNC_SHOW,
    SYNC_STATES,
};
use crate::conflict_session;
use crate::error::{ApiError, ErrorKind};
use crate::events::SyncStateRow;
use crate::job_runner::ManualRun;
use crate::library_paths::resolve_in_root;
use crate::python::rules::worker_deadline;
use crate::python_json::read_like_python;
use crate::remote_address::require_allowed;
use crate::repo_locks::hold_repo_lock_within;
use crate::Core;

pub use super::shared::*;

/// The conflict session a sync leaves in the library.
const CONFLICT_SESSION: &str = ".arbor/sync-conflict.json";

/// What the worker's exit code and standard error say when git was refused credentials, in lower
/// case: https asking for a name or a password it can't ask for, a host that says they are wrong,
/// and ssh with no key the host takes.
const REFUSED_CREDENTIALS: [&str; 6] = [
    "authentication failed",
    "could not read username",
    "could not read password",
    "invalid username or password",
    "permission denied (publickey",
    "too many authentication failures",
];

/// What the bridge says when the worker exits with 1 and printed nothing on its standard output;
/// git's own words follow it.
const EXIT_ONE: &str = "worker failed to start (exit 1): ";

/// `error` as `Auth` when it is the worker's exit 1 with git's refusal of credentials in what it
/// said; any other error is as it was.
fn refused_credentials(error: ApiError) -> ApiError {
    if error.kind != ErrorKind::Io {
        return error;
    }
    let Some(said) = error.message.strip_prefix(EXIT_ONE) else {
        return error;
    };
    let said = said.to_lowercase();
    if REFUSED_CREDENTIALS.iter().any(|words| said.contains(words)) {
        ApiError::auth(error.message)
    } else {
        error
    }
}

/// The kind of a sync command's error: the bridge's own readings, then refused credentials.
fn sync_error(error: ApiError) -> ApiError {
    refused_credentials(worker_error(error))
}

/// Runs one sync command of the worker and gives its answer. The hub is told what it returned, as
/// for every command that names a library ([`run_noting_the_hub`]).
pub(super) fn run(core: &Core, sub: &[String]) -> Result<Value, ApiError> {
    run_noting_the_hub(core, sub).map_err(sync_error)
}

/// [`run`] for a command that names no library the hub knows yet. `starting` is called right before
/// the worker starts, and never when none does ([`crate::PythonBridge::run_json_starting`]).
pub(super) fn run_starting(
    core: &Core,
    sub: &[String],
    starting: &dyn Fn(),
) -> Result<Value, ApiError> {
    core.bridge()
        .run_json_starting(sub, worker_deadline(sub), starting)
        .map_err(sync_error)
}

/// The worker's argument list: its command, the library, then `rest`.
pub(super) fn sub(command: &str, root: &std::path::Path, rest: &[&str]) -> Vec<String> {
    let mut args = vec![
        command.to_string(),
        "--root".to_string(),
        root.to_string_lossy().into_owned(),
    ];
    args.extend(rest.iter().map(|arg| (*arg).to_string()));
    args
}

// --- sync_show ---------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncShowArgs {
    pub root: String,
}

/// A library's sync settings, as the worker prints them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncShow {
    /// The address of the remote the library syncs with, when it has one.
    #[serde(default)]
    pub remote: Option<String>,
    /// Whether a pull merges (a shared library) instead of rebasing.
    pub shared: bool,
    /// Which of git's remotes it is: `arbor`, or `origin` when both have the same address.
    #[serde(default)]
    pub sync_remote: Option<String>,
    /// Said when `origin` is a different address from `arbor`.
    #[serde(default)]
    pub remote_note: Option<String>,
    /// When the user's last good sync here ended, as an RFC 3339 time.
    #[serde(default)]
    pub last_synced_at: Option<String>,
}

/// The library's remote, shared mode and the time of the user's last sync. Syncs nothing.
pub fn sync_show(core: &Core, args: SyncShowArgs) -> Result<SyncShow, ApiError> {
    call(core, &SYNC_SHOW, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::sync_show(&root, &area)?;
        typed(run(core, &sub("sync", &root, &["--show"]))?)
    })
}

// --- sync_set_remote ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSetRemoteArgs {
    pub root: String,
    pub url: String,
}

/// The remote the library syncs with, after it was set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncRemote {
    #[serde(default)]
    pub remote: Option<String>,
}

/// Sets the address the library syncs with.
///
/// Errors: `Invalid` "Only https, ssh and local paths can be a library remote." for an address
/// that is not one of the allowed forms (the text never holds it), before the worker is asked;
/// the worker's own text for an address with a password in it.
pub fn sync_set_remote(core: &Core, args: SyncSetRemoteArgs) -> Result<SyncRemote, ApiError> {
    call(core, &SYNC_SET_REMOTE, args, |core, args| {
        require_allowed(&args.url)?;
        let root = paths::existing_library(&args.root)?;
        typed(run(
            core,
            &sub(
                "sync",
                &root,
                &[format!("--set-remote={}", args.url).as_str()],
            ),
        )?)
    })
}

// --- sync_set_shared ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSetSharedArgs {
    pub root: String,
    pub shared: bool,
}

/// The shared mode the library has now.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncShared {
    pub shared: bool,
}

/// Marks the library as shared (a pull merges) or not (a pull rebases).
pub fn sync_set_shared(core: &Core, args: SyncSetSharedArgs) -> Result<SyncShared, ApiError> {
    call(core, &SYNC_SET_SHARED, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        worker_files::sync_set_shared(&root)?;
        let flag = if args.shared {
            "--shared"
        } else {
            "--no-shared"
        };
        typed(run(core, &sub("sync", &root, &[flag]))?)
    })
}

// --- sync_now ----------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncNowArgs {
    pub root: String,
}

/// What a sync, or the continuing of one, reported.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncReport {
    pub ok: bool,
    /// `pushed`, `up_to_date`, `integrated`, or `conflict` when `ok` is false.
    pub action: String,
    #[serde(default)]
    pub commit: Option<String>,
    /// The files in conflict.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Whether a pull moved the library's head, so the screens read it again.
    #[serde(default)]
    pub head_changed: bool,
}

/// What Sync now gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncNow {
    /// Jobs run or wait in the library: the sync is owed and runs when the last one ends.
    Deferred { running: usize },
    /// The sync ran: what the worker reported.
    Report(SyncReport),
}

/// Syncs the library now, or owes the sync until its jobs end. A conflict is a report with `ok`
/// false and the files, and holds the library until it is continued or aborted.
///
/// Errors: `Busy` while a conflict holds the library (Continue or Abort it first); `Auth` when git
/// is refused credentials; `Invalid` when the library's remote isn't an allowed address ("This
/// library's remote isn't allowed: <address>", no fetch or push run) and for a viewer's push; `Io`
/// for the worker's other texts, offline included. The library is released whichever it was.
pub fn sync_now(core: &Core, args: SyncNowArgs) -> Result<SyncNow, ApiError> {
    call(core, &SYNC_NOW, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::sync_run(&root, &area, false)?;
        match core.runner().sync_now(&root.to_string_lossy())? {
            ManualRun::Deferred { running } => Ok(SyncNow::Deferred { running }),
            ManualRun::Ran(result) => typed(result.map_err(sync_error)?).map(SyncNow::Report),
        }
    })
}

// --- sync_states -------------------------------------------------------------------------------

/// The key the hub knows a configured library by: its path as every call that names it reads it.
/// A path that isn't absolute can't be a library the hub holds, and is kept as written.
fn hub_key(path: &str) -> String {
    paths::absolute_root(path).map_or_else(
        |_| path.to_string(),
        |root| root.to_string_lossy().into_owned(),
    )
}

/// The sync state of every library the settings list (`idle`, `queued`, `syncing` or `conflict`,
/// and how many of its jobs run), and of any other library the hub is working on: what the last
/// `SyncState` event said, for a screen that was not listening when it was sent. A library held for
/// a conflict that nobody has looked at yet is found from its session file first.
pub fn sync_states(core: &Core) -> Result<Vec<SyncStateRow>, ApiError> {
    call(core, &SYNC_STATES, (), |core, ()| {
        let roots: Vec<String> = core
            .settings()?
            .knowledge_roots
            .iter()
            .map(|entry| hub_key(&entry.path))
            .collect();
        Ok(core.runner().hub().sync_states(&roots))
    })
}

// --- sync_resolve ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncResolveArgs {
    pub root: String,
    /// A file of the conflict, as the conflict lists it.
    pub path: String,
    /// `mine`, `theirs` or `edit`.
    pub side: String,
    /// The whole file, for `edit`.
    pub content: Option<String>,
}

/// A recorded choice.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncResolved {
    pub ok: bool,
    pub path: String,
}

/// The sides a file's resolution can take.
const SIDES: [&str; 3] = ["mine", "theirs", "edit"];

/// Whether the conflict session says `path` is one of its files. `None` when there is no session
/// to read, or it isn't JSON: the worker has its own words for both.
fn is_conflict_file(root: &std::path::Path, path: &str) -> Option<bool> {
    let session = resolve_in_root(root, CONFLICT_SESSION).ok()?;
    let text = fs::read_to_string(session).ok()?;
    let doc = read_like_python(&text)?;
    let files = doc.get("files").and_then(Value::as_array)?;
    Some(
        files
            .iter()
            .any(|file| file.get("path").and_then(Value::as_str) == Some(path)),
    )
}

/// Records which side of a conflicted file to keep, or the text to write instead. Nothing is
/// written in the library but the conflict session; the choice is applied by [`sync_continue`].
///
/// `content` is sent as one argument of the worker's command, as v0.6.3 sent it, so a text larger
/// than the system takes in a command line is not sent: the system refuses to start the worker,
/// the answer is `Io` with the system's words ("… failed to launch worker: Argument list too long
/// (os error 7)"), and the conflict session is left as it was. A server that stays up is asked
/// the same way, so it fails the same way.
///
/// Errors: `Invalid` for a side that isn't one of the three, `edit` with no content, a NUL byte in
/// the path or the content, and a path the conflict doesn't list ("Unknown conflict path: …");
/// the worker's own text when there is no conflict ("No sync conflict session is open.") and for a
/// binary file.
pub fn sync_resolve(core: &Core, args: SyncResolveArgs) -> Result<SyncResolved, ApiError> {
    call(core, &SYNC_RESOLVE, args, |core, args| {
        if !SIDES.contains(&args.side.as_str()) {
            return Err(ApiError::invalid(format!("Invalid side: {}", args.side)));
        }
        if args.side == "edit" && args.content.is_none() {
            return Err(ApiError::invalid("--content is required for side edit"));
        }
        let has_nul = |text: &str| text.contains('\0');
        if has_nul(&args.path) || args.content.as_deref().is_some_and(has_nul) {
            return Err(ApiError::invalid(
                "A conflict path or text can't hold a NUL byte.",
            ));
        }
        let root = paths::existing_library(&args.root)?;
        worker_files::sync_resolve(&root)?;
        if is_conflict_file(&root, &args.path) == Some(false) {
            return Err(ApiError::invalid(format!(
                "Unknown conflict path: {}",
                args.path
            )));
        }
        // Each value is one argument with its option (`--path=<path>`): the worker's parser takes a
        // value that starts with `-` for an option, and a text a person edits can (`---` front
        // matter), or be empty.
        let path = format!("--path={}", args.path);
        let mut rest = vec![path.as_str(), "--side", args.side.as_str()];
        let content = args
            .content
            .as_ref()
            .map(|text| format!("--content={text}"));
        rest.extend(content.as_deref());
        typed(run(core, &sub("sync-resolve", &root, &rest))?)
    })
}

// --- sync_continue, sync_abort -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncContinueArgs {
    pub root: String,
}

/// Goes on with a sync once each conflicted file has a choice. A good end releases the library's
/// jobs; a new conflict, or a failure, keeps it held.
///
/// Errors: `Busy` when the library has no conflict, or while jobs of it still run; `Invalid` for a
/// conflict session that is not what a sync writes ([`conflict_session`]; an abort drops it);
/// the worker's text when a file has no choice ("No resolution for <path>") or is binary, and for any failure
/// of git, `Auth` for refused credentials.
pub fn sync_continue(core: &Core, args: SyncContinueArgs) -> Result<SyncReport, ApiError> {
    call(core, &SYNC_CONTINUE, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::sync_run(&root, &area, true)?;
        let key = root.to_string_lossy().into_owned();
        let hub = core.runner().hub();
        hub.refresh_conflict_hold(&key);
        hub.check_conflict_action(&key)?;
        // The session is looked at under the library's lock, so a commit or sync at work is over
        // and has left the file as it will be. The worker takes the lock itself.
        let lock = hold_repo_lock_within(&root, core.lock_waits().import_repo_lock)?;
        worker_files::sync_run(&root, &area, true)?;
        conflict_session::check(core.git(), &root, CONFLICT_SESSION)?;
        drop(lock);
        let answer = run(core, &sub("sync-continue", &root, &[]))?;
        if answer.get("ok").and_then(Value::as_bool) == Some(true) {
            core.runner().advance(hub.conflict_resolved(&key));
        }
        typed(answer)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAbortArgs {
    pub root: String,
}

/// What an abort did.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncAborted {
    pub ok: bool,
    pub action: String,
    /// Whether a conflict session was open.
    #[serde(default)]
    pub had_conflict: bool,
}

/// Gives up a sync conflict: the session is dropped, local commits stay, and the library's jobs
/// go on.
///
/// Errors: `Busy` when the library has no conflict, or while jobs of it still run.
pub fn sync_abort(core: &Core, args: SyncAbortArgs) -> Result<SyncAborted, ApiError> {
    call(core, &SYNC_ABORT, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        worker_files::sync_abort(&root)?;
        let key = root.to_string_lossy().into_owned();
        let hub = core.runner().hub();
        hub.refresh_conflict_hold(&key);
        hub.check_conflict_action(&key)?;
        let answer = run(core, &sub("sync-abort", &root, &[]))?;
        core.runner().advance(hub.conflict_resolved(&key));
        typed(answer)
    })
}

// --- read_sync_conflict ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSyncConflictArgs {
    pub root: String,
}

/// One file of a conflict. The text of each side is there for a text file only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncConflictFile {
    pub path: String,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub mine: Option<String>,
    #[serde(default)]
    pub theirs: Option<String>,
    /// The side chosen so far: `mine`, `theirs` or `edit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_content: Option<String>,
    /// What the file holds that is not named above, kept as it is.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The conflict a sync stopped on: how it was being brought in, from where, and each file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SyncConflict {
    /// `rebase` or `merge`.
    pub strategy: String,
    pub upstream: String,
    pub branch: String,
    pub files: Vec<SyncConflictFile>,
    /// What the session holds that is not named above, kept as it is.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The open conflict session of the library.
///
/// Errors: `NotFound` "File not found: .arbor/sync-conflict.json" when no sync has stopped on a
/// conflict; `Io` with the parser's text for a file that isn't a session.
pub fn read_sync_conflict(
    core: &Core,
    args: ReadSyncConflictArgs,
) -> Result<SyncConflict, ApiError> {
    call(core, &READ_SYNC_CONFLICT, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let path = resolve_in_root(&root, CONFLICT_SESSION)?;
        let text = fs::read_to_string(path).map_err(|e| ApiError::io(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| ApiError::io(e.to_string()))
    })
}
