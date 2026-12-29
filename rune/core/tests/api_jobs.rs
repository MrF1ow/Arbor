//! The jobs group of the api, and `study_plan`, through a started Core. The worker is a stand-in
//! that writes down each call's arguments and answers what the test left for it; the provider's
//! sign-in check is the stand-in's `check-auth`.
//!
//! The libraries are git repositories whose own config names the user, so that a library's user
//! and role are the ones the test says. The sign-in refresh in the background looks once at start
//! and then every hour: a test waits for that look before it counts the checks of its own.

mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::api::jobs::*;
use arbor_core::api::study::*;
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::job_args::cancel_file_path;
use arbor_core::job_scheduler::{JobKind, JobScope, JobTicket, LaunchSpec, Selection};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, ErrorKind, ProviderOverride, Settings};
use common::api_values::{UP, UP_X};
use common::library_in;
use common::standin::Fifo;
use core_support::{job_ended, make_repository, submit_update, until, Running, Setup, WAIT};
use serde_json::{json, Map};

const ME: &str = "me@x.org";

/// A worker that writes each call's arguments to `argv` (one line, a unit separator between them)
/// and answers the file `answer-<command>` when the test made one. `check-auth` answers the file
/// `auth-answer` (signed in when there is none), fails when `auth-fails` is there, and waits for
/// the pipe `go` after telling the pipe `asked` when `hold` is there. An Update's worker tells
/// `started` and waits for `go` when it is the first, tells `second` when it is not, and ends
/// cancelled when its cancel file is there by then.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
case "$1" in
  check-auth)
    if [ -e "$here/hold" ]; then printf x > 'PIPES/asked'; read -r _ < 'PIPES/go'; fi
    if [ -e "$here/auth-fails" ]; then echo "no answer" >&2; exit 3; fi
    if [ -e "$here/auth-answer" ]; then cat "$here/auth-answer"; else echo '{"authenticated":true,"reason":"","docs_url":""}'; fi
    exit 0 ;;
  update)
    cancel=""; prev=""
    for a in "$@"; do if [ "$prev" = "--cancel-file" ]; then cancel="$a"; fi; prev="$a"; done
    echo '{"type":"run_started"}'
    if mkdir "$here/first" 2>/dev/null; then
      printf x > 'PIPES/started'; read -r _ < 'PIPES/go'
    else
      printf x > 'PIPES/second'
    fi
    if [ -n "$cancel" ] && [ -e "$cancel" ]; then echo '{"type":"cancelled"}'; else echo '{"type":"run_done"}'; fi
    exit 0 ;;
esac
if [ -e "$here/fail-$1" ]; then cat "$here/fail-$1" >&2; exit 1; fi
if [ -e "$here/answer-$1" ]; then cat "$here/answer-$1"; exit 0; fi
case "$1" in
  study-plan) echo '{"path":"Bio/study/plan.md","bytes":12}' ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
esac
"#;

struct Rig {
    run: Running,
    go: Fifo,
    asked: Fifo,
    started: Fifo,
    second: Fifo,
}

fn start() -> Rig {
    start_with(|_| {})
}

/// A Core whose refresh looks once, at start, and then every hour; the look has been made when
/// this returns.
fn start_with(prepare: impl FnOnce(&mut Setup)) -> Rig {
    let mut setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let (go, asked) = (Fifo::new(&pipes, "go"), Fifo::new(&pipes, "asked"));
    let (started, second) = (Fifo::new(&pipes, "started"), Fifo::new(&pipes, "second"));
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.auth_refresh = Some(Duration::from_secs(3600));
    prepare(&mut setup);
    let run = setup.start();
    run.events.wait_until("the first sign-in look", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AuthChanged { .. }))
    });
    Rig {
        run,
        go,
        asked,
        started,
        second,
    }
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// A library with the user as `role` in it (`None`: no library file; `stranger`: not a member;
/// `broken`: a file the worker refuses), a class with a digest and a deck.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some(ME));
    put(&root, "Bio/digests/a.md", "# A\n");
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{"schema_version":1,"course":"Bio","cards":[]}"#,
    );
    match role {
        None => {}
        Some("broken") => put(&root, ".arbor/library.json", "{"),
        Some(role) => {
            let members = if role == "stranger" {
                json!([{"email": "o@x.org", "role": "owner"}])
            } else {
                json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}])
            };
            put(
                &root,
                ".arbor/library.json",
                &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
            );
        }
    }
    root
}

/// Every call the worker got, as its arguments.
fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect()
}

fn calls_to(run: &Running, command: &str) -> Vec<Vec<String>> {
    argv(run)
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some(command))
        .collect()
}

