//! The shared-library functions of the sync group: making a library shared, joining one, who its
//! members are and which provider it names. They are re-exported by [`crate::api::sync`].
//!
//! # Where they stop
//!
//! None of the four syncs: the worker's commands make one commit of `.arbor/library.json` (the
//! shared mark `.arbor/sync.json` is written, not committed) and never fetch or push, so no
//! address is reached. `join_library` is the one that talks to a remote, and it judges the link
//! first.
//!
//! The three that write wait for `git.lock` themselves before the worker is asked, up to the wait
//! every command on the library uses, and fail as `Busy` "The library is busy. Try again in a
//! moment." with nothing written when a sync or another commit keeps it. The worker writes
//! `library.json` and only then waits for the lock, so a worker killed at its own 30 seconds in
//! that wait would leave a changed file that is not committed. They are not library commands of
//! the hub: they change one file, commit that one path, and so are safe beside running jobs (a job
//! reads the file once, when it starts) and beside a sync (the lock serialises them). The role is
//! read again by every call that needs it: nothing keeps it, so a change of members holds from
//! the next call on.
//!
//! # Errors
//!
//! A refused argument is `Invalid`; every text of the worker's is its own, with the kind the
//! bridge's rules give it: `Io`, `Auth` when git refuses credentials (a clone of a library that
//! asks for a password), `Busy` for a library lock that stays held.

use std::fs;
use std::io::ErrorKind as IoKind;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use crate::api::library::{LibraryProvider, Member};
use crate::api::providers::PROVIDER_IDS;
use crate::api::sync::{run, sub};
use crate::api::{
    call, paths, typed, worker_files, CREATE_SHARED_LIBRARY, JOIN_LIBRARY, LIBRARY_SET_MEMBERS,
    LIBRARY_SET_PROVIDER,
};
use crate::error::ApiError;
use crate::git::Git;
use crate::json_keys::sorted_keys;
use crate::remote_address::require_allowed;
use crate::repo_locks::{wait_for_repo_lock_unless, LIBRARY_BUSY};
use crate::role::assert_can_write;
use crate::Core;
use serde::{Deserialize, Serialize};

/// A shared library's own file, as the worker prints it after a change.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SharedLibrary {
    pub name: String,
    pub created_by: String,
    pub members: Vec<Member>,
    #[serde(default)]
    pub provider: Option<LibraryProvider>,
}

/// Waits for `git.lock` of `root` as long as the commands on a library do, then lets go of it.
///
/// Errors: `Busy` [`LIBRARY_BUSY`] when it stays held.
fn wait_for_lock(core: &Core, root: &Path) -> Result<(), ApiError> {
    let started = Instant::now();
    let wait = core.lock_waits().import_repo_lock;
    if wait_for_repo_lock_unless(root, core.log(), || started.elapsed() >= wait) {
        Ok(())
    } else {
        Err(ApiError::busy(LIBRARY_BUSY))
    }
}

/// A text the worker takes as one argument: a NUL byte can't be in one.
fn no_nul(text: &str, what: &str) -> Result<(), ApiError> {
    if text.contains('\0') {
        return Err(ApiError::invalid(format!("{what} can't hold a NUL byte.")));
    }
    Ok(())
}

// --- create_shared_library ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSharedLibraryArgs {
    pub root: String,
    /// The library's name; the folder's name when it is not given.
    pub name: Option<String>,
}

/// Makes the library at `root` a shared one: its `.arbor/library.json` names the user as the owner
/// and only member, the shared mark is set and the file is committed. A library that has the file
/// already keeps it and gets the mark.
///
/// Errors: `Invalid` for a NUL byte in the name; the worker's text (`Io`) when the library has no
/// remote ("Configure an Arbor remote for this folder before creating a shared library."), the
/// name is empty ("Library name must not be empty.") or longer than 80 characters; `Invalid`
/// "Invalid path" for a file the worker would write that leads out of the library; `Busy` when the
/// library's lock stays held.
pub fn create_shared_library(
    core: &Core,
    args: CreateSharedLibraryArgs,
) -> Result<SharedLibrary, ApiError> {
    call(core, &CREATE_SHARED_LIBRARY, args, |core, args| {
        if let Some(name) = &args.name {
            no_nul(name, "The library name")?;
        }
        let root = paths::existing_library(&args.root)?;
        worker_files::library_create(&root)?;
        wait_for_lock(core, &root)?;
        let name = args.name.as_ref().map(|name| format!("--name={name}"));
        let rest: Vec<&str> = name.as_deref().into_iter().collect();
        typed(run(core, &sub("library-create", &root, &rest))?)
    })
}

