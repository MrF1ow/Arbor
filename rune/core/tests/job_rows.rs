//! The job rows and event lines in a library's database: what is written, what the Jobs list reads
//! back, and which rows an app that closed left behind. Every test makes its library in the
//! scratch folder.

mod common;

use std::path::Path;
use std::sync::Arc;

use arbor_core::db::with_connection;
use arbor_core::events::JobStatus;
use arbor_core::job_rows::{
    prefer_skill_failure, resolve_terminal_status, scope_from_plan, skill_failure_summary, JobRows,
    JobSummary, RowStatus, Spared,
};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::{ApiError, ErrorKind, LogWriter};
use common::write_lock::WriteLock;
use common::{capture_log, fixed_clock, library_in, Scratch};

fn rows() -> (JobRows, Arc<LogWriter>) {
    let (log, _lines) = capture_log();
    (JobRows::new(log.clone(), fixed_clock()), log)
}

const PLAN: &str = r#"{"selections":[]}"#;

fn job_by_id(rows: &JobRows, root: &Path, id: &str) -> JobSummary {
    rows.list(root, 50)
        .unwrap()
        .into_iter()
        .find(|job| job.id == id)
        .unwrap()
}

/// Sets when a row began, so that it looks like one an earlier process left.
fn began_at(log: &LogWriter, root: &Path, id: &str, started_at: &str) {
    with_connection(root, log, |conn| {
        conn.execute(
            "UPDATE jobs SET started_at = ?1 WHERE id = ?2",
            [started_at, id],
        )
        .map_err(|e| arbor_core::ApiError::io(e.to_string()))
    })
    .unwrap();
}