fn answer(run: &Running, command: &str, body: &str) {
    fs::write(run.scratch.root.join(format!("answer-{command}")), body).unwrap();
}

fn plan_args(root: &Path) -> StudyPlanArgs {
    StudyPlanArgs {
        root: text(root),
        course: "Bio".into(),
        provider: None,
        model: "m1".into(),
        exam_date: None,
    }
}

fn override_of(root: &Path, provider: &str) -> ProviderOverride {
    ProviderOverride {
        path: text(root),
        provider_id: provider.into(),
        model_id: Some("om".into()),
        extra: Map::new(),
    }
}

// --- plan_update ------------------------------------------------------------------------------

const PLAN: &str = r#"{"synthesis_pending":["Chem"],"pending":[{"path":"Bio/a.pdf","course":"Bio","source_type":"pdf","page_count":12,"suggested_ranges":[[1,12]],"alignment_status":"changed","previously_digested":true,"content_status":"different","shifted":false,"rebuild":false,"replace_pending":false,"lecture_count":1,"later":"kept"},{"path":"Bio/b.docx","course":"Bio","source_type":"docx","page_count":3,"suggested_ranges":[],"alignment_status":"ambiguous","previously_digested":false,"content_status":null,"shifted":false,"rebuild":false,"replace_pending":false,"lecture_count":0}],"newer":1}"#;

#[test]
fn plan_update_gives_the_whole_plan_typed_to_the_owner_a_viewer_a_stranger_and_a_library_nobody_can_read(
) {
    for role in [
        None,
        Some("owner"),
        Some("viewer"),
        Some("stranger"),
        Some("broken"),
    ] {
        let rig = start();
        let root = library(&rig.run, role);
        answer(&rig.run, "plan-update", PLAN);
        let checks = calls_to(&rig.run, "check-auth").len();
        let plan = plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) })
            .unwrap_or_else(|error| panic!("{role:?}: {error}"));
        assert_eq!(plan.synthesis_pending, ["Chem"], "{role:?}");
        assert_eq!(plan.pending.len(), 2, "{role:?}");
        let held = &plan.pending[0];
        assert_eq!(held.path, "Bio/a.pdf");
        assert_eq!(held.content_status.as_deref(), Some("different"));
        assert_eq!(held.rebuild, Some(false));
        assert_eq!(held.suggested_ranges, [(1, 12)]);
        assert_eq!(held.extra["later"], "kept");
        assert_eq!(plan.pending[1].content_status, None);
        assert_eq!(plan.extra["newer"], 1);
        let calls = calls_to(&rig.run, "plan-update");
        assert_eq!(calls, [["plan-update", "--root", &text(&root)]], "{role:?}");
        // A read: no sign-in check, no job, nothing written.
        assert_eq!(calls_to(&rig.run, "check-auth").len(), checks, "{role:?}");
    }
}

#[test]
fn a_plan_the_worker_prints_without_its_list_is_invalid_worker_json_and_one_it_refuses_is_io() {
    let rig = start();
    let root = library(&rig.run, None);
    answer(&rig.run, "plan-update", r#"{"synthesis_pending":[]}"#);
    let error = plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.starts_with("invalid worker json"), "{error}");
    fs::remove_file(rig.run.scratch.root.join("answer-plan-update")).unwrap();
    fs::write(
        rig.run.scratch.root.join("fail-plan-update"),
        "Invalid library.json",
    )
    .unwrap();
    let error = plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("Invalid library.json"), "{error}");
}

// --- list_jobs and get_job_events ----------------------------------------------------------------

fn row(run: &Running, root: &Path, status: arbor_core::job_rows::RowStatus) -> String {
    run.core
        .runner()
        .hub()
        .rows()
        .create(root, JobTrigger::Manual, "m", "{}", status)
        .unwrap()
        .0
}

#[test]
fn list_jobs_gives_twenty_rows_newest_first_unless_a_limit_is_given() {
    let rig = start();
    let root = library(&rig.run, None);
    let rows = rig.run.core.runner().hub().rows();
    let mut ids = Vec::new();
    for at in 0..22 {
        let id = row(&rig.run, &root, arbor_core::job_rows::RowStatus::Succeeded);
        // `started_at` is in seconds: spread the rows so that their order is the one asked for.
        let conn = rusqlite::Connection::open(root.join(".arbor/arbor.db")).unwrap();
        conn.execute(
            "UPDATE jobs SET started_at = ?1 WHERE id = ?2",
            rusqlite::params![format!("{}", 1000 + at), id],
        )
        .unwrap();
        ids.push(id);
    }
    let _ = rows;
    let args = |limit| ListJobsArgs {
        root: text(&root),
        limit,
    };
    let all = list_jobs(&rig.run.core, args(None)).unwrap();
    assert_eq!(all.len(), 20);
    assert_eq!(all[0].id, ids[21]);
    assert_eq!(all[19].id, ids[2]);
    let few = list_jobs(&rig.run.core, args(Some(3))).unwrap();
    assert_eq!(
        few.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        [ids[21].clone(), ids[20].clone(), ids[19].clone()]
    );
    assert_eq!(list_jobs(&rig.run.core, args(Some(100))).unwrap().len(), 22);
}

