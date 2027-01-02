//! What Core starts by itself when an Update ends: flashcards and then the quiz, with no window.
//! The worker is a stand-in that writes down each call, holds a study job or the first sign-in
//! check until the test lets it go, and fails or cancels a study job when a file says so.
//!
//! Events are ordered with pipes the stand-in writes to and reads from, and with
//! `Core::wait_follow_ups_settled`, which answers once the follow-up thread has looked at
//! everything handed to it: a test that shows something was not started waits for that, not for a
//! pause.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::api::jobs::{cancel_job, start_study_job, CancelJobArgs, StartStudyJobArgs};
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::{Core, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{list, make_repository, submit_update, switch_to, Running, Setup, WAIT};
use serde_json::json;

const ME: &str = "me@x.org";
const TOOK_TOO_LONG: &str =
    "Follow-up after a job ended took too long; later jobs go ahead without it.";
const QUIZ_NOT_STARTED: &str = "Quiz not started: the flashcards job failed.";

/// Every call is written to `calls`. A sign-in check waits at `cstarted`/`cgo` when `hold-check` is
/// there (the first one only: the file is taken away), says no when `signed-out` is there. An
/// Update waits at `ustarted`/`ugo` when `hold-update` is there and fails when `fail-update` is. A
/// study job waits at `gstarted`/`ggo-<class>` when `hold-<skill>` is there, fails when `fail-<skill>` is,
/// and ends cancelled when its cancel file is there by then. A naming call waits at
/// `nstarted`/`ngo` when `hold-names` is there (the first one only), and writes `overlap` if another
/// naming call is out beside it. When `move-names` is there it then renames `Bio/a.pdf`, and its
/// answer is what `stdout-names` holds.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth)
    if mv "$here/hold-check" "$here/held-check" 2>/dev/null; then printf x > 'PIPES/cstarted'; read -r _ < 'PIPES/cgo'; fi
    if [ -e "$here/signed-out" ]; then echo '{"authenticated":false,"reason":"out"}'; else echo '{"authenticated":true,"reason":""}'; fi ;;
  update)
    root=""; prev=""
    for a in "$@"; do
      if [ "$prev" = "--root" ]; then root="$a"; fi
      prev="$a"
    done
    echo '{"type":"run_started"}'
    if [ -e "$here/hold-update" ]; then printf x > 'PIPES/ustarted'; read -r _ < 'PIPES/ugo'; fi
    if [ -e "$here/fail-update" ]; then echo '{"type":"error","message":"boom","kind":"x","exit_code":1}'; exit 1; fi
    if [ -e "$here/vanish" ]; then mv "$root" "$root.gone"; fi
    echo '{"type":"run_done"}' ;;
  generate)
    skill=""; course=""; cancel=""; prev=""
    for a in "$@"; do
      if [ "$prev" = "--skill" ]; then skill="$a"; fi
      if [ "$prev" = "--course" ]; then course="$a"; fi
      if [ "$prev" = "--cancel-file" ]; then cancel="$a"; fi
      prev="$a"
    done
    echo '{"type":"run_started"}'
    if [ -e "$here/hold-$skill" ]; then printf x > 'PIPES/gstarted'; read -r _ < "PIPES/ggo-$course"; fi
    if [ -e "$here/fail-$skill" ]; then echo '{"type":"error","message":"boom","kind":"x","exit_code":1}'; exit 1; fi
    if [ -n "$cancel" ] && [ -e "$cancel" ]; then echo '{"type":"cancelled"}'; else echo '{"type":"run_done"}'; fi ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
  apply-auto-names)
    if ! mkdir "$here/in-names" 2>/dev/null; then echo x >> "$here/overlap"; fi
    if mv "$here/hold-names" "$here/held-names" 2>/dev/null; then printf x > 'PIPES/nstarted'; read -r _ < 'PIPES/ngo'; fi
    rmdir "$here/in-names" 2>/dev/null
    if [ -e "$here/move-names" ]; then mv "$3/Bio/a.pdf" "$3/Bio/Cells.pdf"; fi
    if [ -e "$here/stdout-names" ]; then cat "$here/stdout-names"; else echo '[]'; fi ;;
esac
"#;

struct Rig {
    run: Running,
    root: PathBuf,
    gstarted: Fifo,
    ggo: Fifo,
    cstarted: Fifo,
    cgo: Fifo,
    ustarted: Fifo,
    ugo: Fifo,
    ggo_chem: Fifo,
    nstarted: Fifo,
    ngo: Fifo,
}

/// What a test chooses about the library and the settings.
struct Choice {
    flashcards: bool,
    quiz: bool,
    model: Option<&'static str>,
    role: Option<&'static str>,
    /// The follow-up limit; long unless the test is about it.
    limit: Duration,
}

impl Default for Choice {
    fn default() -> Choice {
        Choice {
            flashcards: true,
            quiz: true,
            model: Some("m1"),
            role: None,
            limit: WAIT,
        }
    }
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A library with two classes and the user as `role` in it (none: a library nobody shares).
fn library(root: &Path, role: Option<&str>, flashcards: bool, quiz: bool) {
    make_repository(root, Some(ME));
    put(root, "Bio/digests/a.md", "# A\n");
    put(root, "Chem/digests/a.md", "# C\n");
    put(
        root,
        ".arbor/settings.json",
        &json!({"auto_generate": {"flashcards": flashcards, "quiz": quiz}}).to_string(),
    );
    if let Some(role) = role {
        let members = json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}]);
        put(
            root,
            ".arbor/library.json",
            &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        );
    }
}

fn start(choice: Choice) -> Rig {
    start_with(choice, |_| {})
}