/// A job row as left behind by an app that closed: `running`, started at `started_at`.
fn stale_job(
    rows: &JobRows,
    log: &LogWriter,
    root: &Path,
    started_at: &str,
    events: &[&str],
) -> String {
    let id = rows
        .create(root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    began_at(log, root, id.as_str(), started_at);
    for line in events {
        rows.append_event(root, id.as_str(), line).unwrap();
    }
    id.0
}

/// A job row waiting in the queue, as left behind by an app that closed.
fn stale_queued_job(rows: &JobRows, log: &LogWriter, root: &Path, started_at: &str) -> String {
    let id = rows
        .create(root, JobTrigger::Manual, "m", PLAN, RowStatus::Queued)
        .unwrap();
    began_at(log, root, id.as_str(), started_at);
    id.0
}

fn reconcile(rows: &JobRows, root: &Path, running: &[String], queued: &[String], at: i64) -> usize {
    rows.reconcile(
        root,
        &Spared {
            running,
            queued,
            app_started_at: at,
        },
    )
    .unwrap()
}

const CLOSED: &str = "Arbor closed before this job finished";
const NOT_STARTED: &str = "Not started: Arbor was closed";

/// The places a link out of the library can stand for the database: `.arbor` itself, the file, and
/// each file SQLite keeps beside it.
const DATABASE_PLACES: [&str; 5] = [
    ".arbor",
    ".arbor/arbor.db",
    ".arbor/arbor.db-wal",
    ".arbor/arbor.db-shm",
    ".arbor/arbor.db-journal",
];

#[test]
fn a_job_row_method_on_a_library_whose_database_is_a_link_out_fails_as_invalid_path_and_writes_nothing_there(
) {
    for at in DATABASE_PLACES {
        let scratch = Scratch::new();
        let root = library_in(&scratch, "linked");
        let outside = common::link_out(&scratch, &root, at);
        let before = common::tree_of(&outside);
        let (rows, _log) = rows();
        let refused = |what: &str, error: ApiError| {
            assert_eq!(error.kind, ErrorKind::Invalid, "{at}: {what}: {error}");
            assert_eq!(error.message, "Invalid path", "{at}: {what}");
        };
        refused(
            "create",
            rows.create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
                .unwrap_err(),
        );
        refused("list", rows.list(&root, 10).unwrap_err());
        refused(
            "append_event",
            rows.append_event(&root, "job", r#"{"type":"run_started"}"#)
                .unwrap_err(),
        );
        refused("events", rows.events(&root, "job").unwrap_err());
        assert_eq!(
            common::tree_of(&outside),
            before,
            "{at}: a job row method wrote outside the library"
        );
    }
}

#[test]
fn create_list_and_finish_job() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lifecycle");
    let (rows, _log) = rows();
    let id = rows
        .create(
            &root,
            JobTrigger::Manual,
            "gpt-5.6-sol",
            PLAN,
            RowStatus::Running,
        )
        .unwrap();
    rows.append_event(&root, id.as_str(), r#"{"type":"run_started"}"#)
        .unwrap();
    rows.finish(&root, id.as_str(), JobStatus::Succeeded, 0, None)
        .unwrap();
    let jobs = rows.list(&root, 10).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, id.as_str());
    assert_eq!(jobs[0].status, "succeeded");
    let events = rows.events(&root, id.as_str()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].line, r#"{"type":"run_started"}"#);
}

#[test]
fn scope_from_plan_covers_study_update_and_legacy_rows() {
    // Study job: course and digests come straight from the plan.
    let study = r#"{"course":"Cell Biology","skill":"flashcards","force":false,"digests":["Cell Biology/digests/a.md","Cell Biology/digests/b.md"]}"#;
    let (course, digests) = scope_from_plan("study", study);
    assert_eq!(course.as_deref(), Some("Cell Biology"));
    assert_eq!(
        digests,
        Some(vec![
            "Cell Biology/digests/a.md".to_string(),
            "Cell Biology/digests/b.md".to_string()
        ])
    );

    // Study job over the whole class: no digests.
    let full = r#"{"course":"Genetics","skill":"quiz","force":true,"digests":[]}"#;
    let (course, digests) = scope_from_plan("study", full);
    assert_eq!(course.as_deref(), Some("Genetics"));
    assert_eq!(digests, None);

    // Update job inside one class: that class, with the source paths.
    let one = r#"{"selections":[{"path":"Cell Biology/week1.pdf","ranges":null},{"path":"Cell Biology/Unit 2/week2.pdf","ranges":[[1,3]]}]}"#;
    let (course, digests) = scope_from_plan("manual", one);
    assert_eq!(course.as_deref(), Some("Cell Biology"));
    assert_eq!(
        digests,
        Some(vec![
            "Cell Biology/week1.pdf".to_string(),
            "Cell Biology/Unit 2/week2.pdf".to_string()
        ])
    );

    // Update job across classes: no single class.
    let many = r#"{"selections":[{"path":"Cell Biology/a.pdf"},{"path":"Genetics/b.pdf"}]}"#;
    let (course, digests) = scope_from_plan("watch", many);
    assert_eq!(course, None);
    assert_eq!(digests.map(|d| d.len()), Some(2));

    // Legacy rows without the keys, an embed job and bad JSON give null.
    assert_eq!(
        scope_from_plan("manual", r#"{"selections":[]}"#),
        (None, None)
    );
    assert_eq!(scope_from_plan("manual", r#"{"op":"embed"}"#), (None, None));
    assert_eq!(scope_from_plan("study", "{}"), (None, None));
    assert_eq!(scope_from_plan("manual", "not json"), (None, None));
}

#[test]
fn scope_from_plan_reads_the_single_class_of_an_update_row_that_names_one() {
    let (course, digests) =
        scope_from_plan("manual", r#"{"selections":[],"courses":["Cell Biology"]}"#);
    assert_eq!(course.as_deref(), Some("Cell Biology"));
    assert_eq!(digests, None);

    let (course, _) = scope_from_plan(
        "watch",
        r#"{"selections":[{"path":"Genetics/a.pdf"}],"courses":["Genetics"]}"#,
    );
    assert_eq!(course.as_deref(), Some("Genetics"));

    let (course, _) = scope_from_plan("manual", r#"{"selections":[],"courses":["A","B"]}"#);
    assert_eq!(course, None, "a row for several classes names none");
}

#[test]
fn list_jobs_returns_scope_for_study_and_update_rows() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "scope");
    let (rows, _log) = rows();
    rows.create(
        &root,
        JobTrigger::Study,
        "m",
        r#"{"course":"Cell Biology","skill":"quiz","force":false,"digests":["Cell Biology/digests/a.md"]}"#,
        RowStatus::Running,
    )
    .unwrap();
    rows.create(
        &root,
        JobTrigger::Manual,
        "m",
        r#"{"selections":[{"path":"Genetics/a.pdf"}]}"#,
        RowStatus::Running,
    )
    .unwrap();
    rows.create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    let jobs = rows.list(&root, 10).unwrap();
    assert_eq!(jobs.len(), 3);
    let courses: Vec<Option<&str>> = jobs.iter().map(|j| j.course.as_deref()).collect();
    assert!(courses.contains(&Some("Cell Biology")));
    assert!(courses.contains(&Some("Genetics")));
    assert!(courses.contains(&None));
}

#[test]
fn resolve_terminal_status_maps_cancelled() {
    let (status, _) = resolve_terminal_status(r#"{"type":"cancelled"}"#, 0, "Codex");
    assert_eq!(status, JobStatus::Cancelled);
}

#[test]
fn resolve_terminal_status_exit_code_3_uses_provider_label() {
    let (status, summary) = resolve_terminal_status("", 3, "Grok");
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(summary.as_deref(), Some("Grok is not authenticated"));
}

#[test]
fn resolve_terminal_status_auth_failed_without_reason_uses_provider_label() {
    let (status, summary) = resolve_terminal_status(r#"{"type":"auth_failed"}"#, 0, "Claude");
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(summary.as_deref(), Some("Claude is not authenticated"));
}

#[test]
fn skill_failure_becomes_the_summary_on_nonzero_exit() {
    let event: serde_json::Value = serde_json::from_str(
        r#"{"type":"skill_failed","skill":"diagrams","message":"Codex is rate limited (HTTP 429).","kind":"rate_limited"}"#,
    )
    .unwrap();
    let failure = skill_failure_summary(&event);
    assert_eq!(
        failure.as_deref(),
        Some("Study diagrams failed: Codex is rate limited (HTTP 429).")
    );
    let resolved = resolve_terminal_status(r#"{"type":"worker_exit"}"#, 1, "Codex");
    let (status, summary) = prefer_skill_failure(resolved, 1, failure.clone());
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(summary, failure);
}

#[test]
fn skill_failure_does_not_fail_a_successful_exit_or_mask_auth() {
    let failure = Some("Study diagrams failed".to_string());
    let ok = prefer_skill_failure(resolve_terminal_status("", 0, "Codex"), 0, failure.clone());
    assert_eq!(ok, (JobStatus::Succeeded, None));
    let auth = prefer_skill_failure(resolve_terminal_status("", 3, "Grok"), 3, failure);
    assert_eq!(auth.1.as_deref(), Some("Grok is not authenticated"));
    let other: serde_json::Value = serde_json::from_str(r#"{"type":"skill_done"}"#).unwrap();
    assert_eq!(skill_failure_summary(&other), None);
}

#[test]
fn watch_trigger_persists_kind() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "watch-trigger");
    let (rows, _log) = rows();
    let id = rows
        .create(
            &root,
            JobTrigger::Watch,
            "gpt-5.6-sol",
            PLAN,
            RowStatus::Running,
        )
        .unwrap();
    let jobs = rows.list(&root, 10).unwrap();
    assert_eq!(jobs[0].id, id.as_str());
    assert_eq!(jobs[0].trigger_kind, "watch");
    assert_eq!(JobTrigger::from_arg(Some("watch")).as_str(), "watch");
    assert_eq!(JobTrigger::from_arg(None).as_str(), "manual");
}

#[test]
fn study_trigger_persists_kind() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "study-trigger");
    let (rows, _log) = rows();
    let id = rows
        .create(
            &root,
            JobTrigger::Study,
            "fake",
            r#"{"course":"Biology","skill":"flashcards","force":false}"#,
            RowStatus::Running,
        )
        .unwrap();
    let jobs = rows.list(&root, 10).unwrap();
    assert_eq!(jobs[0].id, id.as_str());
    assert_eq!(jobs[0].trigger_kind, "study");
    assert_eq!(jobs[0].skill.as_deref(), Some("flashcards"));
    assert_eq!(JobTrigger::from_arg(Some("study")), JobTrigger::Study);
}

#[test]
fn reconcile_ends_a_stale_running_job_with_a_cancelled_event_as_cancelled() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-cancelled");
    let (rows, log) = rows();
    let id = stale_job(
        &rows,
        &log,
        &root,
        "1000",
        &[
            r#"{"type":"run_started"}"#,
            r#"{"type":"cancelled","after_sources":1}"#,
            r#"{"type":"course_synthesis_started"}"#,
        ],
    );

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 1);

    let job = job_by_id(&rows, &root, &id);
    assert_eq!(job.status, "cancelled");
    assert_eq!(job.error_summary.as_deref(), Some(CLOSED));
    assert!(job.finished_at.is_some());
}

#[test]
fn reconcile_ends_a_stale_running_job_without_a_cancelled_event_as_failed() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-failed");
    let (rows, log) = rows();
    let plain = stale_job(&rows, &log, &root, "1000", &[r#"{"type":"run_started"}"#]);
    let no_events = stale_job(&rows, &log, &root, "1500", &[]);
    let mentions = stale_job(
        &rows,
        &log,
        &root,
        "1600",
        &[r#"{"type":"warning","message":"the word cancelled is only text here"}"#],
    );

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 3);

    for id in [plain, no_events, mentions] {
        let job = job_by_id(&rows, &root, &id);
        assert_eq!(job.status, "failed");
        assert_eq!(job.error_summary.as_deref(), Some(CLOSED));
        assert!(job.finished_at.is_some());
    }
}

#[test]
fn reconcile_leaves_the_active_job_and_newer_rows_and_finished_rows_alone() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-untouched");
    let (rows, log) = rows();
    let active = stale_job(&rows, &log, &root, "1000", &[r#"{"type":"run_started"}"#]);
    let newer = stale_job(&rows, &log, &root, "2000", &[]);
    let later = stale_job(&rows, &log, &root, "2500", &[]);
    let done = stale_job(&rows, &log, &root, "900", &[]);
    rows.finish(&root, &done, JobStatus::Succeeded, 0, None)
        .unwrap();

    assert_eq!(
        reconcile(&rows, &root, std::slice::from_ref(&active), &[], 2000),
        0
    );

    for id in [&active, &newer, &later] {
        let job = job_by_id(&rows, &root, id);
        assert_eq!(job.status, "running", "{id}");
        assert_eq!(job.finished_at, None);
    }
    assert_eq!(job_by_id(&rows, &root, &done).status, "succeeded");
}

#[test]
fn reconcile_runs_once_and_does_not_rewrite_a_row_it_already_ended() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-once");
    let (rows, log) = rows();
    let id = stale_job(&rows, &log, &root, "1000", &[]);

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 1);
    let first = job_by_id(&rows, &root, &id);
    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 0);

    assert_eq!(job_by_id(&rows, &root, &id).finished_at, first.finished_at);
}

#[test]
fn reconcile_library_ends_stale_rows_for_one_library_root() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-library");
    let other = library_in(&scratch, "reconcile-library-other");
    let (rows, log) = rows();
    let id = stale_job(&rows, &log, &root, "1000", &[r#"{"type":"cancelled"}"#]);
    let untouched = stale_job(&rows, &log, &other, "1000", &[]);

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 1);

    assert_eq!(job_by_id(&rows, &root, &id).status, "cancelled");
    assert_eq!(job_by_id(&rows, &other, &untouched).status, "running");
}

#[test]
fn queued_status_is_named_queued() {
    assert_eq!(RowStatus::Queued.as_str(), "queued");
}

#[test]
fn create_job_keeps_writing_running_rows_and_the_status_variant_writes_queued_ones() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "queued-rows");
    let (rows, _log) = rows();
    let running = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    let queued = rows
        .create(
            &root,
            JobTrigger::Study,
            "m",
            r#"{"course":"Biology","skill":"quiz","force":false}"#,
            RowStatus::Queued,
        )
        .unwrap();
    let direct = rows
        .create(&root, JobTrigger::Watch, "m", PLAN, RowStatus::Running)
        .unwrap();

    assert_eq!(job_by_id(&rows, &root, running.as_str()).status, "running");
    let row = job_by_id(&rows, &root, queued.as_str());
    assert_eq!(row.status, "queued");
    assert_eq!(row.trigger_kind, "study");
    assert_eq!(row.skill.as_deref(), Some("quiz"));
    assert_eq!(row.finished_at, None);
    assert_eq!(job_by_id(&rows, &root, direct.as_str()).status, "running");
}

