//! The courses group of the api: class settings read from `.arbor/courses.json` and set through
//! the worker. The worker is a stand-in that writes down its arguments; `api_study_real.rs` sets
//! a class through the real one.

mod common;
mod core_support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use arbor_core::api::courses::*;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::ErrorKind;
use common::library_in;
use core_support::{make_repository, Running, Setup};
use serde_json::json;

const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
if [ -e "$here/fail-$1" ]; then cat "$here/fail-$1" >&2; exit 1; fi
if [ -e "$here/answer-$1" ]; then cat "$here/answer-$1"; exit 0; fi
case "$1" in
  course-meta) echo '{"Bio":{"icon":"leaf","color":"green","exam_date":"2027-01-15","units":{"digests/a.md":"Unit 1"},"later":[1]}}' ;;
esac
"#;

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio")).unwrap();
    if let Some(role) = role {
        let members = if role == "stranger" {
            json!([{"email": "o@x.org", "role": "owner"}])
        } else {
            json!([{"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": role}])
        };
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor/library.json"),
            json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        )
        .unwrap();
    }
    root
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// Every `course-meta` call the worker got, as its arguments (Core's own sign-in checks go to the
/// same worker, and are not what the tests look at).
fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .filter(|call| call.first().map(String::as_str) == Some("course-meta"))
        .collect()
}

fn set(root: &Path) -> SetCourseMetaArgs {
    SetCourseMetaArgs {
        root: text(root),
        course: "Bio".into(),
        icon: Some("leaf".into()),
        color: None,
        exam_date: None,
        units: None,
    }
}

fn read(run: &Running, root: &Path) -> Result<CourseMetas, arbor_core::ApiError> {
    read_course_meta(&run.core, ReadCourseMetaArgs { root: text(root) })
}

