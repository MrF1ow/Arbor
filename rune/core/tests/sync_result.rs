//! What the answer of a `sync` call means for the library.

mod common;

use arbor_core::job_scheduler::SyncOutcome;
use arbor_core::sync_result::{classify_sync_result, reports_sync_conflict};
use serde_json::{json, Value};

#[test]
fn classify_sync_result_forwards_sync_done_only_when_a_clean_sync_changed_head() {
    let pulled = classify_sync_result(Ok(json!({
        "ok": true, "action": "integrated", "commit": "55f96fc", "head_changed": true
    })));
    assert_eq!(pulled.outcome, SyncOutcome::Ok);
    let line: Value = serde_json::from_str(
        pulled
            .done_line
            .as_deref()
            .expect("a pull must reload the library"),
    )
    .unwrap();
    assert_eq!(line["type"], "sync_done");
    assert_eq!(line["action"], "integrated");
    assert_eq!(line["commit"], "55f96fc");

    let pushed = classify_sync_result(Ok(json!({
        "ok": true, "action": "pushed", "commit": "6d6660d", "head_changed": false
    })));
    assert!(pushed.done_line.is_none());
    let skipped = classify_sync_result(Ok(json!({
        "ok": true, "action": "skipped", "reason": "off"
    })));
    assert!(skipped.done_line.is_none());
    let failed = classify_sync_result(Err("boom".to_string()));
    assert!(failed.done_line.is_none());
}

#[test]
fn classify_sync_result_maps_a_clean_report_a_conflict_event_a_conflict_report_and_an_error() {
    let clean = classify_sync_result(Ok(json!({"ok": true, "action": "pushed"})));
    assert_eq!(clean.outcome, SyncOutcome::Ok);
    assert!(clean.conflict_line.is_none() && clean.warning.is_none());

    // `sync --if-enabled` exits 2 after printing the conflict event itself.
    let event = classify_sync_result(Ok(
        json!({"type": "sync_conflict", "files": ["Bio/course.md"], "message": "m"}),
    ));
    assert_eq!(event.outcome, SyncOutcome::Conflict);
    let line: Value = serde_json::from_str(&event.conflict_line.unwrap()).unwrap();
    assert_eq!(line["type"], "sync_conflict");
    assert_eq!(line["files"][0], "Bio/course.md");

    // A plain `sync` reports the conflict as a result instead.
    let report = classify_sync_result(Ok(
        json!({"ok": false, "action": "conflict", "files": ["A.md", "B.md"]}),
    ));
    assert_eq!(report.outcome, SyncOutcome::Conflict);
    let line: Value = serde_json::from_str(&report.conflict_line.unwrap()).unwrap();
    assert_eq!(line["type"], "sync_conflict");
    assert_eq!(line["message"], "Sync conflict in: A.md, B.md");

    let failed = classify_sync_result(Err("network down".to_string()));
    assert_eq!(failed.outcome, SyncOutcome::Failed);
    assert_eq!(failed.warning.as_deref(), Some("network down"));
    assert!(failed.conflict_line.is_none());
}

#[test]
fn reports_sync_conflict_reads_the_conflict_event_and_the_conflict_report_and_nothing_else() {
    assert!(reports_sync_conflict(
        &json!({"type": "sync_conflict", "files": ["A.md"]})
    ));
    assert!(reports_sync_conflict(
        &json!({"ok": false, "action": "conflict", "files": ["A.md"]})
    ));
    assert!(!reports_sync_conflict(
        &json!({"ok": true, "action": "pushed"})
    ));
    assert!(!reports_sync_conflict(
        &json!({"ok": true, "action": "conflict"})
    ));
    assert!(!reports_sync_conflict(&json!({"id": "fc-1"})));
    assert!(!reports_sync_conflict(&json!(["conflict"])));
}

/// The lines are kept in the library's database, where v0.6.3's stand beside them.
#[test]
fn the_lines_have_their_keys_in_the_order_v063_wrote_them_in() {
    let pulled = classify_sync_result(Ok(json!({
        "ok": true, "head_changed": true, "commit": "55f96fc", "action": "integrated"
    })));
    assert_eq!(
        pulled.done_line.unwrap(),
        r#"{"action":"integrated","commit":"55f96fc","type":"sync_done"}"#
    );
    let report = classify_sync_result(Ok(
        json!({"ok": false, "action": "conflict", "files": ["B.md", "A.md"]}),
    ));
    assert_eq!(
        report.conflict_line.unwrap(),
        r#"{"files":["B.md","A.md"],"message":"Sync conflict in: B.md, A.md","type":"sync_conflict"}"#
    );
    let event = classify_sync_result(Ok(
        json!({"type": "sync_conflict", "ts": "t", "files": ["A.md"], "message": "m"}),
    ));
    assert_eq!(
        event.conflict_line.unwrap(),
        r#"{"files":["A.md"],"message":"m","ts":"t","type":"sync_conflict"}"#
    );
}