#[test]
fn mark_started_turns_a_queued_row_running_and_resets_started_at() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "mark-started");
    let (rows, log) = rows();
    let id = stale_queued_job(&rows, &log, &root, "1000");

    assert!(rows.mark_started(&root, &id).unwrap());

    let row = job_by_id(&rows, &root, &id);
    assert_eq!(row.status, "running");
    assert!(
        row.started_at.parse::<i64>().unwrap() > 1000,
        "started_at should be reset to now, got {}",
        row.started_at
    );
}

#[test]
fn mark_started_does_not_revive_a_finished_row() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "mark-started-finished");
    let (rows, log) = rows();
    let id = stale_queued_job(&rows, &log, &root, "1000");
    rows.finish(&root, &id, JobStatus::Cancelled, 0, None)
        .unwrap();

    assert!(!rows.mark_started(&root, &id).unwrap());

    let row = job_by_id(&rows, &root, &id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.started_at, "1000");
}

#[test]
fn reconcile_ends_a_stale_queued_row_as_cancelled_with_the_not_started_summary() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-queued");
    let (rows, log) = rows();
    let id = stale_queued_job(&rows, &log, &root, "1000");

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 1);

    let row = job_by_id(&rows, &root, &id);
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.error_summary.as_deref(), Some(NOT_STARTED));
    assert!(row.finished_at.is_some());
    assert_eq!(row.exit_code, None);
}