#[test]
fn list_jobs_ends_the_rows_a_closed_app_left_before_it_lists_and_a_failure_of_that_is_a_log_line() {
    let rig = start();
    let root = library(&rig.run, None);
    // A row from before this run began: its app is gone.
    let stale = row(&rig.run, &root, arbor_core::job_rows::RowStatus::Running);
    let conn = rusqlite::Connection::open(root.join(".arbor/arbor.db")).unwrap();
    conn.execute("UPDATE jobs SET started_at = '1' WHERE id = ?1", [&stale])
        .unwrap();
    let args = ListJobsArgs {
        root: text(&root),
        limit: None,
    };
    let rows = list_jobs(&rig.run.core, args.clone()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "failed");
    assert_eq!(
        rows[0].error_summary.as_deref(),
        Some("Arbor closed before this job finished")
    );

    // Another connection holds the write lock: ending the next stale row fails, which is a line in
    // the log, and the rows are listed all the same.
    let again = row(&rig.run, &root, arbor_core::job_rows::RowStatus::Running);
    conn.execute("UPDATE jobs SET started_at = '1' WHERE id = ?1", [&again])
        .unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let rows = list_jobs(&rig.run.core, args).unwrap();
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rig.run.log().contains("could not end stale jobs"),
        "{}",
        rig.run.log()
    );
}

#[test]
fn get_job_events_gives_a_jobs_lines_oldest_first_and_none_for_a_job_the_library_does_not_know() {
    let rig = start();
    let root = library(&rig.run, None);
    let id = row(&rig.run, &root, arbor_core::job_rows::RowStatus::Succeeded);
    let rows = rig.run.core.runner().hub().rows();
    for line in ["one", "two", "three"] {
        rows.append_event(&root, &id, line).unwrap();
    }
    let events = |job: &str| {
        get_job_events(
            &rig.run.core,
            GetJobEventsArgs {
                root: text(&root),
                job_id: job.into(),
            },
        )
    };
    let lines: Vec<_> = events(&id).unwrap().into_iter().map(|e| e.line).collect();
    assert_eq!(lines, ["one", "two", "three"]);
    assert_eq!(events("job-0").unwrap(), []);
    for bad in ["", UP_X, "a/b", UP] {
        assert_eq!(events(bad).unwrap_err().kind, ErrorKind::Invalid, "{bad:?}");
    }
}

// --- cancel --------------------------------------------------------------------------------------

fn finished(run: &Running, id: &str) -> JobStatus {
    run.events
        .wait_until("the job's end", |events| job_ended(events, id));
    run.events
        .all()
        .into_iter()
        .find_map(|event| match event {
            CoreEvent::JobFinished { job, status, .. } if job.as_str() == id => Some(status),
            _ => None,
        })
        .unwrap()
}

fn row_status(run: &Running, root: &Path, id: &str) -> String {
    list_jobs(
        &run.core,
        ListJobsArgs {
            root: text(root),
            limit: None,
        },
    )
    .unwrap()
    .into_iter()
    .find(|row| row.id == id)
    .map(|row| row.status)
    .unwrap()
}

/// A job that takes the whole library, queued behind what runs there.
fn submit_library_wide(run: &Running, root: &Path, at: u128) -> String {
    let root_text = text(root);
    let id = run
        .core
        .runner()
        .hub()
        .rows()
        .create(
            root,
            JobTrigger::Manual,
            "m",
            &json!({"selections": [], "courses": ["Bio"]}).to_string(),
            arbor_core::job_rows::RowStatus::Queued,
        )
        .unwrap()
        .0;
    let ticket = JobTicket {
        id: id.clone(),
        scope: JobScope::Library {
            root: root_text.clone(),
        },
        selected_at: at,
        kind: JobKind::Update,
        trigger: JobTrigger::Manual,
    };
    let spec = LaunchSpec::Update {
        root: root_text,
        model: "m".into(),
        provider: "claude".into(),
        selections: vec![Selection {
            path: "Bio/a.pdf".into(),
            ranges: None,
        }],
        courses: vec!["Bio".into()],
        trigger: JobTrigger::Manual,
    };
    run.core.runner().submit(ticket, spec, "Bio");
    id
}

