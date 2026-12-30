//! What a worker call that ran in a library does to the library when its commit synced and the sync
//! stopped on a conflict: the library is held and the app is told at once, by the call itself, with
//! no other call to look at the disk first. A grade, a card, the class settings, a plan, the
//! library's own commands and a manual Sync now all commit or sync, and the conflict comes out on
//! the worker's standard error or as the session file it leaves, not in what it answers.
//!
//! The worker is a stand-in. For a command `<c>` it leaves the conflict session in the library its
//! `--root` names when the file `leave-<c>` is there, fails when `fail-<c>` is there, and prints
//! what `say-<c>` holds or a plain answer.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};

use arbor_core::api::courses::{set_course_meta, SetCourseMetaArgs};
use arbor_core::api::jobs::{plan_update, PlanUpdateArgs};
use arbor_core::api::library::{library_show, LibraryShowArgs};
use arbor_core::api::providers::{list_models, list_providers, ListModelsArgs, ListProvidersArgs};
use arbor_core::api::search::{reindex_knowledge, ReindexKnowledgeArgs};
use arbor_core::api::study::*;
use arbor_core::api::sync::{sync_show, SyncShowArgs};
use arbor_core::events::{CoreEvent, SyncState};
use core_support::{make_repository, until, Running, Setup, WAIT};

const ME: &str = "me@x.org";

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
root=""; prev=""
for a in "$@"; do
  case "$a" in --root=*) root="${a#--root=}" ;; esac
  if [ "$prev" = --root ]; then root="$a"; fi
  prev="$a"
done
case "$1" in check-auth) echo '{"authenticated":true}'; exit 0 ;; esac
if [ -e "$here/leave-$1" ] && [ -n "$root" ]; then
  mkdir -p "$root/.arbor"
  printf '%s' '{"strategy":"rebase","upstream":"origin/main","branch":"main","files":[]}' > "$root/.arbor/sync-conflict.json"
fi
if [ -e "$here/fail-$1" ]; then echo "git said no" >&2; exit 1; fi
if [ -e "$here/say-$1" ]; then cat "$here/say-$1"; exit 0; fi
case "$1" in
  append-card) echo '{"id":"c1","front":"Q","back":"A","tags":[],"source":{"digest":"digests/a.md","heading":null}}' ;;
  study-progress) echo '{}' ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
  course-meta) echo '{}' ;;
  sync) echo '{"remote":null,"shared":false}' ;;
  library-show) echo '{"present":false}' ;;
  reindex) echo '{"indexed_courses":{},"documents":0}' ;;
  list-providers) echo '[]' ;;
  list-models) echo '{"models":[]}' ;;
esac
"#;

/// Says the library is in the scratch folder of the test.
fn in_the_scratch(scratch: &common::Scratch, library: &Path) {
    common::assert_library_is_scratch(scratch, library);
}

/// A Core with one library (the active one) that has the class Bio.
fn start() -> (Running, PathBuf) {
    let (setup, root) = Setup::new().with_worker(WORKER).with_library("lib", true);
    in_the_scratch(&setup.scratch, &root);
    make_repository(&root, Some(ME));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::create_dir_all(root.join("Bio/study")).unwrap();
    fs::write(root.join("Bio/digests/a.md"), "# A\n").unwrap();
    (setup.start(), root)
}

/// The stand-in leaves a conflict session when it is given `command`.
fn leaves_a_conflict(run: &Running, command: &str) {
    fs::write(run.scratch.root.join(format!("leave-{command}")), "").unwrap();
}

fn fails(run: &Running, command: &str) {
    fs::write(run.scratch.root.join(format!("fail-{command}")), "").unwrap();
}

fn says(run: &Running, command: &str, text: &str) {
    fs::write(run.scratch.root.join(format!("say-{command}")), text).unwrap();
}

fn held(run: &Running, root: &Path) -> bool {
    run.core
        .runner()
        .hub()
        .read(|sched| sched.is_held(&root.to_string_lossy()))
}

/// The states the app was told of the library, in order.
fn told(run: &Running, root: &Path) -> Vec<SyncState> {
    run.events
        .all()
        .into_iter()
        .filter_map(|event| match event {
            CoreEvent::SyncState(row) if row.root == root => Some(row.state),
            _ => None,
        })
        .collect()
}

/// The library is held for a conflict, and the app has been told so.
fn assert_held_and_told(run: &Running, root: &Path) {
    assert!(
        held(run, root),
        "the library is not held; the worker was asked: {:?}\nlog: {}",
        fs::read_to_string(run.scratch.root.join("calls")).unwrap_or_default(),
        run.log()
    );
    assert!(
        told(run, root).contains(&SyncState::Conflict),
        "the app was not told of the conflict: {:?}",
        told(run, root)
    );
}

fn card(root: &Path) -> AppendCardArgs {
    AppendCardArgs {
        root: root.to_string_lossy().into_owned(),
        course: "Bio".into(),
        front: "Q".into(),
        back: "A".into(),
        digest: "digests/a.md".into(),
        heading: None,
        page: None,
    }
}

