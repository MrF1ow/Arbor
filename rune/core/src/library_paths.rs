//! Where a library's files are, and the one place that decides whether a path stays inside it.
//!
//! Every path a library file module reads, writes, renames or deletes goes through one of the
//! three resolvers here, links included. The library's own folder may be reached through a link; what is
//! inside it may not lead out:
//!
//! * [`resolve_in_root`] is for what is read: the path must exist, and the answer is the file it
//!   leads to, with every link followed.
//! * [`resolve_for_write`] is for what is made or replaced: the file may not exist yet, so the
//!   nearest folder that does is resolved and the rest is added to it. A name that is a link
//!   whose target isn't there (it would be made through) is refused.
//!
//! * [`resolve_entry`] is for what is renamed, replaced or deleted: its folder is resolved, and a
//!   link at the end is the entry itself.
//!
//! All refuse with `Invalid` "Invalid path" when the path leaves the library, is not relative or
//! holds `..`. A path is checked when it is resolved, and what it leads to can change after;
//! the folders of a library are the user's own, and this stops a library that someone else shaped
//! (a shared one) from steering a write out of it.
//!
//! The per-user folder (`.arbor/users/<email>/`) is named by git's `user.email` for the library,
//! asked once per operation through the [`Git`] runner.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::ApiError;
use crate::git::Git;
use crate::names::validate_path_component;

const INVALID: &str = "Invalid path";

fn invalid() -> ApiError {
    ApiError::invalid(INVALID)
}

fn only_normal_components(relative: &Path) -> bool {
    !relative.is_absolute()
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// Whether `path` is a link whose target isn't there. A name that was made between the failed
/// lookup and this look (another thread making the folder) is no such link.
fn leads_nowhere(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Whether a folder on the way to `relative` (the nearest one that is there) is a link that leads
/// out of the library, or to nothing. A file that is missing under such a folder is not "not
/// there": the library has no say over what is in that folder, and it is not looked at.
fn leaves_through_a_parent(canon_root: &Path, root: &Path, relative: &Path) -> bool {
    let mut ancestor = root.join(relative);
    while let Some(parent) = ancestor.parent().map(Path::to_path_buf) {
        ancestor = parent;
        match ancestor.canonicalize() {
            Ok(resolved) => return !resolved.starts_with(canon_root),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if leads_nowhere(&ancestor) {
                    return true;
                }
            }
            Err(_) => return true,
        }
    }
    true
}

/// `relative` (inside `root`) as the file it leads to, links followed.
///
/// Errors: `Invalid` "Invalid path" for an absolute path, a `.`, `..` or empty part, a library
/// folder that can't be resolved, anything that leads out of the library or can't be looked at;
/// `NotFound` "File not found: <relative>" when nothing is there, and nothing on the way to it is a
/// link out of the library.
pub fn resolve_in_root(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf, ApiError> {
    let relative = relative.as_ref();
    if !only_normal_components(relative) {
        return Err(invalid());
    }
    let canon_root = root.canonicalize().map_err(|_| invalid())?;
    let canon_joined = match root.join(relative).canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // A link whose target is gone leads nowhere, which is not "the file isn't there".
            if leads_nowhere(&root.join(relative))
                || leaves_through_a_parent(&canon_root, root, relative)
            {
                return Err(invalid());
            }
            return Err(ApiError::not_found(format!(
                "File not found: {}",
                relative.display()
            )));
        }
        Err(_) => return Err(invalid()),
    };
    if !canon_joined.starts_with(&canon_root) {
        return Err(invalid());
    }
    Ok(canon_joined)
}