#[test]
fn cancelling_a_waiting_job_ends_it_and_starts_the_job_that_waited_behind_it() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let first = submit_update(core, &root, "Bio", 1);
    rig.started.wait(WAIT);
    // A job of the whole library waits for the class that runs, and a later job of another class
    // waits behind it.
    let blocker = submit_library_wide(&rig.run, &root, 2);
    let behind = submit_update(core, &root, "Chem", 3);
    assert_eq!(row_status(&rig.run, &root, &behind), "queued");
    cancel_job(
        core,
        CancelJobArgs {
            job_id: blocker.clone(),
        },
    )
    .unwrap();
    assert_eq!(finished(&rig.run, &blocker), JobStatus::Cancelled);
    rig.second.wait(WAIT);
    assert_eq!(finished(&rig.run, &behind), JobStatus::Succeeded);
    assert_eq!(row_status(&rig.run, &root, &blocker), "cancelled");
    assert_eq!(row_status(&rig.run, &root, &first), "running");
    rig.go.signal(WAIT);
    finished(&rig.run, &first);
}

#[test]
fn cancelling_a_running_job_tells_its_worker_and_it_ends_cancelled_when_the_worker_does() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let id = submit_update(core, &root, "Bio", 1);
    rig.started.wait(WAIT);
    let flag = cancel_file_path(core.runner().files(), &id);
    assert!(!flag.exists());
    cancel_job(core, CancelJobArgs { job_id: id.clone() }).unwrap();
    assert!(flag.exists(), "the worker was told");
    assert_eq!(row_status(&rig.run, &root, &id), "running");
    rig.go.signal(WAIT);
    assert_eq!(finished(&rig.run, &id), JobStatus::Cancelled);
    assert_eq!(row_status(&rig.run, &root, &id), "cancelled");
    assert!(!flag.exists(), "its file is removed with it");
}

#[test]
fn cancelling_a_job_that_is_unknown_or_has_ended_is_ok_and_leaves_it_as_it_was() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let id = submit_update(core, &root, "Bio", 1);
    rig.started.wait(WAIT);
    rig.go.signal(WAIT);
    assert_eq!(finished(&rig.run, &id), JobStatus::Succeeded);
    let shown = rig.run.events.all().len();
    for job in [id.as_str(), "job-0", "", UP_X] {
        cancel_job(core, CancelJobArgs { job_id: job.into() }).unwrap();
    }
    cancel_all_jobs(core).unwrap();
    assert_eq!(row_status(&rig.run, &root, &id), "succeeded");
    assert_eq!(rig.run.events.all().len(), shown);
    assert!(!cancel_file_path(core.runner().files(), &id).exists());
}

#[test]
fn cancelling_all_ends_the_waiting_jobs_and_tells_the_running_one() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let running = submit_update(core, &root, "Bio", 1);
    rig.started.wait(WAIT);
    let blocker = submit_library_wide(&rig.run, &root, 2);
    let behind = submit_update(core, &root, "Chem", 3);
    cancel_all_jobs(core).unwrap();
    assert_eq!(finished(&rig.run, &blocker), JobStatus::Cancelled);
    assert_eq!(finished(&rig.run, &behind), JobStatus::Cancelled);
    assert!(cancel_file_path(core.runner().files(), &running).exists());
    rig.go.signal(WAIT);
    assert_eq!(finished(&rig.run, &running), JobStatus::Cancelled);
    // Nothing waited was started: only the first worker ever ran.
    assert_eq!(calls_to(&rig.run, "update").len(), 1);
}