/// A Core on a library that is the active one, whose first sign-in look has been made.
fn start_with(choice: Choice, prepare: impl FnOnce(&mut Setup)) -> Rig {
    let setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let fifos = (
        Fifo::new(&pipes, "gstarted"),
        Fifo::new(&pipes, "ggo-Bio"),
        Fifo::new(&pipes, "cstarted"),
        Fifo::new(&pipes, "cgo"),
        Fifo::new(&pipes, "ustarted"),
        Fifo::new(&pipes, "ugo"),
        Fifo::new(&pipes, "ggo-Chem"),
        Fifo::new(&pipes, "nstarted"),
        Fifo::new(&pipes, "ngo"),
    );
    let (mut setup, root) = setup.with_library("lib", true);
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.timings = Some(Timings {
        follow_up_limit: choice.limit,
        ..Timings::fast()
    });
    {
        let settings = setup.settings.as_mut().unwrap();
        settings.provider_id = "claude".into();
        settings.model_id = choice.model.map(str::to_string);
    }
    library(&root, choice.role, choice.flashcards, choice.quiz);
    prepare(&mut setup);
    let run = setup.start();
    run.events.wait_until("the first sign-in look", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AuthChanged { .. }))
    });
    Rig {
        run,
        root,
        gstarted: fifos.0,
        ggo: fifos.1,
        cstarted: fifos.2,
        cgo: fifos.3,
        ustarted: fifos.4,
        ugo: fifos.5,
        ggo_chem: fifos.6,
        nstarted: fifos.7,
        ngo: fifos.8,
    }
}

impl Rig {
    fn core(&self) -> &Core {
        &self.run.core
    }

    fn mark(&self, name: &str) {
        fs::write(self.run.scratch.root.join(name), "").unwrap();
    }

    /// The skill of each study job the worker was asked to run, in order.
    fn skills(&self) -> Vec<String> {
        self.run
            .calls_to("generate")
            .iter()
            .map(|call| {
                let parts: Vec<&str> = call.split(' ').collect();
                let at = parts.iter().position(|part| *part == "--skill").unwrap();
                format!(
                    "{}:{}",
                    parts[at + 1],
                    parts[parts.iter().position(|part| *part == "--course").unwrap() + 1]
                )
            })
            .collect()
    }

    /// No study job was asked for, queued or started: the events say so as well as the worker's
    /// calls, which are written a moment after a job starts.
    fn assert_nothing_started(&self) {
        let events = self.run.events.all();
        assert_eq!(study_jobs_started(&events), Vec::<String>::new());
        assert_eq!(queued_study(&events), 0);
        assert_eq!(self.skills(), Vec::<String>::new());
    }

    /// The skills once the worker has been asked for `count` study jobs: a job's start is sent
    /// before its worker has begun.
    fn wait_skills(&self, count: usize) -> Vec<String> {
        assert!(
            core_support::until(WAIT, || self.run.calls_to("generate").len() >= count),
            "the worker was not asked for {count} study jobs: {:?}",
            self.skills()
        );
        self.skills()
    }

    fn sign_in_checks(&self) -> usize {
        self.run.calls_to("check-auth").len()
    }

    /// Waits until the follow-up thread has looked at everything handed to it.
    fn settle(&self) {
        assert!(
            self.core().wait_follow_ups_settled(WAIT),
            "the follow-up thread never caught up"
        );
    }

    /// Hands an Update of `class` to the runner and waits until it has ended.
    fn update(&self, class: &str, at: u128) -> String {
        let id = submit_update(self.core(), &self.root, class, at);
        self.run.events.wait_until("the Update to end", |events| {
            core_support::job_ended(events, &id)
        });
        id
    }

    fn lines(&self) -> Vec<(String, String)> {
        follow_up_lines(&self.run.events.all())
    }
}

fn follow_up_lines(events: &[CoreEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::FollowUpLog {
                course, message, ..
            } => Some((course.clone(), message.clone())),
            _ => None,
        })
        .collect()
}

/// The ids of the study jobs that started, in order.
fn study_jobs_started(events: &[CoreEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::JobStarted(start) if start.kind == "study" => {
                Some(start.job.as_str().to_string())
            }
            _ => None,
        })
        .collect()
}

/// How many study jobs had to wait for their class.
fn queued_study(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, CoreEvent::JobQueued(start) if start.kind == "study"))
        .count()
}

fn at(events: &[CoreEvent], which: impl Fn(&CoreEvent) -> bool) -> usize {
    events
        .iter()
        .position(which)
        .expect("the event was not sent")
}

#[test]
fn flashcards_and_then_the_quiz_follow_an_update_with_no_window() {
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    // The flashcards job runs and holds; the quiz is not started beside it.
    rig.gstarted.wait(WAIT);
    rig.settle();
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    rig.ggo.signal(WAIT);
    rig.run.events.wait_until("the quiz to start", |events| {
        study_jobs_started(events).len() == 2
    });
    assert_eq!(rig.wait_skills(2), ["flashcards:Bio", "quiz:Bio"]);
    // The quiz started after the flashcards job had ended, and said nothing of the sort.
    let events = rig.run.events.all();
    let jobs = study_jobs_started(&events);
    let flashcards_ended = at(
        &events,
        |event| matches!(event, CoreEvent::JobFinished { job, status: JobStatus::Succeeded, .. } if job.as_str() == jobs[0]),
    );
    let quiz_started = at(
        &events,
        |event| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == jobs[1]),
    );
    assert!(flashcards_ended < quiz_started);
    assert_eq!(rig.lines(), vec![]);
}

#[test]
fn the_quiz_is_made_at_once_when_flashcards_is_off() {
    let rig = start(Choice {
        flashcards: false,
        ..Choice::default()
    });
    rig.update("Bio", 1);
    rig.run.events.wait_until("the quiz to start", |events| {
        study_jobs_started(events).len() == 1
    });
    rig.settle();
    assert_eq!(rig.wait_skills(1), ["quiz:Bio"]);
}

