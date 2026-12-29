//! A user's flashcard and quiz progress, `.arbor/users/<email>/local/<class>.flashcards.json` and
//! `<class>.quiz.json`: one JSON object that maps a card's or a question's id to how often it was
//! seen, answered right and answered wrong, and whatever else the Tauri app, the worker or a
//! newer Arbor kept there.
//!
//! The file is typed with every field it holds that this code does not know kept, at the top and
//! in each entry, so a read followed by a write loses nothing. An entry that does not have the
//! three counts as whole numbers (or is not an object at all) is kept as the JSON it is.
//!
//! A write puts the file in place whole with a temporary file and a rename: the bytes are
//! v0.6.3's (pretty-printed, a line break at the end, keys in alphabetical order at every depth),
//! and a failed write leaves the old file and no temporary one. An older copy of the file at
//! `.arbor/progress/<class>.<kind>.json` is moved to the user's folder the first time the file is
//! asked for: copied, then renamed to `.bak` (or deleted when a `.bak` is already there). A lock
//! serialises these moves and writes in this process.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::atomic_file;
use crate::error::ApiError;
use crate::json_keys::sorted_keys;
use crate::library_paths::{resolve_entry, resolve_for_write, resolve_in_root, UserArea};

static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Which of the two files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Flashcards,
    Quiz,
}

impl Kind {
    fn suffix(self) -> &'static str {
        match self {
            Kind::Flashcards => "flashcards",
            Kind::Quiz => "quiz",
        }
    }

    /// The text of the refusal of a file that is not an object.
    fn not_an_object(self) -> &'static str {
        match self {
            Kind::Flashcards => "Flashcard progress must be a JSON object",
            Kind::Quiz => "Quiz progress must be a JSON object",
        }
    }
}

/// How often one card or question was seen and how it was answered; the rest of the entry (when a
/// card is due, its ease, where it came from) is in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub seen: u64,
    pub correct: u64,
    pub wrong: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One entry of a progress file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProgressEntry {
    Counts(Counts),
    /// An entry of a shape this code does not know, kept as it is.
    Other(Value),
}

/// A progress file: the entries by id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProgressFile {
    pub entries: BTreeMap<String, ProgressEntry>,
}

/// The paths of one class's progress file: where it is read and written, the entry a write
/// replaces, and the older copy with its `.bak`.
struct Places {
    read: PathBuf,
    entry: PathBuf,
    old: PathBuf,
    /// `old` below the library.
    relative_old: PathBuf,
    bak: PathBuf,
}

fn places(root: &Path, area: &UserArea, course: &str, kind: Kind) -> Result<Places, ApiError> {
    let name = format!("{course}.{}.json", kind.suffix());
    let new = area.relative("local").join(&name);
    let old = Path::new(".arbor").join("progress").join(&name);
    let bak = Path::new(".arbor")
        .join("progress")
        .join(format!("{name}.bak"));
    Ok(Places {
        read: resolve_for_write(root, &new)?,
        entry: resolve_entry(root, &new)?,
        old: resolve_entry(root, &old)?,
        relative_old: old,
        bak: resolve_entry(root, bak)?,
    })
}

/// Moves the older copy of the file in, when the new one is not there and the old one is. Nothing
/// is lost: the new file is whole before the old one is renamed (or deleted, when it was already
/// kept as `.bak`).
fn migrate(root: &Path, at: &Places) -> Result<(), ApiError> {
    if at.read.is_file() || !at.old.is_file() {
        return Ok(());
    }
    let from = resolve_in_root(root, &at.relative_old)?;
    let bytes = fs::read(from).map_err(|e| ApiError::io(e.to_string()))?;
    if let Some(parent) = at.entry.parent() {
        fs::create_dir_all(parent).map_err(|e| ApiError::io(e.to_string()))?;
    }
    atomic_file::replace(&at.entry, &bytes)?;
    if at.bak.is_file() {
        fs::remove_file(&at.old).map_err(|e| ApiError::io(e.to_string()))
    } else {
        fs::rename(&at.old, &at.bak).map_err(|e| ApiError::io(e.to_string()))
    }
}

fn open(root: &Path, area: &UserArea, course: &str, kind: Kind) -> Result<Places, ApiError> {
    let at = places(root, area, course, kind)?;
    migrate(root, &at)?;
    Ok(at)
}

/// The progress of `course`; empty when there is no file.
///
/// Errors: `Invalid` "Invalid path" for a link that leaves the library; `Io` for a file that is
/// not JSON (with the parser's text) or not an object.
pub fn read(
    root: &Path,
    area: &UserArea,
    course: &str,
    kind: Kind,
) -> Result<ProgressFile, ApiError> {
    let _guard = lock();
    let at = open(root, area, course, kind)?;
    if !at.read.is_file() {
        return Ok(ProgressFile::default());
    }
    let bytes = fs::read(&at.read).map_err(|e| ApiError::io(e.to_string()))?;
    // As a JSON value first, as v0.6.3 read it: a key that stands twice is its last.
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| ApiError::io(e.to_string()))?;
    if !value.is_object() {
        return Err(ApiError::io(kind.not_an_object()));
    }
    serde_json::from_value(value).map_err(|e| ApiError::io(e.to_string()))
}

/// Replaces the progress of `course` with `data`.
///
/// Errors: `Invalid` "Invalid path" for a link that leaves the library; `Io` when the file can't
/// be written (the old file stays, and no temporary file).
pub fn write(
    root: &Path,
    area: &UserArea,
    course: &str,
    kind: Kind,
    data: &ProgressFile,
) -> Result<(), ApiError> {
    let _guard = lock();
    let at = open(root, area, course, kind)?;
    let value = serde_json::to_value(data).map_err(|e| ApiError::io(e.to_string()))?;
    let mut bytes =
        serde_json::to_vec_pretty(&sorted_keys(&value)).map_err(|e| ApiError::io(e.to_string()))?;
    bytes.push(b'\n');
    let parent = at
        .entry
        .parent()
        .ok_or_else(|| ApiError::io("Invalid progress path"))?;
    fs::create_dir_all(parent).map_err(|e| ApiError::io(e.to_string()))?;
    atomic_file::replace(&at.entry, &bytes)
}
