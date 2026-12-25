//! What a name may be: the checks a class name, a file name and a digest path pass before
//! anything is built from them. v0.6.3's rules, unchanged.
//!
//! `validate_digest_path` is here because a study job checks the digests it was given before it
//! is queued; the other checks are the ones it calls.

use std::path::{Component, Path};

use crate::error::ApiError;

/// Folders Arbor owns inside a library. Listing and watching skip only these, so a class folder
/// that predates the newer reserved names stays visible.
pub fn is_internal_folder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "_arbor_cache" || lower == "study" || lower == "digests" || name.starts_with('.')
}

/// Names new classes and import subfolders may not take: the internal folders plus the Local and
/// Chat scopes. Existing folders with these names are still listed and watched.
pub fn is_reserved_course_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_internal_folder_name(name) || lower == "local" || lower == "chat"
}

/// A single path component: not empty, no separator, no `..` anywhere in it. `label` names what
/// was checked in the message.
pub fn validate_path_component(value: &str, label: &str) -> Result<(), ApiError> {
    if value.is_empty() || value.contains('/') || value.contains('\\') || value.contains("..") {
        return Err(ApiError::invalid(format!("Invalid {label}")));
    }
    Ok(())
}

/// A digest as a study job names it: `<class>/digests/<file>.md`, and nothing else. The class may
/// not be a reserved name.
pub fn validate_digest_path(digest: &str) -> Result<(), ApiError> {
    let invalid = || ApiError::invalid("Invalid digest path");
    if digest.is_empty() || digest.starts_with('/') || digest.starts_with('\\') {
        return Err(invalid());
    }
    let path = Path::new(digest);
    if path.is_absolute() {
        return Err(invalid());
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let parts: Vec<&str> = digest.split('/').collect();
    let [course, digests_dir, file] = parts[..] else {
        return Err(invalid());
    };
    if digests_dir != "digests" {
        return Err(invalid());
    }
    validate_path_component(course, "course name")?;
    if is_reserved_course_name(course) {
        return Err(ApiError::invalid(format!(
            "\"{course}\" is reserved. Choose a different class name."
        )));
    }
    validate_path_component(file, "digest file")?;
    if !file.ends_with(".md") {
        return Err(invalid());
    }
    Ok(())
}