#[test]
fn class_settings_made_by_the_worker_read_as_v063_read_them_typed() {
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(
        root.join(".arbor/courses.json"),
        fs::read_to_string(common::files::tauri_fixture("library/.arbor/courses.json")).unwrap(),
    )
    .unwrap();
    let metas = read(&run, &root).unwrap();
    let theirs: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(common::files::tauri_fixture("course-meta-read.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&metas).unwrap(), theirs);
    let bio = &metas["Biology"];
    assert_eq!(
        (
            bio.icon.as_deref(),
            bio.color.as_deref(),
            bio.exam_date.as_deref()
        ),
        (Some("leaf"), Some("green"), Some("2027-01-15"))
    );
    assert_eq!(
        bio.units.as_ref().unwrap()["digests/2026-11-30.md"],
        "Unit 1: Cells"
    );
    assert_eq!(metas["Chemistry"].color, None);
}

#[test]
fn a_file_that_is_missing_or_not_what_it_should_be_reads_as_no_settings_and_is_not_repaired() {
    let run = start();
    let root = library(&run, None);
    assert!(read(&run, &root).unwrap().is_empty());
    for body in ["{not json", "[]", r#"{"courses":[]}"#, r#"{"version":1}"#] {
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(root.join(".arbor/courses.json"), body).unwrap();
        assert!(read(&run, &root).unwrap().is_empty(), "{body}");
        assert_eq!(
            fs::read_to_string(root.join(".arbor/courses.json")).unwrap(),
            body
        );
    }
}

const ODD: &str = r#"{"Bio":{"icon":"leaf","units":{"digests/a.md":"Unit 1","digests/b.md":5}},"Chem":{"icon":5,"color":"red","exam_date":[],"units":"x"},"Null":null,"Text":"x"}"#;

/// What [`ODD`] reads as: only what has the wrong type is not set.
fn odd_metas() -> serde_json::Value {
    json!({
        "Bio": {"icon": "leaf", "units": {"digests/a.md": "Unit 1"}},
        "Chem": {"color": "red"},
        "Null": {},
        "Text": {},
    })
}

#[test]
fn a_field_of_the_wrong_type_hides_nothing_else_of_the_file_and_is_not_repaired() {
    let run = start();
    let root = library(&run, None);
    let body = format!(r#"{{"version":1,"courses":{ODD}}}"#);
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(root.join(".arbor/courses.json"), &body).unwrap();
    let metas = read(&run, &root).unwrap();
    assert_eq!(serde_json::to_value(&metas).unwrap(), odd_metas());
    assert_eq!(
        fs::read_to_string(root.join(".arbor/courses.json")).unwrap(),
        body
    );
}

#[test]
fn a_change_that_was_made_is_no_error_when_another_class_has_a_field_of_the_wrong_type() {
    let run = start();
    let root = library(&run, None);
    fs::write(run.scratch.root.join("answer-course-meta"), ODD).unwrap();
    let metas = set_course_meta(&run.core, set(&root)).unwrap();
    assert_eq!(serde_json::to_value(&metas).unwrap(), odd_metas());
    // An answer that is no object at all is still not taken for one.
    fs::write(run.scratch.root.join("answer-course-meta"), "[]").unwrap();
    let error = set_course_meta(&run.core, set(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
}

#[test]
fn what_a_class_holds_beyond_the_known_fields_is_kept() {
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(
        root.join(".arbor/courses.json"),
        r#"{"version":1,"courses":{"Bio":{"icon":"leaf","pinned":true}}}"#,
    )
    .unwrap();
    let metas = read(&run, &root).unwrap();
    assert_eq!(metas["Bio"].extra["pinned"], true);
    assert_eq!(serde_json::to_value(&metas).unwrap()["Bio"]["pinned"], true);
}

#[test]
fn a_settings_file_that_leads_out_of_the_library_is_invalid_path() {
    let run = start();
    let root = library(&run, None);
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("c.json"),
        r#"{"courses":{"Out":{"icon":"x"}}}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join(".arbor")).unwrap();
    symlink(outside.join("c.json"), root.join(".arbor/courses.json")).unwrap();
    for error in [
        read(&run, &root).unwrap_err(),
        set_course_meta(&run.core, set(&root)).unwrap_err(),
    ] {
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path")
        );
    }
    assert!(argv(&run).is_empty());
}

#[test]
fn set_course_meta_passes_v063s_fields_and_returns_the_typed_settings() {
    let run = start();
    let root = library(&run, None);
    let metas = set_course_meta(&run.core, set(&root)).unwrap();
    assert_eq!(metas["Bio"].exam_date.as_deref(), Some("2027-01-15"));
    assert_eq!(metas["Bio"].extra["later"], json!([1]));
    // Only icon and colour: both are sent, null clears.
    let mut args = set(&root);
    args.exam_date = Some("2027-01-15".into());
    args.units = Some(BTreeMap::from([(
        "digests/a.md".to_string(),
        "Unit 1".to_string(),
    )]));
    set_course_meta(&run.core, args).unwrap();
    let calls = argv(&run);
    let fields =
        |n: usize| calls[n][calls[n].iter().position(|a| a == "--fields").unwrap() + 1].clone();
    assert_eq!(fields(0), r#"{"color":null,"icon":"leaf"}"#);
    assert_eq!(
        fields(1),
        r#"{"exam_date":"2027-01-15","icon":"leaf","units":{"digests/a.md":"Unit 1"}}"#
    );
    assert_eq!(
        calls[0][..6],
        [
            "course-meta",
            "set",
            "--root",
            &text(&root),
            "--course",
            "Bio"
        ]
    );
}

#[test]
fn a_viewer_and_a_stranger_are_refused_set_course_meta_before_the_worker_and_before_any_file() {
    for role in ["viewer", "stranger"] {
        let run = start();
        let root = library(&run, Some(role));
        let before = common::tree_of(&root);
        let error = set_course_meta(&run.core, set(&root)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{role}");
        assert_eq!(error.message, VIEWER_WRITE_DENIED, "{role}");
        assert!(argv(&run).is_empty(), "{role}");
        assert_eq!(common::tree_of(&root), before, "{role}");
        // Reading is theirs.
        assert!(read(&run, &root).unwrap().is_empty());
    }
}

#[test]
fn an_editor_an_owner_and_a_library_with_no_file_may_set_and_a_broken_file_refuses() {
    for role in [Some("editor"), Some("owner"), None] {
        let run = start();
        let root = library(&run, role);
        set_course_meta(&run.core, set(&root)).unwrap();
        assert_eq!(argv(&run).len(), 1, "{role:?}");
    }
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(root.join(".arbor/library.json"), "[").unwrap();
    let error = set_course_meta(&run.core, set(&root)).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Io, "Invalid library.json")
    );
    assert!(argv(&run).is_empty());
}

#[test]
fn the_workers_text_for_a_value_it_refuses_is_kept() {
    let run = start();
    let root = library(&run, None);
    fs::write(run.scratch.root.join("fail-course-meta"), "Invalid icon").unwrap();
    let error = set_course_meta(&run.core, set(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.ends_with("Invalid icon"), "{error}");
}