#[test]
fn neither_is_made_when_neither_is_on_or_the_update_failed_or_no_model_is_chosen() {
    // Both off.
    let rig = start(Choice {
        flashcards: false,
        quiz: false,
        ..Choice::default()
    });
    rig.update("Bio", 1);
    rig.settle();
    rig.assert_nothing_started();
    drop(rig);
    // A failed Update: nothing is started and nothing is said, as in v0.6.3.
    let rig = start(Choice::default());
    rig.mark("fail-update");
    rig.update("Bio", 1);
    rig.settle();
    rig.assert_nothing_started();
    assert_eq!(rig.lines(), vec![]);
    drop(rig);
    // No model: v0.6.3 started nothing, and said nothing.
    let rig = start(Choice {
        model: None,
        ..Choice::default()
    });
    rig.update("Bio", 1);
    rig.settle();
    rig.assert_nothing_started();
    assert_eq!(rig.sign_in_checks(), 1, "only the first look");
    assert_eq!(rig.lines(), vec![]);
}

#[test]
fn a_failed_or_cancelled_flashcards_job_starts_no_quiz_and_says_so_in_the_log_and_to_the_app() {
    // Failed.
    let rig = start(Choice::default());
    rig.mark("fail-flashcards");
    rig.update("Bio", 1);
    rig.run
        .events
        .wait_until("the line", |events| !follow_up_lines(events).is_empty());
    rig.settle();
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    assert_eq!(
        rig.lines(),
        vec![("Bio".to_string(), QUIZ_NOT_STARTED.to_string())]
    );
    assert!(rig.run.log().contains(QUIZ_NOT_STARTED));
    drop(rig);
    // Cancelled while it runs.
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    let job = study_jobs_started(&rig.run.events.all()).remove(0);
    cancel_job(
        rig.core(),
        CancelJobArgs {
            job_id: job.clone(),
        },
    )
    .unwrap();
    rig.ggo.signal(WAIT);
    rig.run
        .events
        .wait_until("the line", |events| !follow_up_lines(events).is_empty());
    rig.settle();
    let events = rig.run.events.all();
    assert!(events.iter().any(|event| matches!(
        event,
        CoreEvent::JobFinished { job: j, status: JobStatus::Cancelled, .. } if j.as_str() == job
    )));
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    assert_eq!(
        rig.lines(),
        vec![("Bio".to_string(), QUIZ_NOT_STARTED.to_string())]
    );
}

#[test]
fn a_quiz_that_waits_for_flashcards_is_forgotten_when_its_library_leaves_the_settings() {
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    let flashcards = study_jobs_started(&rig.run.events.all()).remove(0);
    // The library leaves the settings, and another is the active one, while the flashcards run: the
    // quiz that waited for them is not waited for any more.
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, false, false);
    let path = rig.root.to_string_lossy().into_owned();
    core_support::edit(rig.core(), |settings| {
        list(settings, &other, true);
        settings.knowledge_roots.retain(|entry| entry.path != path);
    })
    .unwrap();
    assert!(
        rig.core().wait_follow_ups_looked_at(WAIT),
        "the follow-up thread never caught up"
    );
    rig.mark("fail-flashcards");
    rig.ggo.signal(WAIT);
    rig.run
        .events
        .wait_until("the flashcards job to end", |events| {
            core_support::job_ended(events, &flashcards)
        });
    rig.settle();
    assert_eq!(rig.lines(), vec![], "a quiz was waited for");
    assert!(!rig.run.log().contains(QUIZ_NOT_STARTED));
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
}

fn study_args(rig: &Rig, class: &str, skill: &str) -> StartStudyJobArgs {
    StartStudyJobArgs {
        root: rig.root.to_string_lossy().into_owned(),
        course: class.into(),
        skill: skill.into(),
        force: None,
        model: Some("m1".into()),
        provider: None,
        digests: None,
        from_text: None,
        thorough: None,
    }
}

#[test]
fn flashcards_the_user_queued_are_not_started_again_and_the_quiz_waits_for_them() {
    let rig = start(Choice::default());
    rig.mark("hold-update");
    rig.mark("hold-flashcards");
    let update = submit_update(rig.core(), &rig.root, "Bio", 1);
    rig.ustarted.wait(WAIT);
    // The user's own flashcards job of the class waits behind the Update, which holds the class.
    let theirs = start_study_job(rig.core(), study_args(&rig, "Bio", "flashcards")).unwrap();
    rig.ugo.signal(WAIT);
    rig.run.events.wait_until("the Update to end", |events| {
        core_support::job_ended(events, &update)
    });
    // Their job runs as the Update ends; the follow-up of the Update finds it and starts none.
    rig.gstarted.wait(WAIT);
    rig.settle();
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    rig.ggo.signal(WAIT);
    // The quiz comes once their job has ended.
    assert_eq!(rig.wait_skills(2), ["flashcards:Bio", "quiz:Bio"]);
    rig.settle();
    let events = rig.run.events.all();
    let jobs = study_jobs_started(&events);
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0], theirs);
    let theirs_ended = at(
        &events,
        |event| matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == theirs),
    );
    let quiz_started = at(
        &events,
        |event| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == jobs[1]),
    );
    assert!(theirs_ended < quiz_started);
    assert_eq!(rig.lines(), vec![]);
}