#[test]
fn the_cancels_and_the_two_reads_work_while_arbor_quits_and_plan_update_is_refused() {
    let rig = start_with(|setup| setup.quit_grace = Some(Duration::from_secs(3600)));
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let id = submit_update(core, &root, "Bio", 1);
    rig.started.wait(WAIT);
    let finish = {
        let core = core.clone();
        std::thread::spawn(move || core.begin_quit())
    };
    until(WAIT, || core.is_quitting());
    cancel_job(core, CancelJobArgs { job_id: id.clone() }).unwrap();
    cancel_all_jobs(core).unwrap();
    assert!(list_jobs(
        core,
        ListJobsArgs {
            root: text(&root),
            limit: None
        }
    )
    .is_ok());
    let error = plan_update(core, PlanUpdateArgs { root: text(&root) }).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Busy, "Arbor is quitting.")
    );
    let error = study_plan(core, plan_args(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    rig.go.signal(WAIT);
    finish.join().unwrap();
}

#[test]
fn listing_the_jobs_holds_a_library_whose_sync_stopped_on_a_conflict() {
    let rig = start();
    let root = library(&rig.run, None);
    put(&root, ".arbor/sync-conflict.json", "{}");
    let key = text(&root);
    let held = || {
        rig.run
            .core
            .runner()
            .hub()
            .read(|hub| hub.is_conflicted(&key))
    };
    assert!(!held());
    list_jobs(
        &rig.run.core,
        ListJobsArgs {
            root: key.clone(),
            limit: None,
        },
    )
    .unwrap();
    assert!(held());
}

// --- study_plan: what is asked of the worker -------------------------------------------------------

#[test]
fn study_plan_asks_the_worker_with_the_class_the_provider_the_model_and_the_date_and_gives_where_the_plan_is(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let mut args = plan_args(&root);
    args.provider = Some(" grok ".into());
    args.exam_date = Some(" 2027-02-03 ".into());
    let file = study_plan(&rig.run.core, args).unwrap();
    assert_eq!((file.path.as_str(), file.bytes), ("Bio/study/plan.md", 12));
    assert_eq!(
        calls_to(&rig.run, "study-plan"),
        [[
            "study-plan",
            "--root",
            &text(&root),
            "--course",
            "Bio",
            "--provider",
            "grok",
            "--model",
            "m1",
            "--exam-date",
            "2027-02-03"
        ]]
    );
    // The provider that was named was checked, and no other.
    let checked: Vec<_> = calls_to(&rig.run, "check-auth")
        .into_iter()
        .map(|call| call.join(" "))
        .collect();
    assert!(
        checked.contains(&"check-auth --provider grok".to_string()),
        "{checked:?}"
    );

    // No date: none is passed.
    let rig = start();
    let root = library(&rig.run, None);
    answer(
        &rig.run,
        "study-plan",
        r#"{"path":"Bio/study/plan.md","bytes":3,"more":true}"#,
    );
    let file = study_plan(&rig.run.core, plan_args(&root)).unwrap();
    assert_eq!(file.extra["more"], true);
    assert!(!calls_to(&rig.run, "study-plan")[0].contains(&"--exam-date".to_string()));
}

#[test]
fn study_plan_refuses_what_v063_refused_before_the_worker_or_the_sign_in_was_asked() {
    let rig = start();
    let root = library(&rig.run, None);
    let checks = calls_to(&rig.run, "check-auth").len();
    let with = |change: &dyn Fn(&mut StudyPlanArgs)| {
        let mut args = plan_args(&root);
        change(&mut args);
        study_plan(&rig.run.core, args).unwrap_err()
    };
    let cases: Vec<(ApiError, &str)> = vec![
        (with(&|a| a.model = "  ".into()), "model is required"),
        (
            with(&|a| a.exam_date = Some("2027-2-3".into())),
            "exam date must be YYYY-MM-DD",
        ),
        (
            with(&|a| a.exam_date = Some("2027/02/03".into())),
            "exam date must be YYYY-MM-DD",
        ),
        (
            with(&|a| a.exam_date = Some("2027-02/03".into())),
            "exam date must be YYYY-MM-DD",
        ),
        (
            with(&|a| a.exam_date = Some("2027-02-033".into())),
            "exam date must be YYYY-MM-DD",
        ),
        (
            with(&|a| a.exam_date = Some("٢٠٢٧-٠٢-٠٣".into())),
            "exam date must be YYYY-MM-DD",
        ),
        (
            with(&|a| a.provider = Some("mystery".into())),
            "Unknown provider: mystery",
        ),
        (with(&|a| a.course = UP_X.into()), "Invalid course name"),
    ];
    for (error, text) in cases {
        assert_eq!(error.kind, ErrorKind::Invalid, "{text}: {error}");
        assert!(error.message.contains(text), "{text}: {error}");
    }
    let mut args = plan_args(&root);
    args.root = "relative".into();
    assert_eq!(
        study_plan(&rig.run.core, args).unwrap_err().kind,
        ErrorKind::Invalid
    );
    let mut args = plan_args(&root);
    args.root = text(&root.join("nowhere"));
    assert_eq!(
        study_plan(&rig.run.core, args).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert!(calls_to(&rig.run, "study-plan").is_empty());
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks);
}

// --- study_plan: the choice of provider --------------------------------------------------------

/// The provider `study_plan` was asked of the worker with, when it was given none.
fn planned_with(rig: &Rig, root: &Path) -> String {
    study_plan(&rig.run.core, plan_args(root)).unwrap();
    let call = calls_to(&rig.run, "study-plan").pop().unwrap();
    let at = call.iter().position(|part| part == "--provider").unwrap();
    call[at + 1].clone()
}

#[test]
fn with_no_provider_a_study_plan_runs_with_the_override_then_the_librarys_provider_then_the_settings_not_codex(
) {
    // The settings' own provider (and not codex).
    let rig = start_with(|setup| {
        let settings = setup.settings.get_or_insert_with(Settings::default);
        settings.provider_id = "grok".into();
    });
    let root = library(&rig.run, None);
    assert_eq!(planned_with(&rig, &root), "grok");
    let checked = |rig: &Rig, provider: &str| {
        calls_to(&rig.run, "check-auth")
            .iter()
            .any(|call| call.join(" ") == format!("check-auth --provider {provider}"))
    };
    assert!(checked(&rig, "grok"));

    // The library's own, once the library names one (the user owns it).
    put(
        &root,
        ".arbor/library.json",
        &json!({"name":"S","created_by":ME,"members":[{"email":ME,"role":"owner"}],"provider":{"id":"ollama","model":"llama"}}).to_string(),
    );
    assert_eq!(planned_with(&rig, &root), "ollama");
    assert!(checked(&rig, "ollama"));

    // The settings' override for the library wins over both.
    core_support::edit(&rig.run.core, |settings| {
        settings
            .provider_overrides
            .push(override_of(&root, "claude"))
    })
    .unwrap();
    assert_eq!(planned_with(&rig, &root), "claude");
    assert!(checked(&rig, "claude"));

    // A provider the call names beats all of them.
    let mut args = plan_args(&root);
    args.provider = Some("fake".into());
    study_plan(&rig.run.core, args).unwrap();
    let call = calls_to(&rig.run, "study-plan").pop().unwrap();
    assert!(call.join(" ").contains("--provider fake"), "{call:?}");
}

#[test]
fn with_no_provider_and_nothing_chosen_a_study_plan_runs_with_the_default_of_the_settings() {
    let rig = start();
    let root = library(&rig.run, None);
    assert_eq!(planned_with(&rig, &root), "codex");
}

// --- study_plan: the sign-in check -------------------------------------------------------------

fn nothing_started(rig: &Rig, root: &Path) {
    assert!(
        calls_to(&rig.run, "study-plan").is_empty(),
        "{:?}",
        argv(&rig.run)
    );
    assert!(!root.join("Bio/study/plan.md").exists());
    assert!(!root.join(".arbor/users").exists(), "nothing was written");
}

#[test]
fn a_provider_that_is_signed_out_starts_nothing_and_fails_as_auth_with_v063s_text_and_logs_it() {
    let rig = start();
    let root = library(&rig.run, None);
    for (answer, text) in [
        (
            r#"{"authenticated":false,"reason":"not logged in","docs_url":""}"#,
            "Codex is not authenticated: not logged in",
        ),
        (
            r#"{"authenticated":false,"reason":"  ","docs_url":""}"#,
            "Codex is not authenticated",
        ),
        (r#"{"authenticated":false}"#, "Codex is not authenticated"),
        (r#"{}"#, "Codex is not authenticated"),
        (
            r#"{"authenticated":false,"reason":"Arbor worker unavailable: gone"}"#,
            "Arbor worker unavailable: gone",
        ),
    ] {
        rig.run.answer_auth(answer);
        let error = study_plan(&rig.run.core, plan_args(&root)).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Auth, text)
        );
        nothing_started(&rig, &root);
        assert!(rig.run.log().contains(text), "{}", rig.run.log());
    }
    // Once the provider is signed in the plan is made.
    rig.run.answer_auth(r#"{"authenticated":true,"reason":""}"#);
    study_plan(&rig.run.core, plan_args(&root)).unwrap();
    assert_eq!(calls_to(&rig.run, "study-plan").len(), 1);
}

#[test]
fn a_check_that_failed_starts_nothing_and_says_the_worker_is_unavailable() {
    let rig = start();
    let root = library(&rig.run, None);
    rig.run.fail_auth(true);
    let error = study_plan(&rig.run.core, plan_args(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(
        error.message.starts_with("Arbor worker unavailable: "),
        "{error}"
    );
    nothing_started(&rig, &root);
    assert!(rig.run.log().contains(&error.message), "{}", rig.run.log());

    // An answer that is not a check's at all is no sign-in either.
    rig.run.fail_auth(false);
    rig.run.answer_auth("[1]");
    let error = study_plan(&rig.run.core, plan_args(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(error.message, "Codex is not authenticated");
    nothing_started(&rig, &root);
}

#[test]
fn a_check_that_hangs_holds_the_plan_back_and_a_quit_turns_it_away_as_busy_with_nothing_started() {
    let rig = start();
    let root = library(&rig.run, None);
    fs::write(rig.run.scratch.root.join("hold"), "x").unwrap();
    let planning = {
        let (core, args) = (rig.run.core.clone(), plan_args(&root));
        std::thread::spawn(move || study_plan(&core, args))
    };
    rig.asked.wait(WAIT);
    assert!(!planning.is_finished());
    nothing_started(&rig, &root);
    rig.run.core.begin_quit();
    let error = planning.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy, "{error}");
    nothing_started(&rig, &root);
}

// --- study_plan: who may ask ---------------------------------------------------------------------

#[test]
fn a_viewer_a_stranger_and_a_user_whose_role_cannot_be_found_out_are_refused_a_plan_before_anything_is_asked(
) {
    for role in ["viewer", "stranger", "broken"] {
        let rig = start();
        let root = library(&rig.run, Some(role));
        let checks = calls_to(&rig.run, "check-auth").len();
        let error = study_plan(&rig.run.core, plan_args(&root)).unwrap_err();
        if role == "broken" {
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Io, "Invalid library.json")
            );
        } else {
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Invalid, VIEWER_WRITE_DENIED),
                "{role}"
            );
        }
        assert!(calls_to(&rig.run, "study-plan").is_empty(), "{role}");
        assert_eq!(
            calls_to(&rig.run, "check-auth").len(),
            checks,
            "{role}: no sign-in was asked"
        );
        assert!(!root.join("Bio/study/plan.md").exists());
    }
    // An owner and an editor, and a library that is not shared, may.
    for role in [Some("owner"), Some("editor"), None] {
        let rig = start();
        let root = library(&rig.run, role);
        study_plan(&rig.run.core, plan_args(&root)).unwrap_or_else(|e| panic!("{role:?}: {e}"));
    }
}

// --- links ---------------------------------------------------------------------------------------

/// What outside the library holds, so that a link has something to lead to.
fn outside(run: &Running) -> PathBuf {
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(outside.join("folder")).unwrap();
    fs::write(outside.join("file"), "OUTSIDE").unwrap();
    outside
}

fn link_to(root: &Path, at: &str, target: &Path) {
    let path = root.join(at);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    symlink(target, path).unwrap();
}

fn tree(path: &Path) -> Vec<String> {
    let mut found = Vec::new();
    fn walk(path: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            let at = entry.path();
            found.push(format!("{} {:?}", at.display(), fs::read(&at).ok()));
            if at.is_dir() {
                walk(&at, found);
            }
        }
    }
    walk(path, &mut found);
    found.sort();
    found
}

