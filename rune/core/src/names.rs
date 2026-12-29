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

/// A lecture's digest key as the worker takes it, `digests/<file>.md`, from either form a screen
/// has: that, or the library-wide id `<class>/digests/<file>.md`. The file is one plain name.
pub fn lecture_digest_key(course: &str, digest: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::invalid("Invalid digest path");
    if digest.contains('\0') {
        return Err(invalid());
    }
    let parts: Vec<&str> = digest.split('/').collect();
    let key = match parts.as_slice() {
        ["digests", file] => format!("digests/{file}"),
        [owner, "digests", file] if *owner == course => format!("digests/{file}"),
        _ => return Err(invalid()),
    };
    let file = parts[parts.len() - 1];
    validate_path_component(file, "digest file")?;
    if !file.ends_with(".md") {
        return Err(invalid());
    }
    Ok(key)
}

/// A source's path relative to the library, inside the class: `<class>/.../<file>`, every part a
/// plain name. Nothing else is a path the lecture commands act on.
pub fn validate_lecture_source_path(course: &str, path: &str) -> Result<(), ApiError> {
    let relative = Path::new(path);
    if path.contains('\0')
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || !path.starts_with(&format!("{course}/"))
        || path.len() <= course.len() + 1
    {
        return Err(ApiError::invalid("Invalid path"));
    }
    Ok(())
}

/// A folder listing's test for a class folder: any name that isn't empty or internal.
pub fn is_course_dir_name(name: &str) -> bool {
    !name.is_empty() && !is_internal_folder_name(name)
}

/// The chat scope of the whole library: Ask across every class. It starts with a dot, so no class
/// folder can take it (dot folders are internal and never listed as classes).
pub const LIBRARY_CHAT_SCOPE: &str = ".library";

/// A class a chat may belong to, or the scope of the whole library.
pub fn validate_chat_course(course: &str) -> Result<(), ApiError> {
    if course == LIBRARY_CHAT_SCOPE {
        return Ok(());
    }
    validate_path_component(course, "course name")?;
    if is_reserved_course_name(course) {
        return Err(ApiError::invalid(format!(
            "{course} is a reserved name and cannot be used as a class"
        )));
    }
    Ok(())
}

/// A chat line is the user's or the assistant's; nothing else is saved in a thread.
pub fn validate_chat_line_role(line: &serde_json::Value) -> Result<(), ApiError> {
    let role = line
        .get("role")
        .and_then(|value| value.as_str())
        .ok_or_else(|| ApiError::invalid("Chat line must have a role"))?;
    if role == "user" || role == "assistant" {
        Ok(())
    } else {
        Err(ApiError::invalid(format!("Invalid chat line role: {role}")))
    }
}

pub fn validate_chat_mode(mode: &str) -> Result<(), ApiError> {
    if mode == "ask" || mode == "explain" {
        Ok(())
    } else {
        Err(ApiError::invalid(format!("Invalid chat mode: {mode}")))
    }
}

/// Ticked lectures and "Ask about this" passages belong to one class: a library-wide question
/// carrying either is refused, so it never turns into a class question by accident.
pub fn validate_library_chat_scope(
    course: &str,
    digests: Option<&[String]>,
    has_focus: bool,
) -> Result<(), ApiError> {
    if course == LIBRARY_CHAT_SCOPE && (digests.is_some_and(|forms| !forms.is_empty()) || has_focus)
    {
        return Err(ApiError::invalid(
            "A library-wide question takes no lectures or passage; ask it in the class.",
        ));
    }
    Ok(())
}
