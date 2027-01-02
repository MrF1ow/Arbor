//! Versioned shell-layout persistence at `<config>/rune-ui.json` (RFC D34, B46, B47, B83, B107).
//!
//! - Missing file -> defaults, nothing renamed.
//! - Unreadable, malformed JSON, non-object, or unknown `version` -> rename to `rune-ui.json.bad`
//!   (replacing any older `.bad`), start on defaults, record a warning message. If the rename
//!   itself fails, run on defaults in memory and never overwrite the bad file.
//! - Wrong-type fields read as their defaults; unknown keys are dropped on the next write.
//! - Writes are debounced (500 ms) and atomic (temp file + rename), with a synchronous flush on
//!   quit.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::theme::{
    LOG_DEFAULT_HEIGHT, LOG_MAX_HEIGHT_RATIO, LOG_MIN_HEIGHT, SIDEBAR_DEFAULT_HIDE_BREAKPOINT,
};

pub const UI_STATE_VERSION: u64 = 1;
pub const UI_STATE_FILENAME: &str = "rune-ui.json";
pub const UI_STATE_BAD_FILENAME: &str = "rune-ui.json.bad";
pub const UI_STATE_DEBOUNCE_SECS: f64 = 0.5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastClass {
    pub root: String,
    pub course: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub version: u64,
    /// `None` means the user has not toggled the sidebar yet: default open at `>= 1024 px`,
    /// hidden below `1024 px` (U2.3).
    pub sidebar_open: Option<bool>,
    pub log_open: bool,
    pub log_height: f32,
    pub threads_open: bool,
    pub last_class: Option<LastClass>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            version: UI_STATE_VERSION,
            sidebar_open: None,
            log_open: false,
            log_height: LOG_DEFAULT_HEIGHT,
            threads_open: true,
            last_class: None,
        }
    }
}

impl UiState {
    /// Clamps `log_height` to `[120, max(120, window_height * 0.6)]`.
    pub fn clamp_log_height(height: f32, window_height: f32) -> f32 {
        let max_h = (window_height * LOG_MAX_HEIGHT_RATIO).max(LOG_MIN_HEIGHT);
        if !height.is_finite() {
            return LOG_DEFAULT_HEIGHT.clamp(LOG_MIN_HEIGHT, max_h);
        }
        height.clamp(LOG_MIN_HEIGHT, max_h)
    }

    /// Whether the desktop sidebar should be visible at `window_width`.
    pub fn effective_sidebar_open(&self, window_width: f32) -> bool {
        self.sidebar_open
            .unwrap_or(window_width >= SIDEBAR_DEFAULT_HIDE_BREAKPOINT)
    }

    fn to_json_string(&self) -> Result<String, serde_json::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            version: u64,
            sidebar_open: Option<bool>,
            log_open: bool,
            log_height: f32,
            threads_open: bool,
            last_class: &'a Option<LastClass>,
        }
        serde_json::to_string_pretty(&Wire {
            version: UI_STATE_VERSION,
            sidebar_open: self.sidebar_open,
            log_open: self.log_open,
            log_height: self.log_height,
            threads_open: self.threads_open,
            last_class: &self.last_class,
        })
    }
}

#[derive(Debug)]
pub struct LoadReport {
    pub state: UiState,
    pub can_write: bool,
    pub warnings: Vec<String>,
}

/// Manages loading, debounced saving, and quit-flushing of `<config>/rune-ui.json`.
#[derive(Debug)]
pub struct UiStateStore {
    path: Option<PathBuf>,
    pub state: UiState,
    can_write: bool,
    dirty: bool,
    save_due: Option<f64>,
    pub startup_warnings: Vec<String>,
}

impl UiStateStore {
    /// In-memory store for headless scenes and unit tests that should not touch disk.
    pub fn memory(state: UiState) -> Self {
        Self {
            path: None,
            state,
            can_write: false,
            dirty: false,
            save_due: None,
            startup_warnings: Vec::new(),
        }
    }

