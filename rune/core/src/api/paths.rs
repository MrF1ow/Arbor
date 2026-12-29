//! What the api checks of a library path and of a name before it does any file work.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::ApiError;
use crate::library_paths::resolve_in_root;
use crate::names::{is_reserved_course_name, validate_path_component};

/// `root` as the path of a library: absolute, without the extra slashes and lone dots that Python's
/// `Path` drops too. The Python worker opens such a short path, so a check on the longer one could
/// fail as too long for the system where the worker's does not. The folder need not be there.
///
/// Errors: `Invalid` for a path that is not absolute (or holds a NUL byte).
pub(crate) fn absolute_root(root: &str) -> Result<PathBuf, ApiError> {
    let path = Path::new(root);
    if root.contains('\0') || !path.is_absolute() {
        return Err(ApiError::invalid(format!(
            "The library path must be absolute: {root}"
        )));
    }
    Ok(path.components().collect())
}

/// `root` as a library folder: absolute, and a folder.
///
/// Errors: `Invalid` for a path that is not absolute (or holds a NUL byte), and `NotFound` with
/// `missing(root)` for one that is not a folder.
pub(crate) fn library_root(
    root: &str,
    missing: impl FnOnce(&str) -> String,
) -> Result<PathBuf, ApiError> {
    let path = absolute_root(root)?;
    if !path.is_dir() {
        return Err(ApiError::not_found(missing(root)));
    }
    Ok(path)
}

/// The text of a library that is not there, for the commands that had none of their own.
pub(crate) fn library_not_found(root: &str) -> String {
    format!("Library folder not found: {root}")
}

/// [`library_root`] with the usual text for a folder that is not there.
pub(crate) fn existing_library(root: &str) -> Result<PathBuf, ApiError> {
    library_root(root, library_not_found)
}

/// A class name as every command that takes one checks it: one plain name that is not reserved.
/// A class folder that predates a reserved name is still listed but is not asked for by an api
/// call.
pub(crate) fn course(name: &str) -> Result<(), ApiError> {
    component(name, "course name")?;
    if is_reserved_course_name(name) {
        return Err(ApiError::invalid(format!(
            "\"{name}\" is reserved. Choose a different class name."
        )));
    }
    Ok(())
}

/// One plain name (a study file, a skill, a digest file): not empty, no separator, no `..`.
pub(crate) fn component(name: &str, label: &str) -> Result<(), ApiError> {
    // A NUL byte can be in no file name: it is a refused name, not a failure of the system.
    if name.contains('\0') {
        return Err(ApiError::invalid(format!("Invalid {label}")));
    }
    validate_path_component(name, label)
}

/// A string argument as a relative path of `parts` under the library.
pub(crate) fn below(parts: &[&str]) -> PathBuf {
    parts.iter().collect()
}

/// Fails as "Invalid path" when `relative` leads out of the library: asked for each file the Python
/// worker reads by itself, since it follows links. What is not there, a link to nothing included,
/// gives it nothing to read.
pub(crate) fn worker_may_read(root: &Path, relative: impl AsRef<Path>) -> Result<(), ApiError> {
    if root.join(&relative).exists() {
        resolve_in_root(root, relative)?;
    }
    Ok(())
}

/// The files of a class the worker's index reads besides its lectures.
const INDEXED_FILES: [&str; 5] = [
    "course.md",
    "arbor-course.json",
    "study/flashcards.json",
    "study/quiz.json",
    "study/concepts.json",
];

/// The folders of a library the worker's `reindex` passes over.
const NOT_INDEXED: [&str; 3] = [".git", ".arbor", "_arbor_cache"];

/// [`worker_may_read`] for every file the worker's `reindex` reads: it takes each folder of the
/// library but [`NOT_INDEXED`] for a class, a link to one included.
pub(crate) fn worker_may_index(root: &Path) -> Result<(), ApiError> {
    for class in folder_names(root)? {
        let skipped = NOT_INDEXED.iter().any(|name| class.as_os_str() == *name);
        if skipped || !root.join(&class).is_dir() {
            continue;
        }
        worker_may_index_class(root, &class)?;
    }
    Ok(())
}

/// The names in `dir`. A folder the worker could list nothing in either has none.
fn folder_names(dir: &Path) -> Result<Vec<PathBuf>, ApiError> {
    match fs::read_dir(dir) {
        // The worker can list nothing there either, and passes over it.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(Vec::new()),
        listed => listed
            .and_then(|entries| entries.map(|e| Ok(e?.file_name().into())).collect())
            .map_err(|e| ApiError::io(format!("{}: {e}", dir.display()))),
    }
}

/// [`worker_may_read`] for the files of one class the worker's index reads: the class folder, the
/// files of [`INDEXED_FILES`] and each digest.
pub(crate) fn worker_may_index_class(root: &Path, class: &Path) -> Result<(), ApiError> {
    worker_may_read(root, class)?;
    for file in INDEXED_FILES {
        worker_may_read(root, class.join(file))?;
    }
    let digests = class.join("digests");
    worker_may_read(root, &digests)?;
    if root.join(&digests).is_dir() {
        for name in folder_names(&root.join(&digests))? {
            // As the worker matches `*.md`: the bare name `.md`, which has no extension, too.
            if name.as_os_str().as_encoded_bytes().ends_with(b".md") {
                worker_may_read(root, digests.join(name))?;
            }
        }
    }
    Ok(())
}