/// Where the worker reads or writes for `plan-update`, each a file the library keeps that a link
/// can lead out of it. (A folder at the end of the link leads to a folder, a file to a file.)
const PLAN_UPDATE_PLACES: [(&str, bool); 10] = [
    ("Bio", true),
    ("Bio/arbor-course.json", false),
    ("Bio/digests", true),
    ("Bio/digests/a.md", false),
    ("Bio/lecture.pdf", false),
    ("Bio/week 1/slides.PPTX", false),
    ("Bio/week 1/notes.docx", false),
    (".arbor/settings.json", false),
    (".arbor/users/me@x.org/local/source-flags.json", false),
    (".arbor/users/me@x.org/local/source-moves.json", false),
];

/// What `study-plan` (making a plan) reads or writes.
const STUDY_PLAN_PLACES: [(&str, bool); 12] = [
    ("Bio", true),
    ("Bio/digests", true),
    ("Bio/study", true),
    ("Bio/study/flashcards.json", false),
    ("Bio/study/quiz.json", false),
    ("Bio/study/plan.md", false),
    (".arbor", true),
    (".arbor/courses.json", false),
    (".arbor/settings.json", false),
    (".arbor/users/me@x.org/Bio/progress.json", false),
    (".arbor/users/me@x.org/local/machine.json", false),
    (".arbor/users/me@x.org/Bio/plan_state", true),
];