#[test]
fn reconcile_ends_a_running_row_and_a_queued_row_each_with_its_own_summary() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-both");
    let (rows, log) = rows();
    let running = stale_job(&rows, &log, &root, "1000", &[r#"{"type":"run_started"}"#]);
    let queued = stale_queued_job(&rows, &log, &root, "1100");

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 2);

    assert_eq!(job_by_id(&rows, &root, &running).status, "failed");
    assert_eq!(
        job_by_id(&rows, &root, &running).error_summary.as_deref(),
        Some(CLOSED)
    );
    assert_eq!(job_by_id(&rows, &root, &queued).status, "cancelled");
    assert_eq!(
        job_by_id(&rows, &root, &queued).error_summary.as_deref(),
        Some(NOT_STARTED)
    );
}

#[test]
fn reconcile_live_spares_every_running_and_queued_id_the_scheduler_still_owns() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-live");
    let (rows, log) = rows();
    let running = stale_job(&rows, &log, &root, "1000", &[]);
    let queued = stale_queued_job(&rows, &log, &root, "1100");
    let gone_running = stale_job(&rows, &log, &root, "1200", &[]);
    let gone_queued = stale_queued_job(&rows, &log, &root, "1300");
    let newer_queued = stale_queued_job(&rows, &log, &root, "2500");

    let ended = reconcile(
        &rows,
        &root,
        std::slice::from_ref(&running),
        std::slice::from_ref(&queued),
        2000,
    );

    assert_eq!(ended, 2);
    assert_eq!(job_by_id(&rows, &root, &running).status, "running");
    assert_eq!(job_by_id(&rows, &root, &queued).status, "queued");
    assert_eq!(job_by_id(&rows, &root, &gone_running).status, "failed");
    assert_eq!(job_by_id(&rows, &root, &gone_queued).status, "cancelled");
    assert_eq!(job_by_id(&rows, &root, &newer_queued).status, "queued");
}

