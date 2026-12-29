//! Whether the conflict session of a library is one a sync can go on with.
//!
//! The session (`.arbor/sync-conflict.json`) is a file in the library that anyone can edit, and
//! the worker takes what it says as it is. So before a sync goes on, the file must be what a sync
//! writes: `strategy` is `merge` or `rebase`, `branch` is the one that is checked
//! out, `upstream` is `<sync remote>/<branch>` for the remote the library syncs with now, git has
//! that remote-tracking branch, and each file is named by a path in the library outside `.git`.

use std::fs;
use std::path::{Component, Path};

use serde_json::Value;

use crate::error::ApiError;
use crate::git::Git;
use crate::library_paths::resolve_in_root;
use crate::library_remote;
use crate::python_json::read_like_python;

/// Said for a session a sync can't go on with. An abort drops the file and needs nothing of it.
pub const UNUSABLE: &str = "The saved sync conflict can't be used. Abort it, then sync again.";

/// Refuses the session at `session` (relative to `root`) unless it is one a sync writes. The file
/// is read as the worker reads it, and one that can't be read is refused.
///
/// Errors: `Invalid` [`UNUSABLE`], also when git can't say whether the branch is there.
pub fn check(git: &Git, root: &Path, session: &str) -> Result<(), ApiError> {
    let doc = resolve_in_root(root, session)
        .ok()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| read_like_python(&text));
    if doc.is_some_and(|doc| names_what_a_sync_writes(&doc) && has_its_branch(git, root, &doc)) {
        Ok(())
    } else {
        Err(ApiError::invalid(UNUSABLE))
    }
}

fn word<'a>(doc: &'a Value, name: &str) -> Option<&'a str> {
    doc.get(name).and_then(Value::as_str)
}

fn names_what_a_sync_writes(doc: &Value) -> bool {
    let files = doc.get("files").and_then(Value::as_array);
    matches!(word(doc, "strategy"), Some("merge" | "rebase"))
        && files.is_some_and(|files| {
            files
                .iter()
                .all(|file| word(file, "path").is_some_and(is_file_of_a_library))
        })
}

/// A relative path with at least one name, no `..`, and not in git's own folder.
fn is_file_of_a_library(path: &str) -> bool {
    let mut names = Path::new(path).components().peekable();
    names.peek().is_some()
        && names.all(|part| match part {
            Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
            _ => false,
        })
}

fn has_its_branch(git: &Git, root: &Path, doc: &Value) -> bool {
    let (Some(upstream), Some(branch)) = (word(doc, "upstream"), word(doc, "branch")) else {
        return false;
    };
    let Ok(Some(remote)) = library_remote::sync_remote(git, root) else {
        return false;
    };
    let head = git.run(Some(root), &["symbolic-ref", "--short", "HEAD"], &[]);
    let checked_out = head.is_ok_and(|output| {
        output.success() && output.stdout_lossy().trim_end_matches('\n') == branch
    });
    if !checked_out || upstream != format!("{remote}/{branch}") {
        return false;
    }
    let full = format!("refs/remotes/{upstream}");
    // It says no as well for a name git does not allow, whatever file has that name.
    git.run(Some(root), &["show-ref", "--verify", "--quiet", &full], &[])
        .is_ok_and(|output| output.success())
}
