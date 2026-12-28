//! Reading and saving `settings.json`.
//!
//! The file is shared with the Tauri app, so a save never writes what a screen holds over it: it
//! reads the file again, changes only what was edited (and what an edit of the libraries brings
//! with it) and puts the result in its place in one step. Every save in this app goes through one
//! lock. A save by the Tauri app that lands between that read and the rename is lost.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use rune_core::dirs::AppDirs;
use serde_json::{Map, Value};

use super::file::{self, OnDisk, Stamp};
use super::merge::Document;
use super::{libraries, normalize_settings, read, Settings};
use crate::atomic_file::Staged;
use crate::error::ApiError;
use crate::log::{Level, LogWriter};

const FILE: &str = "settings.json";
/// The file as it was before the first save that found one it could read. That may be a file
/// this app wrote itself, when the first save had none.
const BEFORE_RUNE: &str = "settings.json.before-rune";
/// A file that couldn't be read, set aside by the save that replaced it.
const BAD: &str = "settings.json.bad";
/// The waits before a file that doesn't parse is read again, 200 ms in all: the Tauri app
/// empties the file and then writes it, and a save can land in between.
const REREAD_AFTER: [Duration; 3] = [
    Duration::from_millis(20),
    Duration::from_millis(60),
    Duration::from_millis(120),
];

/// The settings as a screen loaded them and as it now has them.
#[derive(Debug, Clone, PartialEq)]
pub struct SaveSettingsArgs {
    pub loaded: Settings,
    pub edited: Settings,
}

/// What a save did.
#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    /// The settings now on disk.
    pub settings: Settings,
    /// The settings the file held just before; the defaults if it held none.
    pub previous: Settings,
    /// Libraries that were listed, in the file or when this app last read it, and no longer are.
    /// Only reported: nothing in Core reads it yet, so what belongs to a removed library (its jobs,
    /// chat answers, search connection and queued grades) is not ended by a save.
    pub removed_roots: Vec<String>,
}

pub struct SettingsStore {
    path: PathBuf,
    log: Arc<LogWriter>,
    /// Held by a save from its read of the file until what follows it has run.
    saving: Mutex<()>,
    /// Held only for a read, or for the moment a save puts its file in place, so a screen never
    /// waits for a whole save. A save takes it after `saving`; nothing takes them the other way.
    state: Mutex<State>,
    wait: Box<dyn Fn(Duration) + Send + Sync>,
}

#[derive(Default)]
struct State {
    /// The last settings read, and the version of the file they came from.
    cache: Option<(Stamp, Settings)>,
    /// The libraries of the last successful read or save.
    known_roots: Vec<String>,
}

impl SettingsStore {
    pub fn new(dirs: &AppDirs, log: Arc<LogWriter>) -> SettingsStore {
        SettingsStore {
            path: dirs.config().join(FILE),
            log,
            saving: Mutex::default(),
            state: Mutex::default(),
            wait: Box::new(thread::sleep),
        }
    }