fn leaves_nothing_out(
    places: &[(&str, bool)],
    call: impl Fn(&Rig, &Path) -> Result<(), ApiError>,
    command: &str,
) {
    for &(at, folder) in places {
        let rig = start();
        let root = library(&rig.run, None);
        let outside = outside(&rig.run);
        link_to(
            &root,
            at,
            &if folder {
                outside.join("folder")
            } else {
                outside.join("file")
            },
        );
        let before = tree(&outside);
        let error = call(&rig, &root).expect_err(&format!("{at} was not refused"));
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{at}"
        );
        assert!(
            calls_to(&rig.run, command).is_empty(),
            "{at}: the worker was asked"
        );
        assert_eq!(tree(&outside), before, "{at}: the outside changed");
    }
}

#[test]
fn a_link_out_of_the_library_at_a_place_plan_update_reads_is_invalid_path_and_the_worker_is_not_asked(
) {
    leaves_nothing_out(
        &PLAN_UPDATE_PLACES,
        |rig, root| plan_update(&rig.run.core, PlanUpdateArgs { root: text(root) }).map(drop),
        "plan-update",
    );
}

#[test]
fn a_link_out_of_the_library_at_a_place_study_plan_reads_or_writes_is_invalid_path_and_nothing_is_asked(
) {
    leaves_nothing_out(
        &STUDY_PLAN_PLACES,
        |rig, root| study_plan(&rig.run.core, plan_args(root)).map(drop),
        "study-plan",
    );
    // With a date to store, the files `course-meta` writes are looked at too.
    let rig = start();
    let root = library(&rig.run, None);
    let outside = outside(&rig.run);
    link_to(&root, ".arbor/.courses.json.tmp", &outside.join("file"));
    let mut args = plan_args(&root);
    args.exam_date = Some("2027-02-03".into());
    let error = study_plan(&rig.run.core, args).unwrap_err();
    assert_eq!(error.message, "Invalid path");
    assert!(calls_to(&rig.run, "study-plan").is_empty());
    // Without one it is not looked at: the worker writes no such file then.
    study_plan(&rig.run.core, plan_args(&root)).unwrap();
}