    /// Loads `<config_dir>/rune-ui.json` following B47/D34 rules.
    pub fn load(config_dir: &Path, window_height: f32) -> Self {
        let path = config_dir.join(UI_STATE_FILENAME);
        let report = load_file(&path, window_height);
        Self {
            path: Some(path),
            state: report.state,
            can_write: report.can_write,
            dirty: false,
            save_due: None,
            startup_warnings: report.warnings,
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    #[allow(dead_code)]
    pub fn can_write(&self) -> bool {
        self.can_write
    }

    #[allow(dead_code)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn save_due(&self) -> Option<f64> {
        self.save_due
    }

    /// Marks the state modified and arms the 500 ms debounce deadline.
    pub fn mark_dirty(&mut self, now: f64) {
        self.dirty = true;
        if self.can_write && self.path.is_some() {
            self.save_due = Some(now + UI_STATE_DEBOUNCE_SECS);
        }
    }

    /// Writes to disk if the debounce deadline has elapsed. Returns any write error for logging.
    pub fn poll_save(&mut self, now: f64) -> Option<String> {
        let due = self.save_due?;
        if now < due {
            return None;
        }
        self.flush_now()
    }

    /// Synchronously writes pending changes to disk (called on quit and debounce expiry).
    pub fn flush_now(&mut self) -> Option<String> {
        self.save_due = None;
        if !self.dirty || !self.can_write {
            return None;
        }
        let path = self.path.as_deref()?;
        match write_atomic(path, &self.state) {
            Ok(()) => {
                self.dirty = false;
                None
            }
            Err(err) => Some(format!("Failed to save {}: {err}", path.display())),
        }
    }
}

fn load_file(path: &Path, window_height: f32) -> LoadReport {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LoadReport {
                state: UiState::default(),
                can_write: true,
                warnings: Vec::new(),
            };
        }
        Err(err) => {
            return handle_bad_file(path, &format!("Could not read {}: {err}", path.display()));
        }
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return handle_bad_file(
                path,
                &format!("Malformed JSON in {}: {err}", path.display()),
            );
        }
    };

    let Some(obj) = parsed.as_object() else {
        return handle_bad_file(
            path,
            &format!("{} root must be a JSON object", path.display()),
        );
    };

    let version = obj.get("version").and_then(Value::as_u64);
    if version != Some(UI_STATE_VERSION) {
        return handle_bad_file(
            path,
            &format!(
                "Unknown version {:?} in {} (expected {UI_STATE_VERSION})",
                obj.get("version"),
                path.display()
            ),
        );
    }

    let defaults = UiState::default();
    let sidebar_open = match obj.get("sidebar_open") {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Null) | None => None,
        _ => defaults.sidebar_open,
    };
    let log_open = obj
        .get("log_open")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.log_open);
    let raw_height = obj
        .get("log_height")
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(defaults.log_height);
    let log_height = UiState::clamp_log_height(raw_height, window_height);
    let threads_open = obj
        .get("threads_open")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.threads_open);
    let last_class = obj
        .get("last_class")
        .and_then(Value::as_object)
        .and_then(|lc| {
            let root = lc.get("root")?.as_str()?;
            let course = lc.get("course")?.as_str()?;
            if root.is_empty() || course.is_empty() {
                return None;
            }
            Some(LastClass {
                root: root.to_string(),
                course: course.to_string(),
            })
        });

    LoadReport {
        state: UiState {
            version: UI_STATE_VERSION,
            sidebar_open,
            log_open,
            log_height,
            threads_open,
            last_class,
        },
        can_write: true,
        warnings: Vec::new(),
    }
}

fn handle_bad_file(path: &Path, reason: &str) -> LoadReport {
    let bad_path = path.with_file_name(UI_STATE_BAD_FILENAME);
    match fs::rename(path, &bad_path) {
        Ok(()) => LoadReport {
            state: UiState::default(),
            can_write: true,
            warnings: vec![format!(
                "{reason}; renamed to {} and reset to defaults",
                bad_path.display()
            )],
        },
        Err(rename_err) => LoadReport {
            state: UiState::default(),
            can_write: false,
            warnings: vec![format!(
                "{reason}; could not rename to {} ({rename_err}); running on defaults without overwriting",
                bad_path.display()
            )],
        },
    }
}

