//! The settings types of v0.6.3, as its desktop crate reads `settings.json` with them (commit
//! b8fd130, `desktop/src-tauri/src/settings.rs`: the types, their defaults and the clamp of
//! `max_running_jobs`, copied as they are; the worker and validation code that follows them there
//! is left out, and with it the two imports only that code used).
//!
//! `tests/settings_v063.rs` parses what this crate writes with them: v0.6.3 falls back to its
//! defaults for a file it can't parse, and its next save would then write them over every library.
#![allow(dead_code)]

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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

fn deserialize_knowledge_kind<'de, D>(deserializer: D) -> Result<KnowledgeKind, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(match raw.as_deref() {
        Some("shared") => KnowledgeKind::Shared,
        _ => KnowledgeKind::Personal,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnowledgeRootEntry {
    pub path: String,
    #[serde(default, deserialize_with = "deserialize_knowledge_kind")]
    pub kind: KnowledgeKind,
    pub name: String,
    #[serde(default)]
    pub worker_id: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SshWorker {
    pub id: String,
    pub label: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub identity_file: Option<String>,
    pub worker_cmd: String,
    pub remote_root: String,
}

fn default_provider_id() -> String {
    "codex".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillGrant {
    pub id: String,
    pub commit: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderOverride {
    pub path: String,
    pub provider_id: String,
    #[serde(default)]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default)]
    pub knowledge_root: Option<String>,
    #[serde(default)]
    pub knowledge_roots: Vec<KnowledgeRootEntry>,
    #[serde(default)]
    pub active_root: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default = "default_provider_id")]
    pub provider_id: String,
    #[serde(default)]
    pub appearance: Appearance,
    #[serde(default)]
    pub ollama_base_url: Option<String>,
    #[serde(default)]
    pub lmstudio_base_url: Option<String>,
    #[serde(default)]
    pub openai_base_url: Option<String>,
    #[serde(default)]
    pub anthropic_base_url: Option<String>,
    #[serde(default)]
    pub skill_index_source: String,
    #[serde(default)]
    pub skill_index_ref: String,
    #[serde(default)]
    pub skill_grants: Vec<SkillGrant>,
    #[serde(default)]
    pub provider_overrides: Vec<ProviderOverride>,
    #[serde(default)]
    pub workers: Vec<SshWorker>,
    /// How many Update and study jobs may run at once across the app, 1-6.
    #[serde(
        default = "default_max_running_jobs",
        deserialize_with = "deserialize_max_running_jobs"
    )]
    pub max_running_jobs: u8,
}

pub const DEFAULT_MAX_RUNNING_JOBS: u8 = 3;
pub const MIN_MAX_RUNNING_JOBS: u8 = 1;
pub const MAX_MAX_RUNNING_JOBS: u8 = 6;

fn default_max_running_jobs() -> u8 {
    DEFAULT_MAX_RUNNING_JOBS
}

fn clamp_max_running_jobs(value: i64) -> u8 {
    value.clamp(MIN_MAX_RUNNING_JOBS as i64, MAX_MAX_RUNNING_JOBS as i64) as u8
}

/// Any whole number loads: an out-of-range value is clamped instead of failing the whole file
/// (a failed parse would reset every other setting to its default).
fn deserialize_max_running_jobs<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    Ok(clamp_max_running_jobs(value))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            knowledge_root: None,
            knowledge_roots: vec![],
            active_root: None,
            model_id: None,
            provider_id: default_provider_id(),
            appearance: Appearance::default(),
            ollama_base_url: None,
            lmstudio_base_url: None,
            openai_base_url: None,
            anthropic_base_url: None,
            skill_index_source: String::new(),
            skill_index_ref: String::new(),
            skill_grants: vec![],
            provider_overrides: vec![],
            workers: vec![],
            max_running_jobs: DEFAULT_MAX_RUNNING_JOBS,
        }
    }
}
