//! The user's role in a shared library, and the one check that refuses a viewer a write.
//!
//! A library is shared when `.arbor/library.json` is there. Its members each have a role (owner,
//! editor, viewer); the user is the member whose email is git's `user.email` for the library
//! (`arbor@localhost` when git has none), compared case-folded, and anyone who is not a member is
//! a viewer. A library with no such file has no roles and no check.
//!
//! The file is read as the Python worker's `load_library` reads it: every rule that refuses it
//! refuses it here with the same text, kind `Io`, and the older form with members as plain strings
//! is read as the worker reads it. Nothing is written. A role that can't be found out (a broken
//! file, a git that fails) refuses the write, and never lets it through.
//!
//! The role is asked fresh on each call, so a role taken away holds at once.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::Value;

use crate::error::ApiError;
use crate::git::Git;
use crate::library_paths::resolve_in_root;

use crate::casefold::casefold;

/// The text a viewer is given when a write is refused.
pub const VIEWER_WRITE_DENIED: &str = "Viewers cannot run write jobs or push. Your role on this library is viewer. An owner can change it in Settings → Library. Arbor's check is advisory; the git host's permissions are what actually enforce access.";

const INVALID: &str = "Invalid library.json";
const CREDENTIALS: &str = "library.json must not contain credentials";
const LIBRARY_FILE: &str = ".arbor/library.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Editor,
    Viewer,
}

impl Role {
    fn of(name: &str) -> Option<Role> {
        match name {
            "owner" => Some(Role::Owner),
            "editor" => Some(Role::Editor),
            "viewer" => Some(Role::Viewer),
            _ => None,
        }
    }
}

fn invalid_file() -> ApiError {
    ApiError::io(INVALID)
}

/// Python's `str.strip()`: the white space of Unicode plus the four separators `\x1c` to `\x1f`.
fn strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

const ALLOWED_KEYS: [&str; 8] = [
    "name",
    "createdby",
    "members",
    "email",
    "role",
    "provider",
    "id",
    "model",
];

const FORBIDDEN_FRAGMENTS: [&str; 15] = [
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "credentials",
    "authorization",
    "accesskey",
    "privatekey",
    "bearer",
    "key",
    "refreshtoken",
    "clientsecret",
    "authtoken",
];

fn rejects_credential_keys(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            let norm = casefold(key).replace(['_', '-'], "");
            let forbidden = !ALLOWED_KEYS.contains(&norm.as_str())
                && FORBIDDEN_FRAGMENTS
                    .iter()
                    .any(|fragment| norm == *fragment || norm.contains(fragment));
            forbidden || rejects_credential_keys(value)
        }),
        Value::Array(items) => items.iter().any(rejects_credential_keys),
        _ => false,
    }
}

/// The provider a library file names for its members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryProvider {
    pub id: String,
    pub model: String,
}

fn validate_provider(provider: &Value) -> Result<LibraryProvider, ApiError> {
    let Some(map) = provider.as_object() else {
        return Err(invalid_file());
    };
    if map.len() != 2 || !map.contains_key("id") || !map.contains_key("model") {
        return Err(invalid_file());
    }
    let (Some(id), Some(model)) = (map["id"].as_str(), map["model"].as_str()) else {
        return Err(invalid_file());
    };
    let (id, model) = (strip(id), strip(model));
    let id_ok = !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !id_ok
        || model.is_empty()
        || model.chars().count() > 128
        || model.contains('\n')
        || model.contains('\r')
    {
        return Err(invalid_file());
    }
    Ok(LibraryProvider {
        id: id.to_string(),
        model: model.to_string(),
    })
}

/// The members of a file that lists them as plain emails: the first role-less form v0.6.3 read.
/// The creator is the owner (added first when not listed) and the rest are editors.
fn string_members(created_by: &str, members: &[Value]) -> Result<Vec<(String, Role)>, ApiError> {
    let mut stripped: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in members {
        let Some(raw) = raw.as_str() else {
            return Err(invalid_file());
        };
        let email = strip(raw);
        if email.is_empty() {
            return Err(invalid_file());
        }
        let folded = casefold(email);
        if seen.contains(&folded) {
            return Err(invalid_file());
        }
        seen.push(folded);
        stripped.push(email.to_string());
    }
    if stripped.is_empty() {
        return Err(invalid_file());
    }
    let created = casefold(created_by);
    if !seen.contains(&created) {
        stripped.insert(0, created_by.to_string());
    }
    let mut result: Vec<(String, Role)> = Vec::new();
    let mut seen_result: Vec<String> = Vec::new();
    for email in stripped {
        let folded = casefold(&email);
        if seen_result.contains(&folded) {
            return Err(invalid_file());
        }
        let role = if folded == created {
            Role::Owner
        } else {
            Role::Editor
        };
        seen_result.push(folded);
        result.push((email, role));
    }
    Ok(result)
}