#[test]
fn a_quiz_of_the_class_that_is_waiting_is_not_started_again() {
    let rig = start(Choice {
        flashcards: false,
        ..Choice::default()
    });
    rig.mark("hold-update");
    rig.mark("hold-flashcards");
    let update = submit_update(rig.core(), &rig.root, "Bio", 1);
    rig.ustarted.wait(WAIT);
    // The user's flashcards job and then their quiz wait behind the Update.
    start_study_job(rig.core(), study_args(&rig, "Bio", "flashcards")).unwrap();
    start_study_job(rig.core(), study_args(&rig, "Bio", "quiz")).unwrap();
    rig.ugo.signal(WAIT);
    rig.run.events.wait_until("the Update to end", |events| {
        core_support::job_ended(events, &update)
    });
    // The flashcards job runs and their quiz waits for it: the follow-up finds that quiz and
    // starts none of its own.
    rig.gstarted.wait(WAIT);
    rig.settle();
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    // Their two jobs are the only study jobs that wait or run: the follow-up made no third.
    assert_eq!(queued_study(&rig.run.events.all()), 2);
    rig.ggo.signal(WAIT);
    assert_eq!(rig.wait_skills(2), ["flashcards:Bio", "quiz:Bio"]);
    rig.run.events.wait_until("their quiz to end", |events| {
        events.iter().filter(|event| matches!(event, CoreEvent::JobFinished { operation, .. } if operation == "generate")).count() == 2
    });
    rig.settle();
    assert_eq!(rig.skills(), ["flashcards:Bio", "quiz:Bio"]);
    assert_eq!(study_jobs_started(&rig.run.events.all()).len(), 2);
    // Nothing was tried and refused for the quiz either.
    assert_eq!(rig.lines(), vec![]);
}

#[test]
fn two_classes_that_end_together_each_have_their_own_chain() {
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    let (bio, chem) = (
        submit_update(rig.core(), &rig.root, "Bio", 1),
        submit_update(rig.core(), &rig.root, "Chem", 2),
    );
    rig.run.events.wait_until("both Updates to end", |events| {
        core_support::job_ended(events, &bio) && core_support::job_ended(events, &chem)
    });
    rig.gstarted.wait_for(2, WAIT);
    rig.settle();
    let mut skills = rig.skills();
    skills.sort();
    assert_eq!(skills, ["flashcards:Bio", "flashcards:Chem"]);
    rig.ggo.signal(WAIT);
    rig.ggo_chem.signal(WAIT);
    let mut skills = rig.wait_skills(4);
    skills.sort();
    assert_eq!(
        skills,
        ["flashcards:Bio", "flashcards:Chem", "quiz:Bio", "quiz:Chem"]
    );
}

#[test]
fn an_update_of_a_library_that_is_not_the_active_one_chains_nothing() {
    let rig = start(Choice::default());
    // A second library, listed, with its own Update; the first stays the active one.
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, true, true);
    core_support::edit(rig.core(), |settings| {
        core_support::list(settings, &other, false);
    })
    .unwrap();
    let id = submit_update(rig.core(), &other, "Bio", 1);
    rig.run.events.wait_until("the Update to end", |events| {
        core_support::job_ended(events, &id)
    });
    rig.settle();
    rig.assert_nothing_started();
    assert_eq!(rig.lines(), vec![]);
    // The active library's Update does chain: the thread had looked at the other's end before.
    rig.update("Bio", 2);
    rig.run.events.wait_until("the quiz to start", |events| {
        study_jobs_started(events).len() == 2
    });
    rig.wait_skills(2);
    // After a switch the other one is the active library, and its Update chains.
    switch_to(rig.core(), &other).unwrap();
    let id = submit_update(rig.core(), &other, "Bio", 3);
    rig.run.events.wait_until("the Update to end", |events| {
        core_support::job_ended(events, &id)
    });
    rig.run
        .events
        .wait_until("the flashcards of the other library", |events| {
            study_jobs_started(events).len() >= 3
        });
    assert_eq!(rig.wait_skills(3).len(), 3);
}

#[test]
fn a_viewer_gets_no_follow_up_and_no_sign_in_check_and_the_owner_of_the_same_library_does() {
    let rig = start(Choice {
        role: Some("viewer"),
        ..Choice::default()
    });
    let checks = rig.sign_in_checks();
    rig.update("Bio", 1);
    rig.settle();
    rig.assert_nothing_started();
    assert_eq!(rig.lines(), vec![], "nothing is said to a viewer");
    assert_eq!(rig.sign_in_checks(), checks, "no check before the refusal");
    // The same library with the user as an editor: the next Update chains, and the viewer's end
    // had been looked at before it.
    library(&rig.root, Some("editor"), true, true);
    rig.update("Bio", 2);
    rig.run.events.wait_until("the quiz to start", |events| {
        study_jobs_started(events).len() == 2
    });
    assert_eq!(rig.wait_skills(2), ["flashcards:Bio", "quiz:Bio"]);
}

#[test]
fn a_provider_that_is_signed_out_starts_nothing_and_says_v063s_text_to_the_app_and_the_log() {
    let rig = start(Choice::default());
    rig.mark("signed-out");
    rig.update("Bio", 1);
    rig.run
        .events
        .wait_until("the line", |events| !follow_up_lines(events).is_empty());
    rig.settle();
    rig.assert_nothing_started();
    assert_eq!(
        rig.lines(),
        vec![(
            "Bio".to_string(),
            "Claude is not authenticated: out".to_string()
        )]
    );
    assert!(rig.run.log().contains("Claude is not authenticated: out"));
}

#[test]
fn a_follow_up_past_the_limit_is_given_up_once_the_next_event_goes_on_and_the_late_one_starts_nothing(
) {
    let rig = start(Choice {
        limit: Duration::from_millis(1500),
        ..Choice::default()
    });
    // The first sign-in check of the first follow-up hangs.
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    // The limit counts from here, with the helper held: the line comes once.
    rig.run
        .events
        .wait_until("the line", |events| !follow_up_lines(events).is_empty());
    assert_eq!(
        rig.lines(),
        vec![("Bio".to_string(), TOOK_TOO_LONG.to_string())]
    );
    // An end that comes now is handled, though the helper before it is still held.
    rig.update("Chem", 2);
    rig.run.events.wait_until("Chem's flashcards", |events| {
        study_jobs_started(events).len() == 1
    });
    // The late helper goes on, and what it was to start is not started.
    rig.cgo.signal(WAIT);
    assert!(
        core_support::until(WAIT, || rig
            .run
            .log()
            .contains("a follow-up that was given up on started nothing")),
        "the late helper never ended"
    );
    // The chain of Chem is not held up by it: the quiz follows its flashcards.
    let mut skills = rig.wait_skills(2);
    skills.sort();
    assert_eq!(skills, ["flashcards:Chem", "quiz:Chem"]);
    rig.settle();
    assert_eq!(rig.wait_skills(2).len(), 2);
    assert_eq!(
        rig.lines(),
        vec![("Bio".to_string(), TOOK_TOO_LONG.to_string())],
        "said once"
    );
}