#[test]
fn a_link_the_worker_does_not_follow_is_not_refused_and_a_library_with_no_link_is_never_refused() {
    let rig = start();
    let root = library(&rig.run, None);
    let outside = outside(&rig.run);
    // A source in a folder the worker passes over, and a file that is no source at all.
    link_to(&root, "Bio/study/slides.pdf", &outside.join("file"));
    link_to(&root, "Bio/digests/parts/big.pdf", &outside.join("file"));
    link_to(&root, "Bio/notes.txt", &outside.join("file"));
    link_to(&root, "Bio/folder.pdf", &outside.join("folder"));
    link_to(&root, "Bio/sub", &outside.join("folder"));
    plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap();
    // A link that stays inside the library is fine.
    put(&root, "Bio/real.pdf", "x");
    link_to(&root, "Bio/alias.pdf", &root.join("Bio/real.pdf"));
    plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap();
}

#[test]
fn what_a_json_file_a_person_edits_holds_is_read_as_python_reads_it_when_core_looks_for_the_moves()
{
    // A journal Python reads (`NaN` in it) that names a class: the check follows its records.
    let rig = start();
    let root = library(&rig.run, Some("owner"));
    let outside = outside(&rig.run);
    put(
        &root,
        ".arbor/users/me@x.org/local/source-moves.json",
        r#"{"moves":[{"course":"Bio","old":"Bio/a.pdf","new":"Bio/b.pdf","paths":["Bio/b.pdf"],"phase":"planned","x":NaN}]}"#,
    );
    link_to(&root, "Bio/b.pdf", &outside.join("folder"));
    plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap();
    // The record's digest is a link out: the worker's recovery would write through it.
    put(
        &root,
        ".arbor/users/me@x.org/local/source-moves.json",
        r#"{"moves":[{"course":"Bio","old":"Bio/a.pdf","new":"Bio/b.pdf","paths":[],"digest":"digests/a.md","phase":"applied","x":NaN}]}"#,
    );
    link_to(&root, "Bio/digests/a.md", &outside.join("file"));
    let error = plan_update(&rig.run.core, PlanUpdateArgs { root: text(&root) }).unwrap_err();
    assert_eq!(error.message, "Invalid path");
    assert_eq!(
        calls_to(&rig.run, "plan-update").len(),
        1,
        "only the first was asked"
    );
}

#[test]
fn a_sign_in_check_asked_for_after_the_quit_began_is_busy_and_asks_the_worker_nothing() {
    let rig = start_with(|setup| setup.quit_grace = Some(Duration::from_secs(3600)));
    let checks = calls_to(&rig.run, "check-auth").len();
    rig.run.core.begin_quit();
    let error = rig.run.core.require_sign_in("codex").unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Busy, "Arbor is quitting.")
    );
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks);
    assert!(!rig.run.log().contains("not authenticated"));
}
