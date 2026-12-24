//! The parsed JSON of `settings.json` as [`Settings`], one field at a time.

use serde_json::{Map, Value};

use super::{
    path_basename, Appearance, KnowledgeKind, KnowledgeRootEntry, ProviderOverride, Settings,
};

/// The settings `file` holds, as written: nothing is normalised here.
pub(super) fn read(file: &Map<String, Value>) -> Settings {
    let defaults = Settings::default();
    let mut rest = file.clone();
    // `shift_remove` keeps the order of what is left.
    let mut take = |key: &str| rest.shift_remove(key);
    Settings {
        knowledge_root: text(take("knowledge_root")),
        knowledge_roots: list(take("knowledge_roots"), library),
        active_root: text(take("active_root")),
        model_id: text(take("model_id")),
        provider_id: text(take("provider_id")).unwrap_or(defaults.provider_id),
        appearance: appearance(take("appearance")),
        ollama_base_url: text(take("ollama_base_url")),
        lmstudio_base_url: text(take("lmstudio_base_url")),
        openai_base_url: text(take("openai_base_url")),
        anthropic_base_url: text(take("anthropic_base_url")),
        provider_overrides: list(take("provider_overrides"), provider_override),
        max_running_jobs: max_running_jobs(take("max_running_jobs"))
            .unwrap_or(defaults.max_running_jobs),
        extra: rest,
    }
}

fn text(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

/// Any whole number, `None` for anything else. The cast stops at the ends of `u8`, and normalising
/// then clamps to what the app can run.
fn max_running_jobs(value: Option<Value>) -> Option<u8> {
    let number = value?.as_f64()?;
    if number.fract() != 0.0 {
        return None;
    }
    Some(number as u8)
}

fn appearance(value: Option<Value>) -> Appearance {
    match text(value).as_deref() {
        Some("light") => Appearance::Light,
        Some("dark") => Appearance::Dark,
        _ => Appearance::System,
    }
}

/// A list, without the entries `entry` can't use. Anything but a list is an empty one.
fn list<T>(value: Option<Value>, entry: fn(Map<String, Value>) -> Option<T>) -> Vec<T> {
    let Some(Value::Array(values)) = value else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|value| match value {
            Value::Object(map) => entry(map),
            _ => None,
        })
        .collect()
}

/// A library needs a path; its other fields have defaults.
fn library(mut rest: Map<String, Value>) -> Option<KnowledgeRootEntry> {
    let path = text(rest.shift_remove("path"))?;
    let kind = match text(rest.shift_remove("kind")).as_deref() {
        Some("shared") => KnowledgeKind::Shared,
        _ => KnowledgeKind::Personal,
    };
    let name = text(rest.shift_remove("name")).unwrap_or_else(|| path_basename(path.trim()));
    let worker_id = text(rest.shift_remove("worker_id"));
    Some(KnowledgeRootEntry {
        path,
        kind,
        name,
        worker_id,
        extra: rest,
    })
}

/// An override needs a library and a provider.
fn provider_override(mut rest: Map<String, Value>) -> Option<ProviderOverride> {
    let path = text(rest.shift_remove("path"))?;
    let provider_id = text(rest.shift_remove("provider_id"))?;
    let model_id = text(rest.shift_remove("model_id"));
    Some(ProviderOverride {
        path,
        provider_id,
        model_id,
        extra: rest,
    })
}