#[test]
fn nothing_is_started_once_a_quit_has_begun_and_a_handler_that_hangs_does_not_hold_the_quit() {
    // A quit before the Update ends.
    let rig = start(Choice::default());
    rig.core().begin_quit();
    submit_update(rig.core(), &rig.root, "Bio", 1);
    rig.core().shutdown();
    assert!(!rig.core().follow_up_thread_running());
    rig.assert_nothing_started();
    assert_eq!(study_jobs_started(&rig.run.events.all()).len(), 0);
    drop(rig);
    // A quit while the handling of the Update waits for the sign-in check: the quit does not wait
    // for it, and what was to be started is not.
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    rig.core().shutdown();
    assert!(!rig.core().follow_up_thread_running());
    release(&rig.cgo);
    rig.assert_nothing_started();
    assert_eq!(study_jobs_started(&rig.run.events.all()).len(), 0);
    drop(rig);
    // A quit while the flashcards run: no quiz follows and nothing is said of it.
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    let flashcards = study_jobs_started(&rig.run.events.all()).remove(0);
    // The job ends cancelled, which a follow-up would say something about, as the quit begins.
    cancel_job(
        rig.core(),
        CancelJobArgs {
            job_id: flashcards.clone(),
        },
    )
    .unwrap();
    rig.core().begin_quit();
    release(&rig.ggo);
    rig.run
        .events
        .wait_until("the flashcards to end", |events| {
            core_support::job_ended(events, &flashcards)
        });
    rig.core().shutdown();
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    assert_eq!(rig.lines(), vec![]);
    assert!(!rig.run.log().contains("given up on started nothing"));
    assert!(!rig.core().follow_up_thread_running());
}

#[test]
fn a_flashcards_job_the_user_started_that_fails_starts_no_quiz_and_says_nothing() {
    let rig = start(Choice::default());
    rig.mark("fail-flashcards");
    let theirs = start_study_job(rig.core(), study_args(&rig, "Bio", "flashcards")).unwrap();
    rig.run.events.wait_until("their job to end", |events| {
        core_support::job_ended(events, &theirs)
    });
    rig.settle();
    // Only the Update's own flashcards job chains a quiz, and only it is told of a failure. The
    // events say what was started: a job's call to the worker is written a moment after.
    assert!(
        rig.core().runner().wait_idle(WAIT),
        "a job was left running"
    );
    let events = rig.run.events.all();
    assert_eq!(study_jobs_started(&events), [theirs]);
    assert_eq!(queued_study(&events), 0);
    assert_eq!(rig.skills(), ["flashcards:Bio"]);
    assert_eq!(rig.lines(), vec![]);
    assert!(!rig.run.log().contains(QUIZ_NOT_STARTED));
}

#[test]
fn a_flashcards_job_that_runs_in_another_class_does_not_hold_back_this_class() {
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    // The user's flashcards job of Chem runs and holds.
    start_study_job(rig.core(), study_args(&rig, "Chem", "flashcards")).unwrap();
    rig.gstarted.wait(WAIT);
    // The Update of Bio ends while it does: Bio's flashcards are started beside it.
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    let mut skills = rig.wait_skills(2);
    skills.sort();
    assert_eq!(skills, ["flashcards:Bio", "flashcards:Chem"]);
    assert_eq!(
        queued_study(&rig.run.events.all()),
        0,
        "neither had to wait"
    );
    rig.ggo.signal(WAIT);
    rig.ggo_chem.signal(WAIT);
    // Bio's quiz follows Bio's flashcards, and Chem's own job brings none.
    assert_eq!(rig.wait_skills(3).len(), 3);
    rig.settle();
    let mut skills = rig.skills();
    skills.sort();
    assert_eq!(skills, ["flashcards:Bio", "flashcards:Chem", "quiz:Bio"]);
}

#[test]
fn a_library_whose_look_at_the_disk_hangs_is_given_up_on_and_the_thread_goes_on_to_the_next_end() {
    let rig = start(Choice {
        limit: Duration::from_millis(1500),
        ..Choice::default()
    });
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, true, true);
    core_support::edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    // A look at the other library's folder that never answers, as a drive that has gone does.
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let hung = other.clone();
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            if path == hung {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    let theirs = submit_update(rig.core(), &other, "Bio", 1);
    entered_rx
        .recv_timeout(WAIT)
        .expect("the look at the other library was never made");
    rig.run.events.wait_until("their Update to end", |events| {
        core_support::job_ended(events, &theirs)
    });
    // The look is a helper's: the thread gives up on the handling after its limit and goes on to
    // the next end, which is not held by it. A look the thread made itself would never end.
    rig.update("Bio", 2);
    assert_eq!(rig.wait_skills(1), ["flashcards:Bio"]);
    assert!(rig
        .lines()
        .contains(&("Bio".to_string(), TOOK_TOO_LONG.to_string())));
    let _ = release.send(());
    rig.settle();
}

#[test]
fn a_helper_held_in_a_look_at_the_disk_holds_up_neither_quit_now_nor_the_shutdown_after_it() {
    let rig = start(Choice::default());
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, true, true);
    core_support::edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (answered, answered_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let hung = other.clone();
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            if path == hung {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
                let _ = answered.send(());
            }
        })));
    submit_update(rig.core(), &other, "Bio", 1);
    entered_rx
        .recv_timeout(WAIT)
        .expect("the look at the other library was never made");
    // The look never answers. The quit that must return at once does, and so does the shutdown
    // that follows it; the thread of the follow-ups ends with the helper still held.
    let began = std::time::Instant::now();
    rig.core().quit_now();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "quit_now took {:?}",
        began.elapsed()
    );
    rig.core().shutdown();
    assert!(!rig.core().follow_up_thread_running());
    let _ = release.send(());
    // The helper's look is answered, and that is the last look it makes; what it does after it
    // (the library is not the active one, so it ends) leaves no mark of its own: a window follows
    // the answer, in which a job or a line would show.
    answered_rx
        .recv_timeout(WAIT)
        .expect("the held look was never answered");
    std::thread::sleep(core_support::NOTHING);
    rig.assert_nothing_started();
}

