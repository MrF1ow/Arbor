//! Where the Arbor repository is, so that the worker project under it can be found.

use std::path::{Path, PathBuf};

pub const REPO_DIR_VAR: &str = "ARBOR_REPO_DIR";

/// The repository folder: `ARBOR_REPO_DIR` when it is set, else the repository this program was
/// built from. `explicit` (a test's choice) wins over both.
pub fn repo_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Some(dir) = std::env::var_os(REPO_DIR_VAR).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let built_from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    built_from.canonicalize().unwrap_or(built_from)
}

/// The folder `uv` is given as the worker's project.
pub fn project_dir(repo: &Path) -> PathBuf {
    repo.join("python")
}

/// What to say when the worker project isn't there, or `None` when it is (it has a
/// `pyproject.toml`). The text is v0.6.3's.
pub fn project_missing(project: &Path) -> Option<String> {
    if project.join("pyproject.toml").is_file() {
        None
    } else {
        Some(format!(
            "worker project not found at '{}'. Set ARBOR_REPO_DIR to the Arbor repo root (the folder that contains python/).",
            project.display()
        ))
    }
}
