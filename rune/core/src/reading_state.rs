//! Reading state, `.arbor/users/<email>/local/reading.json`: how far the user has read each
//! lecture, in the form v0.6.3 wrote and the Tauri app still reads.
//!
//! The file is pretty-printed with a final newline:
//! `{"version":1,"digests":{"<class>/digests/<file>.md":{"fraction":0.4,"last_opened":"…Z"}}}`.
//! v0.6.3 held the digests in a hash map, so their order in the file was whatever the hash
//! gave; here they are written in key order, which every reader accepts.
//!
//! A write keeps the furthest fraction ever seen for a lecture and sets when it was last
//! opened. How the file reads when it isn't what it should be, as v0.6.3 reads it: a file that
//! is missing, can't be read, doesn't parse or has the wrong type of field, or is of another
//! `version`, reads as no entry at all. A write on top of such a file replaces it with one that
//! holds the one entry written (what was in it is not recoverable by this code, and nothing
//! reads or repairs it before). Fields of an entry this doesn't know are dropped by the next
//! write. One lock serialises the writes of this process, and the file is put in place with a
//! temporary file and a rename, so two writes of two Arbors lose one of them but never
//! interleave.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atomic_file;
use crate::clock::Clock;
use crate::error::ApiError;
use crate::library_paths::{resolve_entry, resolve_for_write, UserArea, UserNames};
use crate::names::validate_digest_path;

static READING_STATE_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// A lock a panic poisoned is taken over: the file is only ever replaced whole.
fn write_lock() -> MutexGuard<'static, ()> {
    READING_STATE_WRITE_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// From this fraction on, a lecture counts as read.
const READ_FRACTION: f64 = 0.9;
const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DigestRecord {
    fraction: f64,
    last_opened: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReadingStateFile {
    version: u32,
    #[serde(default)]
    digests: BTreeMap<String, DigestRecord>,
}

impl ReadingStateFile {
    fn empty() -> ReadingStateFile {
        ReadingStateFile {
            version: STATE_VERSION,
            digests: BTreeMap::new(),
        }
    }
}

fn clamp_fraction(fraction: f64) -> f64 {
    fraction.clamp(0.0, 1.0)
}

fn load_state_file(path: &Path) -> ReadingStateFile {
    if !path.is_file() {
        return ReadingStateFile::empty();
    }
    let Ok(bytes) = fs::read(path) else {
        return ReadingStateFile::empty();
    };
    match serde_json::from_slice::<ReadingStateFile>(&bytes) {
        Ok(state) if state.version == STATE_VERSION => state,
        _ => ReadingStateFile::empty(),
    }
}

/// How the reading state of one library is read and written, through `names` (which says what the
/// user's folder is called: git's `user.email`) and `clock`.
pub struct ReadingState<'a> {
    pub names: &'a dyn UserNames,
    pub clock: &'a dyn Clock,
}

impl ReadingState<'_> {
    /// Where the state is read from, and the entry a write replaces: the same file, unless that
    /// is a link, which is replaced itself and never written through.
    fn paths(&self, root: &Path) -> Result<(PathBuf, PathBuf), ApiError> {
        let area = UserArea::open(self.names, root)?;
        let relative = area.relative("local").join("reading.json");
        Ok((
            resolve_for_write(root, &relative)?,
            resolve_entry(root, &relative)?,
        ))
    }

    /// Every lecture with an entry: `{"<digest>": {"fraction", "last_opened", "read"}}`.
    pub fn read(&self, root: &Path) -> Result<Value, ApiError> {
        let state = load_state_file(&self.paths(root)?.0);
        let mut out = Map::new();
        for (digest, record) in state.digests {
            out.insert(
                digest,
                json!({
                    "fraction": record.fraction,
                    "last_opened": record.last_opened,
                    "read": record.fraction >= READ_FRACTION,
                }),
            );
        }
        Ok(Value::Object(out))
    }

    /// Notes that `digest` was read up to `fraction` (kept between 0 and 1) just now. A fraction
    /// less than the one saved leaves that one.
    pub fn write(&self, root: &Path, digest: &str, fraction: f64) -> Result<(), ApiError> {
        validate_digest_path(digest)?;
        let fraction = clamp_fraction(fraction);
        let (path, entry_path) = self.paths(root)?;
        let _guard = write_lock();
        let mut state = load_state_file(&path);
        state.version = STATE_VERSION;
        let now = self.clock.now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let entry = state
            .digests
            .entry(digest.to_string())
            .or_insert_with(|| DigestRecord {
                fraction: 0.0,
                last_opened: now.clone(),
            });
        if fraction > entry.fraction {
            entry.fraction = fraction;
        }
        entry.last_opened = now;
        write_state(&entry_path, &state)
    }

    /// Removes one lecture's entry, which the app then shows as unread. Whether an entry was
    /// removed: a lecture with no entry, or no file at all, changes nothing and gives `false`,
    /// so a replace that runs twice is safe. Takes the lock a write takes.
    pub fn remove(&self, root: &Path, digest: &str) -> Result<bool, ApiError> {
        validate_digest_path(digest)?;
        let (path, entry_path) = self.paths(root)?;
        let _guard = write_lock();
        if !path.is_file() {
            return Ok(false);
        }
        let mut state = load_state_file(&path);
        if state.digests.remove(digest).is_none() {
            return Ok(false);
        }
        write_state(&entry_path, &state)?;
        Ok(true)
    }
}

fn write_state(path: &Path, state: &ReadingStateFile) -> Result<(), ApiError> {
    let parent = path
        .parent()
        .ok_or_else(|| ApiError::io("Invalid reading state path"))?;
    fs::create_dir_all(parent).map_err(|error| ApiError::io(error.to_string()))?;
    let mut bytes =
        serde_json::to_vec_pretty(state).map_err(|error| ApiError::io(error.to_string()))?;
    bytes.push(b'\n');
    atomic_file::replace(path, &bytes)
}