#[test]
fn a_naming_call_that_ends_after_a_quit_began_announces_nothing_and_its_moves_stay() {
    let rig = Rig::with_a_long_quit_grace(Choice::default());
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, true, true);
    put(&other, "Bio/a.pdf", "pdf");
    core_support::edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    rig.mark("hold-names");
    rig.mark("move-names");
    fs::write(
        rig.run.scratch.root.join("stdout-names"),
        r#"[{"from":"Bio/a.pdf","to":"Bio/Cells.pdf"}]"#,
    )
    .unwrap();
    // The first time a library is the active one it is named; the call holds.
    switch_to(rig.core(), &other).unwrap();
    rig.nstarted.wait(WAIT);
    // The quit begins while the call is out, and a held call keeps its grace open.
    let (release, call) = rig.hold_a_call();
    rig.core().begin_quit();
    rig.ngo.signal(WAIT);
    // The call ends with its move: the worker renames the file and is gone. The follow-up thread
    // was stopped when the quit began, so its answer reaches nobody who could announce it, and
    // that leaves no mark of its own: the window that follows is the one in which an announcement
    // would show, with the grace still open.
    assert!(
        core_support::until(WAIT, || {
            other.join("Bio/Cells.pdf").exists() && rig.core().fleet().counts().0 == 0
        }),
        "the naming call never ended"
    );
    std::thread::sleep(core_support::NOTHING);
    let named = |rig: &Rig| {
        rig.run
            .events
            .all()
            .iter()
            .filter(|event| matches!(event, CoreEvent::AutoNamed { .. }))
            .count()
    };
    assert_eq!(named(&rig), 0, "announced during the grace");
    release.send(()).unwrap();
    assert_eq!(call.wait(), Ok(()));
    rig.core().shutdown();
    std::thread::sleep(core_support::NOTHING);
    assert_eq!(named(&rig), 0, "announced after the shutdown");
    assert!(other.join("Bio/Cells.pdf").exists(), "the move stays");
    assert!(!other.join("Bio/a.pdf").exists());
}

#[test]
fn a_flashcards_start_held_at_its_last_look_while_its_link_is_removed_is_made_and_cancelled_unrun()
{
    // The settings list the library only as a link to it; its jobs go by the folder's own name as
    // the disk gives it.
    let link_holder = std::cell::RefCell::new(None::<PathBuf>);
    let rig = start_with(Choice::default(), |setup| {
        let real = library_in(&setup.scratch, "lib");
        let link = real.with_file_name("lib-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let settings = setup.settings.as_mut().unwrap();
        let text = link.to_string_lossy().into_owned();
        settings.knowledge_roots[0].path = text.clone();
        settings.active_root = Some(text.clone());
        settings.knowledge_root = Some(text);
        *link_holder.borrow_mut() = Some(link);
    });
    let link = link_holder.borrow().clone().unwrap();
    let folder = fs::canonicalize(&rig.root).unwrap();
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, false, false);
    core_support::edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    rig.settle();
    // The start's last look, after its sign-in check, asks whether the library is listed and then
    // whether it is the active one. The library is not spelled by the folder's own name in the
    // settings, so each question asks the disk. The look holds at the second, the last, until the
    // save has dropped the link and switched library: everything the look answered before was
    // answered while the library was there.
    let armed = Arc::new(AtomicBool::new(false));
    let looks = Arc::new(AtomicUsize::new(0));
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let (is_armed, the_link) = (armed.clone(), link.clone());
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            if path != the_link
                && is_armed.load(Ordering::SeqCst)
                && looks.fetch_add(1, Ordering::SeqCst) == 1
            {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    rig.mark("hold-check");
    let update = submit_update(rig.core(), &folder, "Bio", 1);
    rig.cstarted.wait(WAIT);
    armed.store(true, Ordering::SeqCst);
    rig.cgo.signal(WAIT);
    entered_rx
        .recv_timeout(WAIT)
        .expect("the start's last look was never made");
    let (link_text, other_text) = (
        link.to_string_lossy().into_owned(),
        other.to_string_lossy().into_owned(),
    );
    core_support::edit(rig.core(), |settings| {
        settings
            .knowledge_roots
            .retain(|entry| entry.path != link_text);
        settings.active_root = Some(other_text.clone());
        settings.knowledge_root = Some(other_text);
    })
    .unwrap();
    let _ = release.send(());
    // The start is past its look: its job is made, and it ends cancelled before a worker is asked.
    rig.run.events.wait_until("the study job to end", |events| {
        study_job_ends(events, &update).len() == 1
    });
    assert_eq!(
        study_job_ends(&rig.run.events.all(), &update),
        [JobStatus::Cancelled]
    );
    rig.settle();
    assert_eq!(
        study_job_ends(&rig.run.events.all(), &update),
        [JobStatus::Cancelled],
        "no other study job followed"
    );
    assert_eq!(
        rig.skills(),
        Vec::<String>::new(),
        "the worker was asked for a study job of a library that had left"
    );
}

/// How each job that ended after the Update `update` ended, in order.
fn study_job_ends(events: &[CoreEvent], update: &str) -> Vec<JobStatus> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::JobFinished { job, status, .. } if job.as_str() != update => Some(*status),
            _ => None,
        })
        .collect()
}

