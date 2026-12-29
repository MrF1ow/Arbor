//! What a `sync` call's answer means for the library: whether the sync went through, stopped on a
//! conflict, or failed, and the lines the UI is told about it. v0.6.3's reading, unchanged.

use serde_json::{json, Value};

use crate::job_scheduler::SyncOutcome;
use crate::json_keys::sorted_keys;

/// One `sync` call, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRun {
    pub outcome: SyncOutcome,
    /// The `sync_conflict` line to show, so the conflict dialog opens.
    pub conflict_line: Option<String>,
    /// Shown as a sync warning when the sync failed (never a job failure).
    pub warning: Option<String>,
    /// A `sync_done` line, when a clean sync changed HEAD (it pulled commits), so the UI reloads
    /// the library.
    pub done_line: Option<String>,
}

/// The worker printed a `sync_conflict` event as its answer (`sync --if-enabled`, and the sync a
/// grading or card commit makes).
fn is_sync_conflict_event(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("sync_conflict")
}

/// A plain `sync` or `sync-continue` reports its conflict as a failed report.
fn is_conflict_report(value: &Value) -> bool {
    value.get("ok").and_then(Value::as_bool) == Some(false)
        && value.get("action").and_then(Value::as_str) == Some("conflict")
}

/// Whether a worker answer reports a sync conflict, in either shape.
pub fn reports_sync_conflict(value: &Value) -> bool {
    is_sync_conflict_event(value) || is_conflict_report(value)
}

/// Reads the answer of a `sync`, `sync --if-enabled` or `sync-continue` call: a conflict is the
/// `sync_conflict` event or a report with `action: "conflict"`; any other failure is a warning.
pub fn classify_sync_result(result: Result<Value, String>) -> SyncRun {
    let value = match result {
        Ok(value) => value,
        Err(message) => {
            return SyncRun {
                outcome: SyncOutcome::Failed,
                conflict_line: None,
                warning: Some(message),
                done_line: None,
            }
        }
    };
    if is_sync_conflict_event(&value) {
        return SyncRun {
            outcome: SyncOutcome::Conflict,
            conflict_line: Some(sorted_keys(&value).to_string()),
            warning: None,
            done_line: None,
        };
    }
    if is_conflict_report(&value) {
        let files = value.get("files").cloned().unwrap_or_else(|| json!([]));
        let names = files
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let line = sorted_keys(&json!({
            "type": "sync_conflict",
            "files": files,
            "message": format!("Sync conflict in: {names}"),
        }))
        .to_string();
        return SyncRun {
            outcome: SyncOutcome::Conflict,
            conflict_line: Some(line),
            warning: None,
            done_line: None,
        };
    }
    let head_changed = value.get("head_changed").and_then(Value::as_bool) == Some(true);
    let done_line = head_changed.then(|| {
        sorted_keys(&json!({
            "type": "sync_done",
            "action": value.get("action").cloned().unwrap_or(Value::Null),
            "commit": value.get("commit").cloned().unwrap_or(Value::Null),
        }))
        .to_string()
    });
    SyncRun {
        outcome: SyncOutcome::Ok,
        conflict_line: None,
        warning: None,
        done_line,
    }
}