fn grade(root: &Path) -> StudyProgressArgs {
    StudyProgressArgs {
        root: root.to_string_lossy().into_owned(),
        course: "Bio".into(),
        action: "grade".into(),
        id: Some("c1".into()),
        result: Some("mastered".into()),
        digest: None,
        heading: None,
        write_id: None,
    }
}

#[test]
fn a_card_whose_commit_synced_into_a_conflict_holds_the_library_and_says_so_at_once() {
    let (run, root) = start();
    leaves_a_conflict(&run, "append-card");
    assert!(!held(&run, &root));
    append_card(&run.core, card(&root)).unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn a_grade_that_is_sent_and_whose_commit_synced_into_a_conflict_holds_the_library_and_says_so_at_once(
) {
    let (run, root) = start();
    leaves_a_conflict(&run, "study-progress");
    assert!(!held(&run, &root));
    study_progress(&run.core, grade(&root)).unwrap();
    assert!(
        until(WAIT, || run.core.pending_writes().snapshot().is_empty()),
        "the grade was never sent: {}",
        run.log()
    );
    assert_held_and_told(&run, &root);
}

#[test]
fn a_call_that_failed_after_it_left_a_conflict_holds_the_library_too() {
    let (run, root) = start();
    leaves_a_conflict(&run, "append-card");
    fails(&run, "append-card");
    let error = append_card(&run.core, card(&root)).unwrap_err();
    assert!(error.message.contains("git said no"), "{error:?}");
    assert_held_and_told(&run, &root);
}

#[test]
fn a_call_whose_answer_reports_the_conflict_holds_the_library_with_no_file_to_find() {
    let (run, root) = start();
    says(
        &run,
        "append-card",
        r#"{"type":"sync_conflict","files":[]}"#,
    );
    // The answer is not a card: the call fails on it, and the library is held all the same.
    assert!(append_card(&run.core, card(&root)).is_err());
    assert!(!root.join(".arbor/sync-conflict.json").exists());
    assert_held_and_told(&run, &root);
}

#[test]
fn a_call_that_left_no_conflict_holds_nothing_and_says_nothing() {
    let (run, root) = start();
    append_card(&run.core, card(&root)).unwrap();
    study_progress(&run.core, grade(&root)).unwrap();
    assert!(until(WAIT, || run
        .core
        .pending_writes()
        .snapshot()
        .is_empty()));
    assert!(!held(&run, &root));
    assert!(
        !told(&run, &root).contains(&SyncState::Conflict),
        "{:?}",
        told(&run, &root)
    );
}

#[test]
fn a_plan_and_the_class_settings_that_left_a_conflict_hold_the_library_too() {
    let (run, root) = start();
    leaves_a_conflict(&run, "plan-update");
    plan_update(
        &run.core,
        PlanUpdateArgs {
            root: root.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn the_class_settings_whose_commit_synced_into_a_conflict_hold_the_library_at_once() {
    let (run, root) = start();
    leaves_a_conflict(&run, "course-meta");
    let args = SetCourseMetaArgs {
        root: root.to_string_lossy().into_owned(),
        course: "Bio".into(),
        icon: Some("book".into()),
        color: None,
        exam_date: None,
        units: None,
    };
    let _ = set_course_meta(&run.core, args);
    assert_held_and_told(&run, &root);
}

// --- the calls that do not go through `worker_json` -------------------------------------------

#[test]
fn a_sync_command_that_left_a_conflict_holds_the_library_and_says_so_at_once() {
    let (run, root) = start();
    says(&run, "sync", r#"{"remote":null,"shared":false}"#);
    leaves_a_conflict(&run, "sync");
    sync_show(
        &run.core,
        SyncShowArgs {
            root: root.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn a_library_command_that_left_a_conflict_holds_the_library_and_says_so_at_once() {
    let (run, root) = start();
    leaves_a_conflict(&run, "library-show");
    library_show(
        &run.core,
        LibraryShowArgs {
            root: root.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn a_reindex_that_left_a_conflict_holds_the_library_and_says_so_at_once() {
    let (run, root) = start();
    leaves_a_conflict(&run, "reindex");
    reindex_knowledge(
        &run.core,
        ReindexKnowledgeArgs {
            root: root.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn a_list_of_providers_asked_for_a_library_that_left_a_conflict_holds_it() {
    let (run, root) = start();
    leaves_a_conflict(&run, "list-providers");
    list_providers(
        &run.core,
        ListProvidersArgs {
            root: Some(root.to_string_lossy().into_owned()),
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}

#[test]
fn a_list_of_models_asked_for_a_library_that_left_a_conflict_holds_it() {
    let (run, root) = start();
    leaves_a_conflict(&run, "list-models");
    list_models(
        &run.core,
        ListModelsArgs {
            root: Some(root.to_string_lossy().into_owned()),
            provider: None,
        },
    )
    .unwrap();
    assert_held_and_told(&run, &root);
}