#[test]
fn a_library_removed_and_added_back_while_a_naming_call_is_out_is_not_asked_beside_it() {
    let rig = start(Choice::default());
    let other = library_in(&rig.run.scratch, "other");
    library(&other, None, true, true);
    core_support::edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    let asked = |rig: &Rig| rig.run.calls_to("apply-auto-names").len();
    let before = asked(&rig);
    // The first time a library is the active one it is named; the call holds.
    rig.mark("hold-names");
    switch_to(rig.core(), &other).unwrap();
    rig.nstarted.wait(WAIT);
    assert_eq!(asked(&rig), before + 1);
    // The library leaves the settings and comes back as the active one while the call is out.
    let path = other.to_string_lossy().into_owned();
    let root = rig.root.to_string_lossy().into_owned();
    core_support::edit(rig.core(), |settings| {
        settings.knowledge_roots.retain(|entry| entry.path != path);
        settings.active_root = Some(root.clone());
        settings.knowledge_root = Some(root);
    })
    .unwrap();
    core_support::edit(rig.core(), |settings| {
        list(settings, &other, true);
    })
    .unwrap();
    assert!(
        rig.core().wait_follow_ups_looked_at(WAIT),
        "the follow-up thread never caught up"
    );
    assert_eq!(
        asked(&rig),
        before + 1,
        "no second call while the first is out"
    );
    // The old call returns: its answer is not the new library's, which is asked once now.
    rig.ngo.signal(WAIT);
    assert!(
        core_support::until(WAIT, || asked(&rig) == before + 2),
        "the library that came back was never asked"
    );
    rig.settle();
    assert_eq!(asked(&rig), before + 2);
    assert!(
        !rig.run.scratch.root.join("overlap").exists(),
        "two naming calls were out at once"
    );
}

/// Lets a stand-in that may or may not be alive any more go on. Opening a pipe for reading and
/// writing never waits for the other side.
fn release(pipe: &Fifo) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe.path())
        .unwrap();
    file.write_all(b"x\n").unwrap();
}

#[test]
fn a_follow_up_that_fails_gives_the_app_its_text_and_the_log_file_only_its_kind() {
    let rig = start(Choice::default());
    // The Update's last act is to take its library's folder away, so the study job that follows
    // fails with an error that names the folder.
    rig.mark("vanish");
    rig.update("Bio", 1);
    rig.run
        .events
        .wait_until("the line", |events| !follow_up_lines(events).is_empty());
    rig.settle();
    let root = rig.root.to_string_lossy().into_owned();
    let lines = rig.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, "Bio");
    assert_eq!(
        lines[0].1,
        format!("Follow-up after a job ended failed: Library folder not found: {root}"),
        "the app keeps the text"
    );
    let log = rig.run.log();
    let own: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(" follow-up "))
        .collect();
    assert_eq!(own.len(), 1, "{log}");
    assert!(
        !own[0].contains(&root),
        "the log file names no folder: {}",
        own[0]
    );
    assert!(
        own[0].ends_with("a follow-up after a job ended failed (NotFound)"),
        "{}",
        own[0]
    );
}

// --- a start that waits for its sign-in check while the user changes library or setting ----------

/// What the user does while a start waits at its sign-in check.
#[derive(Clone, Copy)]
enum Meanwhile {
    /// Makes another library the active one.
    Switch,
    /// Turns off the setting of the skill that is about to start.
    TurnOff,
}

fn set_auto_generate(root: &Path, flashcards: bool, quiz: bool) {
    put(
        root,
        ".arbor/settings.json",
        &json!({"auto_generate": {"flashcards": flashcards, "quiz": quiz}}).to_string(),
    );
}

impl Rig {
    /// Does `what` to the library; `flashcards` and `quiz` are what its settings say until then, and
    /// `skill` is the one that is about to start.
    fn meanwhile(&self, what: Meanwhile, skill: &str, flashcards: bool, quiz: bool) {
        match what {
            Meanwhile::Switch => {
                let other = library_in(&self.run.scratch, "other");
                library(&other, None, true, true);
                core_support::edit(self.core(), |settings| list(settings, &other, false)).unwrap();
                switch_to(self.core(), &other).unwrap();
            }
            Meanwhile::TurnOff => set_auto_generate(
                &self.root,
                flashcards && skill != "flashcards",
                quiz && skill != "quiz",
            ),
        }
    }

    /// Everything the follow-up thread was handed has been handled and no job is out: the study
    /// jobs that were going to start have, or never will.
    fn assert_started_only(&self, skills: &[&str]) {
        self.settle();
        assert!(self.core().runner().wait_idle(WAIT));
        assert_eq!(self.skills(), skills);
        // Nothing is said of a start that was not wanted any more.
        assert_eq!(self.lines(), vec![]);
    }
}

fn finished(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, CoreEvent::JobFinished { .. }))
        .count()
}

#[test]
fn flashcards_that_wait_for_their_sign_in_check_are_not_started_after_the_user_switches_library() {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    rig.meanwhile(Meanwhile::Switch, "flashcards", true, true);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&[]);
    assert_eq!(queued_study(&rig.run.events.all()), 0);
}

impl Rig {
    /// A Core whose quit waits for the start that is out instead of stopping it.
    fn with_a_long_quit_grace(choice: Choice) -> Rig {
        start_with(choice, |setup| {
            setup.quit_grace = Some(Duration::from_secs(3600));
        })
    }

    /// A call held in Core: the quit's grace stays open, with the worker alive, until it is let go.
    fn hold_a_call(&self) -> (mpsc::Sender<()>, arbor_core::calls::Call<()>) {
        let (began, began_rx) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let call = self.core().call("held", arbor_core::How::own(), move || {
            began.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        });
        began_rx.recv_timeout(WAIT).unwrap();
        (release, call)
    }