// --- join_library ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinLibraryArgs {
    /// Where the shared library is: one of the forms a library remote may take.
    pub url: String,
    /// An absolute path: a folder that is not there, or is empty, which the library is cloned
    /// into.
    pub dest: String,
}

/// A library joined: where it is and what it holds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct JoinedLibrary {
    /// The folder, as the worker names it: the library's path for the settings.
    pub path: String,
    pub name: String,
    pub kind: String,
    pub created_by: String,
    pub members: Vec<Member>,
}

/// What `dest` was before the worker was asked, which is all that says what is the join's to
/// remove if it ends before it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// Not there: the join makes it, and everything in it.
    Missing,
    /// A folder with nothing in it: everything in it afterwards is the join's.
    Empty,
    /// Anything else (a folder with something in it, a file, a link, a path that can't be looked
    /// at): the worker refuses it with its own text, and nothing there is ever removed.
    Occupied,
}

fn dest_before(dest: &Path) -> Dest {
    match fs::symlink_metadata(dest) {
        Err(error) if error.kind() == IoKind::NotFound => Dest::Missing,
        Ok(meta) if meta.is_dir() => match fs::read_dir(dest).map(|mut entries| entries.next()) {
            Ok(None) => Dest::Empty,
            _ => Dest::Occupied,
        },
        _ => Dest::Occupied,
    }
}

/// The start of the bridge's text for a worker that exited by itself. It takes back what it cloned
/// when it fails in a way it catches. When it does not catch it, its clone is still there; when it
/// refused `dest`, what is there is somebody else's ([`is_clone_of`] tells the two apart).
const EXITED_BY_ITSELF: &str = "worker failed to start (exit ";

/// What such a worker says first when it refused `dest` and made nothing.
const DEST_REFUSED: &str = "): Destination ";

/// Held by a join from its look at `dest` to its end. Two joins of one folder at once, a double
/// click, would each find it missing, and the one that fails would remove what the other made.
static JOINING: Mutex<()> = Mutex::new(());

/// Whether a join that failed with `error` may have left something it made in `dest`.
fn left_something(error: &ApiError, git: &Git, dest: &Path, url: &str) -> bool {
    match error.message.strip_prefix(EXITED_BY_ITSELF) {
        None => true,
        Some(said) => !said.contains(DEST_REFUSED) && is_clone_of(git, dest, url),
    }
}

/// Whether `dest` holds a repository that was cloned from `url`: one of its remotes has that
/// address. git's own answer, and `false` when git gives none.
fn is_clone_of(git: &Git, dest: &Path, url: &str) -> bool {
    let config = dest.join(".git").join("config");
    let config = config.to_string_lossy();
    // The file is named, so a repository further up is never the one that answers.
    let args = [
        "config",
        "--file",
        &config,
        "--get-regexp",
        r"^remote\..*\.url$",
    ];
    dest.is_dir()
        && git.run(Some(dest), &args, &[]).is_ok_and(|output| {
            output
                .stdout_lossy()
                .lines()
                .filter_map(|line| line.split_once(' '))
                .any(|(_, address)| address == url)
        })
}

/// Removes what a join that did not finish left in `dest`: the folder itself when the join made
/// it, what is in it when the folder was there empty. No link is followed: one is removed as the
/// link it is.
fn take_back(dest: &Path, before: Dest) {
    let is_real_folder = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
    };
    match before {
        Dest::Missing if is_real_folder(dest) => {
            let _ = fs::remove_dir_all(dest);
        }
        Dest::Empty if is_real_folder(dest) => {
            let Ok(entries) = fs::read_dir(dest) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if is_real_folder(&path) {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        _ => {}
    }
}

/// Clones the shared library at `url` into `dest` and joins it: the worker clones, adds the
/// remote, reads the member list and marks the library shared.
///
/// Errors: `Invalid` "Only https, ssh and local paths can be a library remote." for a link that
/// is not an allowed form (before the worker is asked; the text never holds the link), and for a
/// `dest` that is not an absolute path; the worker's text (`Io`) for a folder that has something
/// in it ("Destination is not empty."), is a link or a file, for a clone that fails (git's words,
/// with a password hidden), and for a clone that is no library ("Missing or invalid
/// library.json"); `Auth` when git is refused credentials.
///
/// A join that fails leaves `dest` as it was. A worker that is stopped before it finished (it
/// took longer than 30 seconds, or Arbor quit), or that fails in a way it does not expect, has not
/// taken its clone back: what it made is removed here, but only when `dest` was not there or was
/// empty when the call began. Folders made on the way to a `dest` that was not there stay. A join
/// waits for one that is under way.
pub fn join_library(core: &Core, args: JoinLibraryArgs) -> Result<JoinedLibrary, ApiError> {
    call(core, &JOIN_LIBRARY, args, |core, args| {
        require_allowed(&args.url)?;
        let dest = paths::absolute_root(&args.dest)?;
        let _joining = JOINING.lock().unwrap_or_else(|e| e.into_inner());
        let before = dest_before(&dest);
        let sub = vec![
            "library-join".to_string(),
            format!("--url={}", args.url),
            format!("--dest={}", dest.to_string_lossy()),
        ];
        match run(core, &sub) {
            Ok(value) => typed(value),
            Err(error) => {
                if left_something(&error, core.git(), &dest, &args.url) {
                    take_back(&dest, before);
                }
                Err(error)
            }
        }
    })
}

// --- library_set_members -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySetMembersArgs {
    pub root: String,
    /// The whole list: each member's email and role (`owner`, `editor` or `viewer`).
    pub members: Vec<Member>,
}