/// Where a file `relative` to `root` is written, which may not exist yet: the nearest folder of
/// it that exists, resolved, with the rest added. The library's folders that are missing are
/// not made; the caller makes them under the folder this resolved (`parent()` of the answer).
///
/// Errors: `Invalid` "Invalid path" as for [`resolve_in_root`], and for a name that is a link to
/// nothing.
pub fn resolve_for_write(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf, ApiError> {
    let relative = relative.as_ref();
    if !only_normal_components(relative) || relative.as_os_str().is_empty() {
        return Err(invalid());
    }
    let canon_root = root.canonicalize().map_err(|_| invalid())?;
    let wanted = root.join(relative);
    // The longest start of the path that exists, then what is left of it.
    let mut existing = wanted.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut retries = 0;
    let resolved = loop {
        match existing.canonicalize() {
            Ok(path) => break path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // A link to nothing is no folder to make things in, and no file to make.
                if leads_nowhere(existing) {
                    return Err(invalid());
                }
                // Made by someone else since the lookup: look again.
                if existing.exists() && retries < 3 {
                    retries += 1;
                    continue;
                }
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(invalid());
                };
                rest.push(name);
                existing = parent;
            }
            Err(_) => return Err(invalid()),
        }
    };
    if !resolved.starts_with(&canon_root) {
        return Err(invalid());
    }
    let mut at = resolved;
    for name in rest.into_iter().rev() {
        at.push(name);
    }
    Ok(at)
}

/// The entry `relative` names inside `root`, for what is renamed, replaced or deleted: the folder
/// it is in is resolved as for [`resolve_for_write`], and a link at the end stays the entry.
/// Renaming, replacing or deleting it takes the link and never touches what it leads to, so where
/// that is doesn't matter. What reads the entry's contents resolves it with [`resolve_in_root`].
///
/// Errors: `Invalid` "Invalid path" as [`resolve_for_write`], for the folder.
pub fn resolve_entry(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf, ApiError> {
    let relative = relative.as_ref();
    if !only_normal_components(relative) {
        return Err(invalid());
    }
    let (Some(parent), Some(name)) = (relative.parent(), relative.file_name()) else {
        return Err(invalid());
    };
    let folder = if parent.as_os_str().is_empty() {
        root.canonicalize().map_err(|_| invalid())?
    } else {
        resolve_for_write(root, parent)?
    };
    Ok(folder.join(name))
}

/// `git config user.email` is only a folder name when it is one name.
fn is_safe_user_dir(email: &str) -> bool {
    email != "." && validate_path_component(email, "user folder").is_ok()
}

/// The name of this user's folder in `.arbor/users/`: git's `user.email` for the library, or
/// `arbor@localhost` when there is none or it isn't a plain name.
///
/// Errors: `Io` when git can't be run or takes too long. A git that ends with a non-zero code
/// (no email is set) is the fallback, not an error.
pub fn git_user_dirname(git: &Git, root: &Path) -> Result<String, ApiError> {
    let output = git.run(Some(root), &["config", "--get", "user.email"], &[])?;
    let email = if output.success() {
        output.stdout_lossy().trim().to_string()
    } else {
        String::new()
    };
    Ok(if is_safe_user_dir(&email) {
        email
    } else {
        "arbor@localhost".to_string()
    })
}

/// Where the name of this user's folder in a library comes from. [`Git`] asks git every time;
/// Core's own ([`Core::user_names`](crate::Core::user_names)) remembers the answer for each
/// library until a save.
pub trait UserNames {
    /// The name of this user's folder in the library at `root`, as [`git_user_dirname`] gives it.
    fn dirname(&self, root: &Path) -> Result<String, ApiError>;
}

impl UserNames for Git {
    fn dirname(&self, root: &Path) -> Result<String, ApiError> {
        git_user_dirname(self, root)
    }
}

/// A library and this user's folder in it, asked of `names` once.
#[derive(Debug, Clone)]
pub struct UserArea {
    root: PathBuf,
    dirname: String,
}

impl UserArea {
    pub fn open(names: &dyn UserNames, root: &Path) -> Result<UserArea, ApiError> {
        Ok(UserArea {
            root: root.to_path_buf(),
            dirname: names.dirname(root)?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder's name: the user's email.
    pub fn dirname(&self) -> &str {
        &self.dirname
    }

    /// `.arbor/users/<email>/<rest>`, relative to the library.
    pub fn relative(&self, rest: impl AsRef<Path>) -> PathBuf {
        Path::new(".arbor")
            .join("users")
            .join(&self.dirname)
            .join(rest)
    }
}
