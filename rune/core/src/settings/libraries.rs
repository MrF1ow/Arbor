//! What an edit of the library list, or of which library is active, brings with it. It is applied
//! to the file after the merge, so that what is written agrees with itself and with what the
//! screen showed.

use serde::Deserialize;
use serde_json::{Map, Value};

use super::merge::Document;
use super::{normalize_settings, read, Settings};

/// `found` is the file as it was before the merge, normalised. `screen` is the settings as the
/// screen now has them; `loaded` and `edited` are its two copies as the merge compared them.
pub(super) fn settle(
    document: &mut Document,
    found: &Settings,
    screen: &Settings,
    loaded: &Map<String, Value>,
    edited: &Map<String, Value>,
) {
    // Removing the last library. Normalising fills an empty list from `knowledge_root`, for a
    // file from before there was a list, so the library would come back as a bare one unless
    // every caller knew to clear that field too.
    let removed_all = screen.knowledge_roots.is_empty()
        && loaded
            .get("knowledge_roots")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty());
    if removed_all {
        document.set("knowledge_roots", Value::Array(Vec::new()));
        document.set("knowledge_root", Value::Null);
    }

    let list_edited = removed_all || loaded.get("knowledge_roots") != edited.get("knowledge_roots");
    let active_edited = loaded.get("active_root") != edited.get("active_root");
    if list_edited {
        drop_unknown_workers(document);
    }
    if list_edited || active_edited {
        // The file may name an active library it no longer lists, or none at all, while the app
        // shows the one normalising picks. Left alone, a later edit of the list could make the
        // old name good again, or put another library first, and so switch libraries.
        let mut merged = read::read(&document.values());
        if !active_edited {
            merged.active_root = found.active_root.clone();
        }
        let active = normalize_settings(merged)
            .active_root
            .map_or(Value::Null, Value::String);
        document.set("active_root", active.clone());
        document.set("knowledge_root", active);
    }
}

/// The Tauri app refuses every save while a library names a worker that `workers` doesn't have,
/// and an edited list comes from a screen that may have loaded before that app removed one.
fn drop_unknown_workers(document: &mut Document) {
    // Only the ids are read, so something else in a worker that can't be held doesn't hide them.
    #[derive(Deserialize)]
    struct Worker {
        id: String,
    }
    let workers: Vec<Worker> = document
        .text_of("workers")
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let Some(Value::Array(mut list)) = document.value("knowledge_roots") else {
        return;
    };
    for entry in &mut list {
        let Some(worker) = entry.get_mut("worker_id") else {
            continue;
        };
        // The Tauri app trims both ids before it compares them; the list's are trimmed already.
        if worker
            .as_str()
            .is_some_and(|id| !workers.iter().any(|w| w.id.trim() == id))
        {
            *worker = Value::Null;
        }
    }
    document.set("knowledge_roots", Value::Array(list));
}