/// Replaces the library's members with `members` and commits the file. Only an owner of the
/// library may: the worker's own check, which this does not ask first.
///
/// Errors: `Invalid` for a NUL byte in an email; the worker's text (`Io`) for a user who is not an
/// owner ("Only an owner can edit library members and roles. …"), a folder that is no shared
/// library ("No shared library at this folder."), a list that is empty, has no owner, has a
/// repeated email (compared case-folded) or a role that isn't one of the three ("Invalid
/// library.json"), and for a member file the worker can't read; `Invalid` "Invalid path" for a
/// file the worker would write that leads out of the library; `Busy` when the library's lock stays
/// held.
pub fn library_set_members(
    core: &Core,
    args: LibrarySetMembersArgs,
) -> Result<SharedLibrary, ApiError> {
    call(core, &LIBRARY_SET_MEMBERS, args, |core, args| {
        for member in &args.members {
            no_nul(&member.email, "A member's email")?;
            no_nul(&member.role, "A member's role")?;
        }
        let root = paths::existing_library(&args.root)?;
        let members =
            serde_json::to_value(&args.members).map_err(|error| ApiError::io(error.to_string()))?;
        // Keys in alphabetical order, as v0.6.3's JSON had them.
        let members = format!("--members={}", sorted_keys(&members));
        worker_files::library_write(&root)?;
        wait_for_lock(core, &root)?;
        typed(run(
            core,
            &sub("library-members", &root, &[members.as_str()]),
        )?)
    })
}

// --- library_set_provider ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySetProviderArgs {
    pub root: String,
    /// One of the provider ids; read unless `clear`.
    pub id: Option<String>,
    /// The model the members run with; read unless `clear`.
    pub model: Option<String>,
    /// Remove the library's provider. It wins over `id` and `model`.
    pub clear: bool,
}

/// Names the provider and model the library's members run with, or removes the name, and commits
/// the file. A viewer may not.
///
/// Errors: `Invalid` "provider id is required" and "provider model is required" for a missing or
/// blank one, "Unknown provider: <id>" for an id that is none of the providers, for a model that
/// starts with `-` or holds a control character, and, for a viewer of the library, v0.6.3's
/// refusal; the worker's text (`Io`) for a folder that is no shared library ("No shared library at
/// this folder.") and for a model it refuses (longer than 128 characters); `Invalid` "Invalid
/// path" for a file the worker would write that leads out of the library; `Busy` when the
/// library's lock stays held. The sign-in refresh looks at once after a change.
pub fn library_set_provider(
    core: &Core,
    args: LibrarySetProviderArgs,
) -> Result<SharedLibrary, ApiError> {
    call(core, &LIBRARY_SET_PROVIDER, args, |core, args| {
        let rest: Vec<String> = if args.clear {
            vec!["--clear".to_string()]
        } else {
            let id = args.id.as_deref().map(str::trim).unwrap_or_default();
            if id.is_empty() {
                return Err(ApiError::invalid("provider id is required"));
            }
            let model = args.model.as_deref().map(str::trim).unwrap_or_default();
            if model.is_empty() {
                return Err(ApiError::invalid("provider model is required"));
            }
            if !PROVIDER_IDS.contains(&id) {
                return Err(ApiError::invalid(format!("Unknown provider: {id}")));
            }
            if model.starts_with('-') || model.chars().any(char::is_control) {
                return Err(ApiError::invalid(
                    "A model id can't start with - or hold a control character.",
                ));
            }
            vec![format!("--id={id}"), format!("--model={model}")]
        };
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        worker_files::library_write(&root)?;
        wait_for_lock(core, &root)?;
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        let doc = typed(run(core, &sub("library-provider", &root, &rest))?)?;
        core.library_provider_changed();
        Ok(doc)
    })
}