#[test]
fn reconcile_library_live_ends_stale_rows_for_one_library_root() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-library-live");
    let (rows, log) = rows();
    let queued = stale_queued_job(&rows, &log, &root, "1000");
    let kept = stale_queued_job(&rows, &log, &root, "1100");

    let ended = reconcile(&rows, &root, &[], std::slice::from_ref(&kept), 2000);

    assert_eq!(ended, 1);
    assert_eq!(job_by_id(&rows, &root, &queued).status, "cancelled");
    assert_eq!(job_by_id(&rows, &root, &kept).status, "queued");
}

#[test]
fn reconcile_library_keeps_its_signature_and_also_cancels_stale_queued_rows() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-library-queued");
    let (rows, log) = rows();
    let id = stale_queued_job(&rows, &log, &root, "1000");

    assert_eq!(reconcile(&rows, &root, &[], &[], 2000), 1);

    assert_eq!(job_by_id(&rows, &root, &id).status, "cancelled");
}

#[test]
fn embed_skill_from_manual_plan_json() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "embed-skill");
    let (rows, _log) = rows();
    let id = rows
        .create(
            &root,
            JobTrigger::Manual,
            "hashed",
            r#"{"op":"embed","force":false}"#,
            RowStatus::Running,
        )
        .unwrap();
    let jobs = rows.list(&root, 10).unwrap();
    assert_eq!(jobs[0].id, id.as_str());
    assert_eq!(jobs[0].trigger_kind, "manual");
    assert_eq!(jobs[0].skill.as_deref(), Some("embed"));
}

