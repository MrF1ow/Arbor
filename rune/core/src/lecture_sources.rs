//! What the worker reads of a class to decide what a lecture's source is called, read the way the
//! worker reads it (`lecture_rename.py`), so that Core can tell before it asks which sources the
//! worker will rename and to what.
//!
//! The class manifest is a file anyone can edit, and so is the flags file that names the sources
//! to rename: what the worker takes from them is taken here the same way, and a source the worker
//! leaves alone or reports as failed is left alone here too. A manifest that this code can't read
//! gives no lecture; the worker then says why in its own words.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::lecture_names::{digest_title, source_file_name};
use crate::python_json::read_like_python;

/// A path inside the library written plainly: no leading slash, no NUL and no empty, `.` or `..`
/// part (`_is_plain_relative`).
pub(crate) fn is_plain_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.starts_with('/')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// `path` as the worker's `os.path.abspath` makes it: `.`, empty and `..` parts folded in the
/// text, no look at the disk.
pub(crate) fn abspath(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `relative`, a path from a manifest, names something under `root` as the worker's
/// `is_inside_library` reads the text of it: not absolute, and no `..` that climbs out. A link
/// inside the library may point where it likes.
pub(crate) fn is_inside_library(root: &Path, relative: &str) -> bool {
    let base = abspath(root);
    abspath(&root.join(relative)).starts_with(&base)
}

/// Whether `key` is a lecture's digest as the manifest names it, `digests/<file>.md`
/// (`^digests/[a-zA-Z0-9][a-zA-Z0-9._-]*\.md$`; Python's `$` also ends before a final newline).
pub(crate) fn is_digest_key(key: &str) -> bool {
    let key = key.strip_suffix('\n').unwrap_or(key);
    let Some(file) = key.strip_prefix("digests/") else {
        return false;
    };
    let mut chars = file.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && file.len() >= 4
        && file.ends_with(".md")
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The records of the manifest of `course`, as the worker's `_load_course_manifest` takes it: none
/// for a class with no manifest, and `None` for one it refuses (not JSON, not an object, `records`
/// not a list of objects, `sources` not an object).
pub(crate) fn manifest_records(root: &Path, course: &str) -> Option<Vec<Map<String, Value>>> {
    let text = match fs::read_to_string(root.join(course).join("arbor-course.json")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let Some(Value::Object(data)) = read_like_python(&text) else {
        return None;
    };
    if data
        .get("sources")
        .is_some_and(|sources| !sources.is_object())
    {
        return None;
    }
    match data.get("records") {
        None => Some(Vec::new()),
        Some(Value::Array(records)) => records
            .iter()
            .map(|record| record.as_object().cloned())
            .collect(),
        Some(_) => None,
    }
}

/// A source flagged to be named after its lecture, which the worker goes on to name or fail on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutoNameSource {
    /// The source's path from the library, which is the key of its flags.
    pub path: String,
    pub course: String,
    /// The digest the title comes from: `digests/<file>.md`, the first lecture of the source whose
    /// file is there.
    pub digest: String,
}

/// The class of a flagged source: `None` for a path the worker passes over, one that is not written
/// plainly or names nothing in a class.
pub(crate) fn class_of_source(path: &str) -> Option<&str> {
    let (course, _) = path.split_once('/')?;
    is_plain_relative(path).then_some(course)
}

/// The sources of `flagged` that the worker takes as far as a name: written plainly under a class,
/// with a manifest it reads, a lecture whose digest is a file and a file of their own. One with no
/// lecture keeps its flag, one whose file is gone loses it, and a path that is not plain is passed
/// over; none of those is a name to check.
pub(crate) fn auto_name_sources(root: &Path, flagged: &[String]) -> Vec<AutoNameSource> {
    flagged
        .iter()
        .filter_map(|path| {
            let course = class_of_source(path)?;
            let records = manifest_records(root, course)?;
            let digest = records.iter().find_map(|record| {
                let key = record.get("digest_file")?.as_str()?;
                let of_source = record.get("source_path").and_then(Value::as_str) == Some(path);
                (of_source && is_digest_key(key) && root.join(course).join(key).is_file())
                    .then(|| key.to_string())
            })?;
            root.join(path).is_file().then(|| AutoNameSource {
                path: path.clone(),
                course: course.to_string(),
                digest,
            })
        })
        .collect()
}

/// The last part of a path as the worker's `Path(path).name` takes it: empty and `.` parts are no
/// part.
pub(crate) fn file_name_of(path: &str) -> &str {
    path.rsplit('/')
        .find(|part| !part.is_empty() && *part != ".")
        .unwrap_or("")
}

/// The name the worker gives `source` after the title of its lecture: `None` when it gives none
/// (no title, a title that makes no name, a digest it can't read).
pub(crate) fn auto_name_of(root: &Path, source: &AutoNameSource) -> Option<String> {
    let bytes = fs::read(root.join(&source.course).join(&source.digest)).ok()?;
    let title = digest_title(&String::from_utf8_lossy(&bytes))?;
    source_file_name(&title, file_name_of(&source.path))
}

/// Whether the new name keeps the source's own: the same name, the case of its letters aside, is
/// no move (`_free_source_path` gives none).
pub(crate) fn is_the_same_name(old_name: &str, new_name: &str) -> bool {
    crate::casefold::casefold(old_name) == crate::casefold::casefold(new_name)
}

/// The source of a lecture, which the worker's rename looks at: the `source_path` of the last
/// record of the digest `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LectureSource {
    /// The manifest is one the worker refuses, or this code can't read.
    Unreadable,
    /// The lecture has no source the worker takes for a path.
    None,
    Path {
        path: String,
        /// Whether no other lecture is of the same file.
        owned: bool,
    },
}

pub(crate) fn source_of_lecture(root: &Path, course: &str, key: &str) -> LectureSource {
    let Some(records) = manifest_records(root, course) else {
        return LectureSource::Unreadable;
    };
    let of_lecture = |record: &&Map<String, Value>| {
        record.get("digest_file").and_then(Value::as_str) == Some(key)
    };
    let Some(last) = records.iter().rfind(of_lecture) else {
        return LectureSource::None;
    };
    let Some(path) = last
        .get("source_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return LectureSource::None;
    };
    let owned = records
        .iter()
        .filter(|record| record.get("source_path").and_then(Value::as_str) == Some(path))
        .all(|record| record.get("digest_file").and_then(Value::as_str) == Some(key));
    LectureSource::Path {
        path: path.to_string(),
        owned,
    }
}

/// The name the worker's rename gives the source of the lecture `key` for the title `title`, when it
/// moves the source at all: the source is inside the library and a file, no other lecture is of it,
/// and the title makes a name that is not its own.
pub(crate) fn renamed_source_name(
    root: &Path,
    course: &str,
    key: &str,
    title: &str,
) -> Option<String> {
    let LectureSource::Path { path, owned } = source_of_lecture(root, course, key) else {
        return None;
    };
    // Without its empty and `.` parts, as the worker's `Path` has it: with a `/` at its end the
    // system would take the path for a folder, and the worker moves the file.
    let file: PathBuf = root.join(&path).components().collect();
    if !is_inside_library(root, &path) || !owned || !file.is_file() {
        return None;
    }
    let old_name = file_name_of(&path);
    let name = source_file_name(title, old_name)?;
    (name != old_name).then_some(name)
}
