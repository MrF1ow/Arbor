//! A viewer of a shared library and the api: every entry v0.6.3 refuses a viewer is refused with
//! v0.6.3's text before the worker is asked, and what a viewer may do (read the plan of an
//! Update) is not. Core's own runners start nothing for a viewer: that is in `follow_up.rs`,
//! `auto_name.rs` and `auto_update.rs`; a viewer's own progress and chats are in `api_lectures.rs`
//! and `api_chat.rs`; the push of a viewer's sync is in `api_sync.rs`.

mod common;
mod core_support;

use std::fs;
use std::path::Path;

use arbor_core::api::courses::{set_course_meta, SetCourseMetaArgs};
use arbor_core::api::jobs::{
    plan_update, start_study_job, start_update, PlanUpdateArgs, StartStudyJobArgs, StartUpdateArgs,
};
use arbor_core::api::lectures::{
    apply_auto_names, rename_lecture, replace_lecture, split_source, ApplyAutoNamesArgs,
    RenameLectureArgs, ReplaceLectureArgs, SplitSourceArgs,
};
use arbor_core::api::study::{append_card, study_plan, AppendCardArgs, StudyPlanArgs};
use arbor_core::api::sync::{library_set_provider, LibrarySetProviderArgs};
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, ErrorKind, Settings};
use common::assert_library_is_scratch;
use core_support::{make_repository, Running, Setup};
use serde_json::json;

const ME: &str = "me@x.org";

/// Every call is written to `calls`.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
  *) echo '{}' ;;
esac
"#;

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A shared library in which the user is `role`, with one class and one lecture.
fn start(role: &str) -> (Running, String) {
    let (mut setup, root) = Setup::new().with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    setup.worker = WORKER.to_string();
    let settings = setup.settings.get_or_insert_with(Settings::default);
    settings.provider_id = "claude".into();
    settings.model_id = Some("m1".into());
    make_repository(&root, Some(ME));
    put(&root, "Bio/digests/a.md", "# Cells\n");
    put(&root, "Bio/a.pdf", "pdf");
    let members = json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}]);
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
    );
    let run = setup.start();
    (run, root.to_string_lossy().into_owned())
}

fn text(error: ApiError) -> (ErrorKind, String) {
    (error.kind, error.message)
}

/// The calls the worker had besides sign-in looks, which Core makes at any moment.
fn asked(run: &Running) -> Vec<String> {
    run.calls()
        .into_iter()
        .filter(|call| !call.starts_with("check-auth"))
        .collect()
}

#[test]
fn every_entry_v063_refuses_a_viewer_is_refused_with_its_text_and_the_worker_is_not_asked() {
    let (run, root) = start("viewer");
    let core = &run.core;
    let course = "Bio".to_string();
    let digest = "Bio/digests/a.md".to_string();
    let refused: Vec<(&str, ApiError)> = vec![
        (
            "start_update",
            start_update(
                core,
                StartUpdateArgs {
                    root: root.clone(),
                    model: "m1".into(),
                    selections: vec![],
                    trigger: None,
                    provider: None,
                },
            )
            .unwrap_err(),
        ),
        (
            "start_study_job",
            start_study_job(
                core,
                StartStudyJobArgs {
                    root: root.clone(),
                    course: course.clone(),
                    skill: "flashcards".into(),
                    force: None,
                    model: Some("m1".into()),
                    provider: None,
                    digests: None,
                    from_text: None,
                    thorough: None,
                },
            )
            .unwrap_err(),
        ),
        (
            "study_plan",
            study_plan(
                core,
                StudyPlanArgs {
                    root: root.clone(),
                    course: course.clone(),
                    provider: None,
                    model: "m1".into(),
                    exam_date: None,
                },
            )
            .unwrap_err(),
        ),
        (
            "append_card",
            append_card(
                core,
                AppendCardArgs {
                    root: root.clone(),
                    course: course.clone(),
                    front: "q".into(),
                    back: "a".into(),
                    digest: digest.clone(),
                    heading: None,
                    page: None,
                },
            )
            .unwrap_err(),
        ),
        (
            "replace_lecture",
            replace_lecture(
                core,
                ReplaceLectureArgs {
                    root: root.clone(),
                    course: course.clone(),
                    digest: digest.clone(),
                },
            )
            .unwrap_err(),
        ),
        (
            "split_source",
            split_source(
                core,
                SplitSourceArgs {
                    root: root.clone(),
                    course: course.clone(),
                    path: "Bio/a.pdf".into(),
                },
            )
            .unwrap_err(),
        ),
        (
            "apply_auto_names",
            apply_auto_names(core, ApplyAutoNamesArgs { root: root.clone() }).unwrap_err(),
        ),
        (
            "rename_lecture",
            rename_lecture(
                core,
                RenameLectureArgs {
                    root: root.clone(),
                    course: course.clone(),
                    digest: digest.clone(),
                    title: "Cells".into(),
                },
            )
            .unwrap_err(),
        ),
        (
            "set_course_meta",
            set_course_meta(
                core,
                SetCourseMetaArgs {
                    root: root.clone(),
                    course: course.clone(),
                    icon: Some("book".into()),
                    color: None,
                    exam_date: None,
                    units: None,
                },
            )
            .unwrap_err(),
        ),
        (
            "library_set_provider",
            library_set_provider(
                core,
                LibrarySetProviderArgs {
                    root: root.clone(),
                    id: Some("claude".into()),
                    model: Some("m1".into()),
                    clear: false,
                },
            )
            .unwrap_err(),
        ),
    ];
    for (entry, error) in refused {
        assert_eq!(
            text(error),
            (ErrorKind::Invalid, VIEWER_WRITE_DENIED.to_string()),
            "{entry}"
        );
    }
    assert_eq!(asked(&run), Vec::<String>::new(), "the worker was asked");
}

#[test]
fn the_plan_of_an_update_stays_a_read_for_a_viewer_and_an_editor_is_not_refused_as_one() {
    let (run, root) = start("viewer");
    plan_update(&run.core, PlanUpdateArgs { root: root.clone() })
        .expect("a viewer may read the plan");
    assert_eq!(asked(&run), ["plan-update --root ".to_string() + &root]);
    // The same entries for an editor are not refused for their role.
    let (run, root) = start("editor");
    let error = start_update(
        &run.core,
        StartUpdateArgs {
            root,
            model: "m1".into(),
            selections: vec![],
            trigger: None,
            provider: None,
        },
    );
    assert!(
        error
            .as_ref()
            .err()
            .is_none_or(|e| e.message != VIEWER_WRITE_DENIED),
        "an editor is not refused as a viewer: {error:?}"
    );
}