// --- what the port adds -----------------------------------------------------------------------

/// A row takes the end it is given by id, as in v0.6.3: which end is the job's is for the hub to
/// decide, and the row of a job that ended as "closed" in another app takes the real one.
#[test]
fn a_row_takes_the_end_written_last_and_an_unknown_row_is_no_error() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "ends-last");
    let (rows, _log) = rows();
    let id = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();

    rows.finish(&root, id.as_str(), JobStatus::Failed, 1, Some("first"))
        .unwrap();
    rows.finish(&root, id.as_str(), JobStatus::Succeeded, 0, None)
        .unwrap();

    let row = job_by_id(&rows, &root, id.as_str());
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.error_summary, None);
    assert_eq!(row.exit_code, Some(0));
    assert!(row.finished_at.is_some());
    rows.finish(&root, "no-such-job", JobStatus::Failed, 1, None)
        .unwrap();
    assert_eq!(rows.list(&root, 10).unwrap().len(), 1);
}

#[test]
fn event_lines_follow_their_row_in_order_and_a_line_for_no_row_is_refused() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "event-order");
    let (rows, _log) = rows();
    let id = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    rows.append_events(&root, id.as_str(), &["one", "two", "three"])
        .unwrap();
    rows.append_event(&root, id.as_str(), "four").unwrap();
    let lines: Vec<String> = rows
        .events(&root, id.as_str())
        .unwrap()
        .into_iter()
        .map(|row| row.line)
        .collect();
    assert_eq!(lines, ["one", "two", "three", "four"]);

    // The foreign key: no line without its row, and a batch that fails writes none of its lines.
    let error = rows
        .append_events(&root, "no-such-job", &["x"])
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.contains("FOREIGN KEY"),
        "unexpected error: {error}"
    );
    assert!(rows.events(&root, "no-such-job").unwrap().is_empty());
}

#[test]
fn a_library_folder_that_is_gone_is_not_found_and_is_not_recreated() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "gone");
    std::fs::remove_dir(&root).unwrap();
    let (rows, _log) = rows();
    let error = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert!(!root.exists());
}

#[test]
fn job_ids_differ_even_when_the_clock_stands_still() {
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..1000 {
        let id = arbor_core::job_rows::new_job_id();
        assert!(id.as_str().starts_with("job-"));
        assert!(seen.insert(id.0), "an id was made twice");
    }
}

// --- a reconcile and a database another connection holds ---------------------------------------

/// `count` rows an app that closed left `running`, all begun at 1000.
fn stale_jobs(rows: &JobRows, log: &LogWriter, root: &Path, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| stale_job(rows, log, root, "1000", &[]))
        .collect()
}

fn other_app(at: i64) -> Spared<'static> {
    Spared {
        running: &[],
        queued: &[],
        app_started_at: at,
    }
}

#[test]
fn a_reconcile_with_no_stale_row_left_does_not_ask_for_the_write_lock() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-no-lock");
    let (rows, log) = rows();
    let ours = stale_job(&rows, &log, &root, "1000", &[]);
    let newer = stale_job(&rows, &log, &root, "2500", &[]);
    let done = stale_job(&rows, &log, &root, "900", &[]);
    rows.finish(&root, &done, JobStatus::Succeeded, 0, None)
        .unwrap();
    // The Python worker's reindex holds the write lock; a Jobs refresh meanwhile must not wait.
    let lock = WriteLock::take(&scratch, &root);

    let ended = rows
        .reconcile(
            &root,
            &Spared {
                running: std::slice::from_ref(&ours),
                queued: &[],
                app_started_at: 2000,
            },
        )
        .unwrap();

    assert_eq!(ended, 0);
    lock.release();
    assert_eq!(job_by_id(&rows, &root, &ours).status, "running");
    assert_eq!(job_by_id(&rows, &root, &newer).status, "running");
}

#[test]
fn a_reconcile_whose_search_fails_is_an_error_and_not_nothing_ended() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-search-fails");
    let (rows, log) = rows();
    stale_jobs(&rows, &log, &root, 1);
    // A column the search reads is gone.
    with_connection(&root, &log, |conn| {
        conn.execute_batch("ALTER TABLE jobs RENAME COLUMN started_at TO began")
            .map_err(|e| ApiError::io(e.to_string()))
    })
    .unwrap();

    let error = rows.reconcile(&root, &other_app(2000)).unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("started_at"), "{error}");
}