    /// Replaces how a save waits before it reads a file again, so a test needs no sleep.
    pub fn with_wait(mut self, wait: impl Fn(Duration) + Send + Sync + 'static) -> SettingsStore {
        self.wait = Box::new(wait);
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The settings in the file, normalised: the defaults when there is no file, an error while
    /// there is one that can't be read. Nothing is written. A file that hasn't changed isn't
    /// read again. A save in progress isn't waited for: until it is done, this gives what is there.
    pub fn get(&self) -> Result<Settings, ApiError> {
        let mut state = self.state();
        // Taken before the read: a change in between is then seen the next time.
        let stamp = file::stamp(&self.path).ok();
        if let (Some((cached, settings)), Some(stamp)) = (&state.cache, &stamp) {
            if cached == stamp {
                return Ok(settings.clone());
            }
        }
        let settings = match file::read(&self.path) {
            OnDisk::Missing => Settings::default(),
            OnDisk::Read { bytes, .. } => match Document::parse(&bytes) {
                Some((_, values)) => settings_of(&values),
                None => return Err(self.unreadable()),
            },
            OnDisk::Unreadable { .. } => return Err(self.unreadable()),
        };
        state.known_roots = roots(&settings);
        state.cache = stamp.map(|stamp| (stamp, settings.clone()));
        Ok(settings)
    }

    /// The settings the app runs on: as [`SettingsStore::get`], with the defaults while the file
    /// can't be read.
    pub fn current(&self) -> Settings {
        self.get().unwrap_or_default()
    }

    /// Merges what `args` edited into the file as it is now.
    ///
    /// `follow` runs after a successful write and before any other save can start, for what
    /// must happen together with it, such as stopping the work of a removed library. It may read
    /// the settings, and gets the new ones; it must not save.
    pub fn save(
        &self,
        args: &SaveSettingsArgs,
        follow: impl FnOnce(&Saved),
    ) -> Result<Saved, ApiError> {
        let _saving = self.saving();
        let target = file::resolve(&self.path);
        let mut found = find(&target);
        for wait in REREAD_AFTER {
            if !matches!(found, Found::Unreadable { read: true, .. }) {
                break;
            }
            (self.wait)(wait);
            found = find(&target);
        }

        let bad = self.path.with_file_name(BAD);
        let (mut document, previous, mode, set_aside) = match found {
            Found::Nothing => (Document::defaults(), Settings::default(), None, false),
            Found::Settings {
                document,
                values,
                bytes,
                mode,
            } => {
                if mode & 0o200 == 0 {
                    return Err(read_only());
                }
                self.copy_before_first_save(&bytes, mode)?;
                (document, settings_of(&values), Some(mode), false)
            }
            Found::Unreadable { mode, .. } => {
                // The new file takes this mode, so no later save could write it either.
                if mode.is_some_and(|mode| mode & 0o600 == 0o400) {
                    return Err(read_only());
                }
                if same_file(&target, &bad) {
                    return Err(ApiError::io(format!(
                        "{FILE} leads to {BAD}, so it can't be set aside"
                    )));
                }
                (Document::defaults(), Settings::default(), mode, true)
            }
        };

        let (loaded, edited) = (values_of(&args.loaded)?, values_of(&args.edited)?);
        document.merge(&loaded, &edited);
        libraries::settle(&mut document, &previous, &args.edited, &loaded, &edited);
        let text = document
            .to_text()
            .map_err(|e| ApiError::io(e.to_string()))?;
        if let Some(folder) = self.path.parent() {
            fs::create_dir_all(folder).map_err(io_error)?;
        }
        // A new file is the owner's alone, as is one replacing a file the owner couldn't read.
        let mode = mode.filter(|mode| mode & 0o400 != 0).unwrap_or(0o600);
        // Written before anything moves, so a full disk or a read-only folder changes nothing.
        let staged = Staged::new(&target, text.as_bytes(), mode).map_err(io_error)?;
        // From here a read waits, so none finds the file gone between the two renames.
        let mut state = self.state();
        if set_aside {
            fs::rename(&target, &bad).map_err(io_error)?;
            self.log.log(
                Level::Warn,
                "settings",
                &format!("{FILE} could not be read; it is now {}", bad.display()),
            );
        }
        staged.commit().map_err(io_error)?;

        let settings = super::from_json(&text);
        let kept = roots(&settings);
        let mut removed_roots = Vec::new();
        for root in roots(&previous).iter().chain(&state.known_roots) {
            if !kept.contains(root) && !removed_roots.contains(root) {
                removed_roots.push(root.clone());
            }
        }
        state.known_roots = kept;
        drop(state);
        let saved = Saved {
            settings,
            previous,
            removed_roots,
        };
        follow(&saved);
        Ok(saved)
    }

    fn copy_before_first_save(&self, bytes: &[u8], mode: u32) -> Result<(), ApiError> {
        let copy = self.path.with_file_name(BEFORE_RUNE);
        // Not `exists`: a link that leads nowhere is still something to leave alone.
        if fs::symlink_metadata(&copy).is_ok() {
            return Ok(());
        }
        Staged::new(&copy, bytes, mode)
            .and_then(Staged::commit)
            .map_err(io_error)
    }

    fn unreadable(&self) -> ApiError {
        ApiError::io(format!(
            "Arbor could not read its settings: {}",
            self.path.display()
        ))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing of a caller's runs while it is held, and a half-made change can't be left in it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn saving(&self) -> MutexGuard<'_, ()> {
        self.saving.lock().unwrap_or_else(|poisoned| {
            self.saving.clear_poison();
            self.log.log(
                Level::Warn,
                "settings",
                "a panic left the settings lock; it is taken back",
            );
            poisoned.into_inner()
        })
    }
}

/// Replacing a file needs no right to write to it, so a save has to look at the mode itself.
fn read_only() -> ApiError {
    ApiError::io(format!("{FILE} is read-only"))
}

/// What a save found where the file should be.
enum Found {
    Nothing,
    Settings {
        document: Document,
        values: Map<String, Value>,
        bytes: Vec<u8>,
        mode: u32,
    },
    Unreadable {
        mode: Option<u32>,
        /// The bytes were read and don't parse: a writer may still be at them.
        read: bool,
    },
}

fn find(target: &Path) -> Found {
    match file::read(target) {
        OnDisk::Missing => Found::Nothing,
        OnDisk::Read { bytes, mode } => match Document::parse(&bytes) {
            Some((document, values)) => Found::Settings {
                document,
                values,
                bytes,
                mode,
            },
            None => Found::Unreadable {
                mode: Some(mode),
                read: true,
            },
        },
        OnDisk::Unreadable { mode } => Found::Unreadable { mode, read: false },
    }
}

fn settings_of(values: &Map<String, Value>) -> Settings {
    normalize_settings(read::read(values))
}

/// The settings as JSON values, normalised: what normalising changes is then the same on both
/// sides of the comparison and is never taken for an edit.
fn values_of(settings: &Settings) -> Result<Map<String, Value>, ApiError> {
    match serde_json::to_value(normalize_settings(settings.clone())) {
        Ok(Value::Object(values)) => Ok(values),
        Ok(_) => Err(ApiError::io("settings are not an object")),
        Err(e) => Err(ApiError::io(e.to_string())),
    }
}

fn roots(settings: &Settings) -> Vec<String> {
    settings
        .knowledge_roots
        .iter()
        .map(|entry| entry.path.clone())
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn io_error(error: io::Error) -> ApiError {
    ApiError::io(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;

    #[test]
    fn a_file_that_has_not_changed_is_not_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let log = LogWriter::with_output(
            Err(io::Error::other("no log here")),
            "the test log",
            Level::Info,
            Arc::new(SystemClock),
            Box::new(|_| {}),
        );
        let store = SettingsStore {
            path: dir.path().join(FILE),
            log,
            saving: Mutex::default(),
            state: Mutex::default(),
            wait: Box::new(|_| {}),
        };
        fs::write(store.path(), r#"{"model_id":"from-file"}"#).unwrap();
        store.get().unwrap();
        // Only the cache can give this.
        if let Some((_, cached)) = &mut store.state().cache {
            cached.model_id = Some("from-cache".into());
        }
        assert_eq!(store.get().unwrap().model_id.as_deref(), Some("from-cache"));
    }
}