    /// The start that waited for its sign-in check has been let go during a quit, with the grace
    /// still open on `held`: nothing was started, queued or said, and so it is after the grace has
    /// ended and Core has shut down. A start the quit refuses leaves no line and no event of its own;
    /// the last thing of it that shows is the end of its sign-in check, after which only the refusal
    /// is left to do. It is waited for before the grace is let end, so a start that is slow is not
    /// refused by the workers having been closed instead. A start the quit refuses is not a failure
    /// to tell the user of, so the log file has no line of it either.
    fn assert_a_quit_stopped_the_start(
        &self,
        held: (mpsc::Sender<()>, arbor_core::calls::Call<()>),
    ) {
        assert!(
            core_support::until(WAIT, || self.core().fleet().counts().0 == 0),
            "the sign-in check never ended"
        );
        // What the helper does after that is a few steps; this is the window in which a line or a
        // job would show, with the worker alive.
        std::thread::sleep(core_support::NOTHING);
        let (release, call) = held;
        release.send(()).unwrap();
        assert_eq!(call.wait(), Ok(()));
        self.core().shutdown();
        std::thread::sleep(core_support::NOTHING);
        self.assert_nothing_started();
        assert_eq!(self.lines(), vec![]);
        assert_eq!(queued_study(&self.run.events.all()), 0);
        assert!(!self
            .run
            .log()
            .contains("a follow-up after a job ended failed"));
    }
}

#[test]
fn flashcards_that_wait_for_their_sign_in_check_are_not_started_when_a_quit_begins() {
    let rig = Rig::with_a_long_quit_grace(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    let held = rig.hold_a_call();
    rig.core().begin_quit();
    rig.cgo.signal(WAIT);
    rig.assert_a_quit_stopped_the_start(held);
}

#[test]
fn a_quiz_that_waits_for_its_sign_in_check_is_not_started_when_a_quit_begins() {
    let rig = Rig::with_a_long_quit_grace(Choice {
        flashcards: false,
        ..Choice::default()
    });
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    let held = rig.hold_a_call();
    rig.core().begin_quit();
    rig.cgo.signal(WAIT);
    rig.assert_a_quit_stopped_the_start(held);
}

#[test]
fn the_quiz_is_made_at_once_when_flashcards_go_off_while_their_start_waits_for_its_sign_in_check() {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    // Flashcards off, quiz on: the quiz the user still wants is the one that follows.
    rig.meanwhile(Meanwhile::TurnOff, "flashcards", true, true);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&["quiz:Bio"]);
}

#[test]
fn nothing_is_made_when_flashcards_and_the_quiz_both_go_off_while_the_start_waits_for_its_sign_in_check(
) {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    set_auto_generate(&rig.root, false, false);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&[]);
    assert_eq!(queued_study(&rig.run.events.all()), 0);
    // Judged once: the flashcards' start was withdrawn, and no start of the quiz was tried.
    assert_eq!(
        rig.run
            .log()
            .matches("a follow-up that was given up on started nothing")
            .count(),
        1
    );
}

#[test]
fn a_quiz_that_waits_for_its_sign_in_check_is_not_started_after_the_user_switches_library() {
    let rig = start(Choice {
        flashcards: false,
        ..Choice::default()
    });
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    rig.meanwhile(Meanwhile::Switch, "quiz", false, true);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&[]);
}

#[test]
fn a_quiz_that_waits_for_its_sign_in_check_is_not_started_after_its_setting_goes_off() {
    let rig = start(Choice {
        flashcards: false,
        ..Choice::default()
    });
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    rig.meanwhile(Meanwhile::TurnOff, "quiz", false, true);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&[]);
}

#[test]
fn a_quiz_that_waited_for_its_flashcards_is_not_started_when_its_setting_went_off_meanwhile() {
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    // The quiz was asked for when the Update ended; the user turns it off while the flashcards run.
    rig.meanwhile(Meanwhile::TurnOff, "quiz", true, true);
    rig.ggo.signal(WAIT);
    rig.run
        .events
        .wait_until("the flashcards job to end", |events| finished(events) == 2);
    rig.assert_started_only(&["flashcards:Bio"]);
}

#[test]
fn a_quiz_that_waited_for_its_flashcards_is_not_started_when_the_user_switched_while_it_checked_in()
{
    let rig = start(Choice::default());
    rig.mark("hold-flashcards");
    rig.update("Bio", 1);
    rig.gstarted.wait(WAIT);
    // The quiz's own sign-in check is the one that waits.
    rig.mark("hold-check");
    rig.ggo.signal(WAIT);
    rig.cstarted.wait(WAIT);
    rig.meanwhile(Meanwhile::Switch, "quiz", true, true);
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&["flashcards:Bio"]);
}

#[test]
fn a_follow_up_that_waited_for_its_sign_in_check_starts_when_nothing_changed() {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    rig.cgo.signal(WAIT);
    assert_eq!(rig.wait_skills(1), ["flashcards:Bio"]);
}

#[test]
fn flashcards_that_wait_for_their_sign_in_check_are_not_started_when_the_settings_can_t_be_read() {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    rig.cstarted.wait(WAIT);
    put(&rig.root, ".arbor/settings.json", "{ not json");
    rig.cgo.signal(WAIT);
    rig.assert_started_only(&[]);
}

#[test]
fn an_event_that_arrives_while_a_follow_up_waits_for_its_helper_is_handled_after_it() {
    let rig = start(Choice::default());
    rig.mark("hold-check");
    rig.update("Bio", 1);
    // Bio's follow-up helper is held at its sign-in check, so the follow-up thread is waiting in
    // `job_ended` for its answer.
    rig.cstarted.wait(WAIT);
    // Chem's Update ends while Bio's helper is still held: its event must be kept in the backlog
    // and handled once Bio's helper returns.
    rig.update("Chem", 2);
    rig.cgo.signal(WAIT);
    let mut skills = rig.wait_skills(4);
    skills.sort();
    assert_eq!(
        skills,
        ["flashcards:Bio", "flashcards:Chem", "quiz:Bio", "quiz:Chem"]
    );
    rig.settle();
    assert_eq!(rig.lines(), vec![]);
}