#[test]
fn a_row_that_cannot_be_ended_is_logged_and_skipped_and_the_others_are_ended() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-one-refuses");
    let (log, lines) = capture_log();
    let rows = JobRows::new(log.clone(), fixed_clock());
    let ids = stale_jobs(&rows, &log, &root, 3);
    with_connection(&root, &log, |conn| {
        conn.execute_batch(&format!(
            "CREATE TRIGGER refuses BEFORE UPDATE ON jobs WHEN old.id = '{}'
             BEGIN SELECT RAISE(ABORT, 'refused here'); END;",
            ids[1]
        ))
        .map_err(|e| ApiError::io(e.to_string()))
    })
    .unwrap();

    let ended = rows.reconcile(&root, &other_app(2000)).unwrap();

    assert_eq!(ended, 2);
    assert_eq!(job_by_id(&rows, &root, &ids[0]).status, "failed");
    assert_eq!(job_by_id(&rows, &root, &ids[1]).status, "running");
    assert_eq!(job_by_id(&rows, &root, &ids[2]).status, "failed");
    let logged = lines.lines();
    assert!(
        logged.iter().any(
            |line| line.contains(&format!("could not end stale job {}", ids[1]))
                && line.contains("refused here")
        ),
        "{logged:?}"
    );
}

#[test]
fn a_reconcile_whose_commit_fails_is_an_error_and_ends_nothing() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "reconcile-commit-fails");
    let (rows, log) = rows();
    let ids = stale_jobs(&rows, &log, &root, 2);
    // Ending a row leaves an event line for no job. The key is checked when the transaction
    // commits, not when the line is written.
    with_connection(&root, &log, |conn| {
        conn.execute_batch(
            "DROP TABLE job_events;
             CREATE TABLE job_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 job_id TEXT NOT NULL REFERENCES jobs(id) DEFERRABLE INITIALLY DEFERRED,
                 line TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );
             CREATE TRIGGER orphan AFTER UPDATE ON jobs
             BEGIN INSERT INTO job_events (job_id, line, created_at) VALUES ('nowhere', 'x', '0'); END;",
        )
        .map_err(|e| ApiError::io(e.to_string()))
    })
    .unwrap();

    let error = rows.reconcile(&root, &other_app(2000)).unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("FOREIGN KEY"), "{error}");
    for id in &ids {
        assert_eq!(job_by_id(&rows, &root, id).status, "running");
    }
}

#[test]
fn a_write_that_waits_out_another_writer_says_it_was_locked_and_one_a_read_only_file_refuses_does_not(
) {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let root = library_in(&scratch, "append-why");
    let (rows, _log) = rows();
    let id = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    let lock = WriteLock::take(&scratch, &root);
    let locked = rows
        .try_append_events(&root, id.as_str(), &["a"])
        .unwrap_err();
    lock.release();
    assert!(locked.locked, "{:?}", locked.error);
    assert!(
        locked.error.message.contains("locked"),
        "{:?}",
        locked.error
    );
    // The same call is the plain one's too, with the error alone.
    rows.append_events(&root, id.as_str(), &["a"]).unwrap();

    for entry in std::fs::read_dir(root.join(".arbor")).unwrap() {
        let path = entry.unwrap().path();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    let refused = rows
        .try_append_events(&root, id.as_str(), &["b"])
        .unwrap_err();
    for entry in std::fs::read_dir(root.join(".arbor")).unwrap() {
        let path = entry.unwrap().path();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert!(!refused.locked, "{:?}", refused.error);
    assert!(
        refused.error.message.contains("readonly"),
        "{:?}",
        refused.error
    );
}

#[test]
fn a_write_whose_connection_meets_the_lock_while_it_opens_says_it_was_locked() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "append-open-locked");
    let (rows, log) = rows();
    let id = rows
        .create(&root, JobTrigger::Manual, "m", PLAN, RowStatus::Running)
        .unwrap();
    // Without WAL an exclusive lock keeps readers out too, and opening a connection reads.
    let failure = with_connection(&root, &log, |conn| {
        conn.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")
            .map_err(|e| ApiError::io(e.to_string()))?;
        Ok(rows.try_append_events(&root, id.as_str(), &["a"]))
    })
    .unwrap()
    .unwrap_err();

    assert!(failure.locked, "{:?}", failure.error);
    rows.append_events(&root, id.as_str(), &["a"]).unwrap();
}
