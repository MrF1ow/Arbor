//! Keeps a library's files from leaving for an address that isn't allowed, whoever asked the
//! worker to run: a sync the user started, one that goes on after a conflict, the owed sync, a job,
//! a grade. The worker syncs by itself after most of the commits it makes, so the guard can't sit
//! only in front of the calls that are a sync.
//!
//! For every call that names a library (`--root`, or the request of `chat`) the bridge reads the
//! library's sync remote with git ([`crate::library_remote`]) and, when an address it can reach is
//! refused:
//!
//! * a call that syncs ([`rules::is_sync_call`]) is not started: it fails as `Invalid` with
//!   "This library's remote isn't allowed: <address>", before any worker, fetch or push, and a
//!   `sync-owed` marker the library has stays where it is;
//! * any other call runs with `GIT_ALLOW_PROTOCOL=none` in its environment (in the request's own
//!   `env` for the `serve` worker, which sets it for that request only and puts the process's
//!   variables back after it), so its own work is saved and committed while the sync the worker
//!   tries after the commit finds every transport closed.
//!
//! When git can't say what the remote is (it couldn't be run, ran out of its 10 seconds or was
//! stopped) the library is treated as refused: a sync fails as `Io` with "This library's remote
//! can't be checked", and any other call runs with the protocols closed. A refused address is
//! never let through for want of an answer, and a grade is never stopped by one.
//!
//! The calls that set an address are judged on the address they carry, since it is the one the
//! worker is about to store or clone from: `sync --set-remote` and `library-join --url`. They fail
//! as `Invalid` with the text an api entry gives. The other three forms of `sync` that aren't a
//! sync (`--show`, `--shared`, `--no-shared`) run as any other call does, so a good address can be
//! set on a library whose old one is refused: none of them fetches or pushes.

use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use crate::error::ApiError;
use crate::git::Git;
use crate::library_remote::{check, refusal_text, RemoteCheck};
use crate::remote_address::require_allowed;
use crate::worker_env::WorkerEnv;

use super::rules::{address_given, is_sync_call, library_of};

/// The variable that closes every transport git has.
pub const PROTOCOLS_VAR: &str = "GIT_ALLOW_PROTOCOL";
/// Its value for a library whose remote is refused: no protocol is allowed.
pub const NO_PROTOCOLS: &str = "none";

/// How long one of the `git` calls of the check may take.
pub const GIT_DEADLINE: Duration = Duration::from_secs(10);

/// What a sync says when git could not tell what the library's remote is.
pub const UNCHECKED: &str = "This library's remote can't be checked: ";

/// The environment `args` runs with, or the error that stops the call. `git` is the one the check
/// asks, with the environment the worker's own `git` has.
pub(super) fn guard<'a>(
    git: &Git,
    args: &[String],
    stdin: Option<&[u8]>,
    env: &'a WorkerEnv,
) -> Result<Cow<'a, WorkerEnv>, ApiError> {
    if let Some(address) = address_given(args) {
        require_allowed(address)?;
    }
    let Some(root) = library_of(args, stdin) else {
        return Ok(Cow::Borrowed(env));
    };
    let closed = || Ok(Cow::Owned(env.with_pair(PROTOCOLS_VAR, NO_PROTOCOLS)));
    match check(git, Path::new(&root)) {
        RemoteCheck::NoRemote | RemoteCheck::Allowed => Ok(Cow::Borrowed(env)),
        RemoteCheck::Refused(shown) if is_sync_call(args) => {
            Err(ApiError::invalid(refusal_text(&shown)))
        }
        RemoteCheck::Unknown(why) if is_sync_call(args) => {
            Err(ApiError::io(format!("{UNCHECKED}{why}")))
        }
        RemoteCheck::Refused(_) | RemoteCheck::Unknown(_) => closed(),
    }
}