fn object_members(members: &[Value]) -> Result<Vec<(String, Role)>, ApiError> {
    if members.is_empty() {
        return Err(invalid_file());
    }
    let mut result = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut owners = 0;
    for member in members {
        let Some(member) = member.as_object() else {
            return Err(invalid_file());
        };
        let email = member.get("email").and_then(Value::as_str).map(strip);
        let role = member
            .get("role")
            .and_then(Value::as_str)
            .and_then(Role::of);
        let (Some(email), Some(role)) = (email, role) else {
            return Err(invalid_file());
        };
        if email.is_empty() {
            return Err(invalid_file());
        }
        let folded = casefold(email);
        if seen.contains(&folded) {
            return Err(invalid_file());
        }
        seen.push(folded);
        if role == Role::Owner {
            owners += 1;
        }
        result.push((email.to_string(), role));
    }
    if owners < 1 {
        return Err(invalid_file());
    }
    Ok(result)
}

/// What a library file holds once the worker's `load_library` has accepted it.
struct Library {
    members: Vec<(String, Role)>,
    provider: Option<LibraryProvider>,
}

/// The members and provider of a library file, as the worker's `load_library` validates it.
fn validate_library(data: &Value) -> Result<Library, ApiError> {
    let Some(map) = data.as_object() else {
        return Err(invalid_file());
    };
    if rejects_credential_keys(data) {
        return Err(ApiError::io(CREDENTIALS));
    }
    let known = ["name", "created_by", "members", "provider"];
    if map.keys().any(|key| !known.contains(&key.as_str())) {
        return Err(invalid_file());
    }
    let text = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .map(strip)
            .filter(|text| !text.is_empty())
    };
    let (Some(_name), Some(created_by), Some(members)) = (
        text("name"),
        text("created_by"),
        map.get("members").and_then(Value::as_array),
    ) else {
        return Err(invalid_file());
    };
    let members = if members.first().is_some_and(Value::is_string) {
        string_members(created_by, members)?
    } else {
        object_members(members)?
    };
    let provider = map.get("provider").map(validate_provider).transpose()?;
    Ok(Library { members, provider })
}

/// Whether `error` says that nothing is there to look at, as the worker's `Path.is_file()` takes
/// it: not found, a part of the way that is no folder, or a link that loops.
fn is_nothing_there(error: &io::Error) -> bool {
    #[cfg(target_os = "macos")]
    const LOOP: i32 = 62;
    #[cfg(not(target_os = "macos"))]
    const LOOP: i32 = 40;
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || error.raw_os_error() == Some(LOOP)
}

/// The members of the library at `root`, or `None` when it has no `.arbor/library.json`: the file
/// is not there (a link to nothing included) or what is there is no file.
///
/// Errors: `Invalid` "Invalid path" when the file leads out of the library; `Io` "Invalid
/// library.json" (or the credentials text) for a file the worker refuses, and for one that can't
/// be looked at (no permission), which is never taken for "not shared".
fn load_library(root: &Path) -> Result<Option<Library>, ApiError> {
    match fs::metadata(root.join(LIBRARY_FILE)) {
        Ok(found) if found.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if is_nothing_there(&error) => return Ok(None),
        Err(_) => return Err(invalid_file()),
    }
    let path = resolve_in_root(root, LIBRARY_FILE)?;
    let bytes = fs::read(path).map_err(|_| invalid_file())?;
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_file())?;
    validate_library(&data).map(Some)
}

/// The members of the library at `root`; see [`load_library`].
fn load_members(root: &Path) -> Result<Option<Vec<(String, Role)>>, ApiError> {
    Ok(load_library(root)?.map(|library| library.members))
}

/// The provider the library at `root` names for its members, as v0.6.3's window took it from
/// `library-show`: a library with no file, a file that names none and a file the worker refuses or
/// that can't be read all give `None`, and the choice goes on to the settings.
pub fn library_provider(root: &Path) -> Option<LibraryProvider> {
    load_library(root).ok().flatten()?.provider
}

/// The email the worker takes for the user: git's `user.email` for the library, or
/// `arbor@localhost`.
fn git_email(git: &Git, root: &Path) -> Result<String, ApiError> {
    let output = git.run(Some(root), &["config", "--get", "user.email"], &[])?;
    let email = if output.success() {
        strip(&output.stdout_lossy()).to_string()
    } else {
        String::new()
    };
    Ok(if email.is_empty() {
        "arbor@localhost".to_string()
    } else {
        email
    })
}

/// The user's role in the library at `root`; `None` when the library is not shared.
pub fn current_role(git: &Git, root: &Path) -> Result<Option<Role>, ApiError> {
    let Some(members) = load_members(root)? else {
        return Ok(None);
    };
    let me = casefold(&git_email(git, root)?);
    Ok(Some(
        members
            .iter()
            .find(|(email, _)| casefold(email) == me)
            .map_or(Role::Viewer, |(_, role)| *role),
    ))
}

/// Lets a write through unless the user is a viewer of the library at `root`.
///
/// Errors: `Invalid` with [`VIEWER_WRITE_DENIED`] for a viewer; the errors of [`current_role`]
/// for a role that can't be found out.
pub fn assert_can_write(git: &Git, root: &Path) -> Result<(), ApiError> {
    match current_role(git, root)? {
        Some(Role::Viewer) => Err(ApiError::invalid(VIEWER_WRITE_DENIED)),
        _ => Ok(()),
    }
}
