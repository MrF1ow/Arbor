//! `plan_update` and `study_plan` against the real Python worker, under a scratch `HOME` with
//! stand-ins for the provider CLIs, on a library of the scratch folder. Both answer offline: the
//! plan makes no network call, and the plan of a class is made by the worker's own `fake` provider.
//! No provider's CLI is started, which the stand-ins would show.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::jobs::*;
use arbor_core::api::study::*;
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::job_scheduler::Selection;
use arbor_core::python::PythonBridge;
use arbor_core::{Core, MemorySecretStore};
use common::real::{Home, COURSE};
use common::{assert_library_is_scratch, test_config};
use core_support::{job_ended, Events, FakeWatch};

const ME: &str = "me@x.org";

/// What the worker's `fake` provider answers for a plan.
const PLAN_TEXT: &str = "# Study plan\n\n## This week\n\n- [ ] Read the lecture\n";

/// The calls a provider's CLI got, but for the sign-in check Core makes when it starts.
fn cli_calls(home: &Home) -> Vec<String> {
    home.cli_calls()
        .into_iter()
        .filter(|call| !call.contains("login status"))
        .collect()
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

fn world() -> (Home, std::path::PathBuf, Arc<Core>) {
    let (home, root, core, _) = world_with_events(PLAN_TEXT);
    (home, root, core)
}

fn world_with_events(fake_md: &str) -> (Home, std::path::PathBuf, Arc<Core>, Arc<Events>) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    git(&library.root, &["config", "user.email", ME]);
    git(&library.root, &["config", "user.name", "T"]);
    let events = Arc::new(Events::default());
    let mut config = test_config(&home.scratch, events.clone());
    config.python = PythonBridge::for_test(&home.home)
        .without_serve()
        .with_env("ARBOR_FAKE_MD", fake_md);
    config.secrets = Arc::new(MemorySecretStore::new());
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts");
    (home, library.root.clone(), core, events)
}

#[test]
fn the_real_worker_plans_an_update_offline_with_a_source_to_digest() {
    let (home, root, core) = world();
    // A source nothing digested yet, beside the one the library's manifest knows.
    fs::write(
        root.join(COURSE).join("sources/new.docx"),
        "not a real document",
    )
    .unwrap();
    let plan = plan_update(
        &core,
        PlanUpdateArgs {
            root: root.display().to_string(),
        },
    );
    // The worker may refuse a file that is no document; what is asked is that the answer is the
    // typed plan, or the worker's own text, and that no provider was started.
    match plan {
        Ok(plan) => assert!(plan.synthesis_pending.is_empty()),
        Err(error) => assert_eq!(error.kind, arbor_core::ErrorKind::Io, "{error}"),
    }
    fs::remove_file(root.join(COURSE).join("sources/new.docx")).unwrap();
    let plan = plan_update(
        &core,
        PlanUpdateArgs {
            root: root.display().to_string(),
        },
    )
    .unwrap();
    assert!(plan.pending.is_empty(), "{plan:?}");
    assert!(cli_calls(&home).is_empty(), "{:?}", cli_calls(&home));
}

#[test]
fn the_real_worker_makes_a_plan_with_its_fake_provider_and_commits_it() {
    let (home, root, core) = world();
    let file = study_plan(
        &core,
        StudyPlanArgs {
            root: root.display().to_string(),
            course: COURSE.into(),
            provider: Some("fake".into()),
            model: "fake".into(),
            exam_date: Some("2027-02-03".into()),
        },
    )
    .unwrap();
    assert_eq!(file.path, format!("{COURSE}/study/plan.md"));
    let plan = fs::read_to_string(root.join(&file.path)).unwrap();
    assert_eq!(plan.len() as u64, file.bytes);
    assert!(plan.contains("2027-02-03"), "{plan}");
    assert!(plan.contains("- [ ] Read the lecture"), "{plan}");
    let log = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("study: course plan"),
        "{log:?}"
    );
    assert!(cli_calls(&home).is_empty(), "{:?}", cli_calls(&home));
}

/// How job `id` ended, once it has.
fn ended(events: &Events, id: &str) -> (JobStatus, String) {
    events.wait_until("the job's end", |all| job_ended(all, id));
    events
        .all()
        .into_iter()
        .find_map(|event| match event {
            CoreEvent::JobFinished {
                job,
                status,
                summary,
                ..
            } if job.as_str() == id => Some((status, summary)),
            _ => None,
        })
        .unwrap()
}

#[test]
fn the_real_worker_runs_a_study_job_with_no_model_offline_and_its_cards_are_committed() {
    // The deck the worker's fake provider answers with: one new card, from the digest of the course.
    let deck = serde_json::json!({
        "schema_version": 1,
        "course": COURSE,
        "cards": [{
            "front": "What divides?",
            "back": "Cells.",
            "tags": ["bio"],
            "source": {"digest": "digests/x.md", "heading": "Lecture"},
        }],
    })
    .to_string();
    let (home, root, core, events) = world_with_events(&deck);
    let id = start_study_job(
        &core,
        StartStudyJobArgs {
            root: root.display().to_string(),
            course: COURSE.into(),
            skill: "flashcards".into(),
            force: None,
            model: None,
            provider: None,
            digests: None,
            from_text: None,
            thorough: None,
        },
    )
    .unwrap();
    let (status, summary) = ended(&events, &id);
    assert_eq!(
        (status, summary.as_str()),
        (JobStatus::Succeeded, ""),
        "{summary}"
    );
    let lines = get_job_events(
        &core,
        GetJobEventsArgs {
            root: root.display().to_string(),
            job_id: id.clone(),
        },
    )
    .unwrap();
    assert!(
        lines.iter().any(|row| row.line.contains("worker_exit")),
        "{lines:?}"
    );
    let deck = fs::read_to_string(root.join(COURSE).join("study/flashcards.json")).unwrap();
    assert!(deck.contains("What divides?"), "{deck}");
    let log = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("study: course flashcards"),
        "{log:?}"
    );
    assert!(cli_calls(&home).is_empty(), "{:?}", cli_calls(&home));
}

#[test]
fn the_real_worker_runs_an_update_offline_and_ends_with_its_own_text_for_a_source_it_does_not_know()
{
    let (home, root, core, events) = world_with_events(PLAN_TEXT);
    let ids = start_update(
        &core,
        StartUpdateArgs {
            root: root.display().to_string(),
            model: "fake".into(),
            selections: vec![Selection {
                path: format!("{COURSE}/sources/s.txt"),
                ranges: None,
            }],
            trigger: None,
            provider: Some("fake".into()),
        },
    )
    .unwrap();
    assert_eq!(ids.len(), 1);
    let (status, summary) = ended(&events, &ids[0]);
    let lines = get_job_events(
        &core,
        GetJobEventsArgs {
            root: root.display().to_string(),
            job_id: ids[0].clone(),
        },
    )
    .unwrap();
    // The worker reads the plan the job wrote, and refuses a plain-text source with its own text;
    // the job ends failed with that text, and nothing was committed.
    assert_eq!(
        (status, summary.as_str()),
        (
            JobStatus::Failed,
            "Unknown source(s) in selection: course/sources/s.txt"
        )
    );
    let kinds: Vec<_> = lines
        .iter()
        .map(|row| {
            serde_json::from_str::<serde_json::Value>(&row.line).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(kinds, ["run_started", "error", "run_done", "worker_exit"]);
    assert!(cli_calls(&home).is_empty(), "{:?}", cli_calls(&home));
}