fn write_atomic(path: &Path, state: &UiState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = state
        .to_json_string()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, format!("{json}\n"))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_starts_on_defaults_and_creates_nothing() {
        let dir = TempDir::new().unwrap();
        let store = UiStateStore::load(dir.path(), 760.0);
        assert_eq!(store.state, UiState::default());
        assert!(store.can_write());
        assert!(store.startup_warnings.is_empty());
        assert!(!dir.path().join(UI_STATE_FILENAME).exists());
        assert!(!dir.path().join(UI_STATE_BAD_FILENAME).exists());
    }

    #[test]
    fn corrupt_json_renames_to_bad_and_uses_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(UI_STATE_FILENAME);
        fs::write(&path, "{not json").unwrap();

        let store = UiStateStore::load(dir.path(), 760.0);
        assert_eq!(store.state, UiState::default());
        assert!(store.can_write());
        assert_eq!(store.startup_warnings.len(), 1);
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(dir.path().join(UI_STATE_BAD_FILENAME)).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn unknown_version_renames_to_bad_replacing_older_bad() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(UI_STATE_FILENAME);
        let bad = dir.path().join(UI_STATE_BAD_FILENAME);
        fs::write(&bad, "older").unwrap();
        fs::write(&path, r#"{"version": 99, "log_open": true}"#).unwrap();

        let store = UiStateStore::load(dir.path(), 760.0);
        assert_eq!(store.state, UiState::default());
        assert!(store.can_write());
        assert_eq!(store.startup_warnings.len(), 1);
        assert!(!path.exists());
        assert!(fs::read_to_string(&bad).unwrap().contains("99"));
    }

    #[test]
    fn wrong_type_fields_and_unknown_keys_fall_back_and_drop_on_save() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(UI_STATE_FILENAME);
        fs::write(
            &path,
            r#"{
                "version": 1,
                "sidebar_open": "nope",
                "log_open": true,
                "log_height": 99999,
                "threads_open": 123,
                "last_class": {"root": "/lib", "course": "Bio 101"},
                "future_extra_key": "drop me"
            }"#,
        )
        .unwrap();

        let mut store = UiStateStore::load(dir.path(), 760.0);
        assert_eq!(store.state.sidebar_open, None);
        assert!(store.state.log_open);
        assert_eq!(store.state.log_height, 760.0 * 0.6);
        assert!(store.state.threads_open);
        assert_eq!(
            store.state.last_class,
            Some(LastClass {
                root: "/lib".into(),
                course: "Bio 101".into(),
            })
        );

        store.mark_dirty(1.0);
        assert!(store.poll_save(1.2).is_none());
        assert!(store.is_dirty());
        assert!(store.poll_save(1.6).is_none());
        assert!(!store.is_dirty());

        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("future_extra_key"));
        assert!(written.contains("\"version\": 1"));
    }

    #[test]
    fn round_trip_persists_all_fields() {
        let dir = TempDir::new().unwrap();
        let mut store = UiStateStore::load(dir.path(), 800.0);
        store.state.sidebar_open = Some(false);
        store.state.log_open = true;
        store.state.log_height = 310.0;
        store.state.threads_open = false;
        store.state.last_class = Some(LastClass {
            root: "/vault".into(),
            course: "Chem 202".into(),
        });
        store.mark_dirty(0.0);
        assert!(store.flush_now().is_none());

        let reloaded = UiStateStore::load(dir.path(), 800.0);
        assert_eq!(reloaded.state, store.state);
    }

    #[test]
    fn effective_sidebar_open_respects_1024_breakpoint_until_toggled() {
        let mut state = UiState::default();
        assert!(!state.effective_sidebar_open(900.0));
        assert!(state.effective_sidebar_open(1024.0));
        assert!(state.effective_sidebar_open(1200.0));
        state.sidebar_open = Some(true);
        assert!(state.effective_sidebar_open(900.0));
        state.sidebar_open = Some(false);
        assert!(!state.effective_sidebar_open(1200.0));
    }
}
