//! `settings.json`, the file the Tauri app and this one share. [`SettingsStore`] reads and saves
//! it; the types here are what it holds.
//!
//! The file is read field by field: a field that is missing, of the wrong type, holding a value
//! this build doesn't know or one that can't be held reads as its default, and nothing else is
//! affected. Keys this app doesn't know (the Tauri app's workers, skill grants and skill index
//! among them) are kept in `extra` and left in the file as they are; one whose value can't be
//! held is only in the file.

mod file;
mod libraries;
mod merge;
mod read;
mod store;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, Value};

pub use store::{SaveSettingsArgs, Saved, SettingsStore};

pub const DEFAULT_MAX_RUNNING_JOBS: u8 = 3;
pub const MIN_MAX_RUNNING_JOBS: u8 = 1;
pub const MAX_MAX_RUNNING_JOBS: u8 = 6;
pub const DEFAULT_PROVIDER_ID: &str = "codex";

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum KnowledgeKind {
    #[default]
    Personal,
    Shared,
}

/// One library.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct KnowledgeRootEntry {
    pub path: String,
    pub kind: KnowledgeKind,
    pub name: String,
    pub worker_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The provider and model one library uses instead of the settings' own.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ProviderOverride {
    pub path: String,
    pub provider_id: String,
    pub model_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Settings {
    pub knowledge_root: Option<String>,
    pub knowledge_roots: Vec<KnowledgeRootEntry>,
    pub active_root: Option<String>,
    pub model_id: Option<String>,
    /// Kept as the file has it, a provider this build doesn't know included, so that what runs a
    /// job can refuse it by name.
    pub provider_id: String,
    pub appearance: Appearance,
    pub ollama_base_url: Option<String>,
    pub lmstudio_base_url: Option<String>,
    pub openai_base_url: Option<String>,
    pub anthropic_base_url: Option<String>,
    pub provider_overrides: Vec<ProviderOverride>,
    /// How many Update and study jobs may run at once across the app, 1-6.
    pub max_running_jobs: u8,
    /// Every key of the file that has no field here.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            knowledge_root: None,
            knowledge_roots: Vec::new(),
            active_root: None,
            model_id: None,
            provider_id: DEFAULT_PROVIDER_ID.to_string(),
            appearance: Appearance::default(),
            ollama_base_url: None,
            lmstudio_base_url: None,
            openai_base_url: None,
            anthropic_base_url: None,
            provider_overrides: Vec::new(),
            max_running_jobs: DEFAULT_MAX_RUNNING_JOBS,
            extra: Map::new(),
        }
    }
}

/// The last part of a path, for a library with no name of its own.
fn path_basename(path: &str) -> String {
    Path::new(path.trim_end_matches('/'))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

fn normalize_worker_id(raw: Option<String>) -> Option<String> {
    let id = raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    if id.eq_ignore_ascii_case("local") {
        None
    } else {
        Some(id)
    }
}

/// The settings as the app uses them: one entry per library, an active library that is one of
/// them, one override per path.
pub fn normalize_settings(mut s: Settings) -> Settings {
    s.max_running_jobs = s
        .max_running_jobs
        .clamp(MIN_MAX_RUNNING_JOBS, MAX_MAX_RUNNING_JOBS);

    // A file from before there were several libraries names one, in `knowledge_root`.
    if s.knowledge_roots.is_empty() {
        if let Some(path) = s.knowledge_root.as_deref().map(str::trim) {
            if !path.is_empty() {
                s.knowledge_roots.push(KnowledgeRootEntry {
                    path: path.to_string(),
                    kind: KnowledgeKind::Personal,
                    name: path_basename(path),
                    worker_id: None,
                    extra: Map::new(),
                });
            }
        }
    }

    let mut seen = HashSet::new();
    s.knowledge_roots.retain(|entry| {
        let trimmed = entry.path.trim();
        !trimmed.is_empty() && seen.insert(trimmed.to_string())
    });

    let active_valid = s
        .active_root
        .take()
        .filter(|p| s.knowledge_roots.iter().any(|e| e.path == *p));
    s.active_root = active_valid.or_else(|| s.knowledge_roots.first().map(|e| e.path.clone()));
    s.knowledge_root = s.active_root.clone();

    for entry in &mut s.knowledge_roots {
        entry.worker_id = normalize_worker_id(entry.worker_id.take());
    }

    let mut merged: Vec<ProviderOverride> = Vec::new();
    let mut index_by_path: HashMap<String, usize> = HashMap::new();
    for mut entry in s.provider_overrides.drain(..) {
        entry.path = entry.path.trim().to_string();
        entry.provider_id = entry.provider_id.trim().to_string();
        if entry.path.is_empty() || entry.provider_id.is_empty() {
            continue;
        }
        if let Some(&at) = index_by_path.get(&entry.path) {
            merged[at] = entry;
        } else {
            index_by_path.insert(entry.path.clone(), merged.len());
            merged.push(entry);
        }
    }
    s.provider_overrides = merged;

    s
}

pub fn provider_label(id: &str) -> String {
    match id {
        "codex" => "Codex".to_string(),
        "claude" => "Claude".to_string(),
        "grok" => "Grok".to_string(),
        "fake" => "Fake".to_string(),
        "ollama" => "Ollama".to_string(),
        "lmstudio" => "LM Studio".to_string(),
        "openai_api" => "OpenAI API".to_string(),
        "anthropic_api" => "Anthropic API".to_string(),
        other => other.to_string(),
    }
}

pub fn to_json(s: &Settings) -> String {
    serde_json::to_string_pretty(s).unwrap_or_else(|_| "{}".to_string())
}

/// The settings `text` holds, normalised. Text that isn't a JSON object holds none, so it reads
/// as the defaults.
pub fn from_json(text: &str) -> Settings {
    let parsed = match merge::Document::parse(text.as_bytes()) {
        Some((_, values)) => read::read(&values),
        None => Settings::default(),
    };
    normalize_settings(parsed)
}
