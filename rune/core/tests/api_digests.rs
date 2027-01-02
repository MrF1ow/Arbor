//! The digests group of `arbor_core::api`, on a scratch library through a started Core: the
//! lectures of a class, a file of the library as text, a study file, whether an artifact is out of
//! date, and how far each lecture was read.

mod api_support;
mod common;
mod core_support;

use std::fs;

use api_support::{library, text};
use arbor_core::api::digests::*;
use arbor_core::{ApiError, ErrorKind};
use common::api_values::*;
use common::library_in;
use core_support::{Running, Setup};
use serde_json::json;

fn start() -> Running {
    Setup::new().start()
}

fn digests(
    run: &Running,
    root: &std::path::Path,
    course: &str,
) -> Result<Vec<DigestInfo>, ApiError> {
    list_digests(
        &run.core,
        ListDigestsArgs {
            root: text(root),
            course: course.into(),
        },
    )
}

// --- list_digests ------------------------------------------------------------------------------

#[test]
fn list_digests_uses_h1_title_and_filename_date() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(
        &root,
        "Biology/digests/2026-08-12.md",
        "<!-- arbor-pages:1-4 -->\n# Glycolysis net yield\n## Overview\nNotes.\n",
    );
    let listed = digests(&run, &root, "Biology").unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Glycolysis net yield");
    assert_eq!(listed[0].date, "2026-08-12");
    assert_eq!(listed[0].path, "Biology/digests/2026-08-12.md");
    assert!(listed[0].unit.is_none());
    assert!(listed[0].source_path.is_none());
}

#[test]
fn list_digests_unit_from_manifest_paths() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(&root, "Bio/digests/intro.md", "# Intro\n");
    api_support::put(&root, "Bio/digests/unit-2.md", "# Unit 2\n");
    api_support::put(
        &root,
        "Bio/arbor-course.json",
        &json!({"version": 2, "records": [
            {"source_path": "Bio/intro.pdf", "digest_file": "digests/intro.md"},
            {"source_path": "Bio/Unit 2/lec.pdf", "digest_file": "digests/unit-2.md"}
        ]})
        .to_string(),
    );
    let listed = digests(&run, &root, "Bio").unwrap();
    let by_path: std::collections::HashMap<_, _> =
        listed.iter().map(|d| (d.path.as_str(), d)).collect();
    let intro = by_path["Bio/digests/intro.md"];
    assert_eq!(intro.unit, None);
    assert_eq!(intro.source_path.as_deref(), Some("Bio/intro.pdf"));
    let unit2 = by_path["Bio/digests/unit-2.md"];
    assert_eq!(unit2.unit.as_deref(), Some("Unit 2"));
    assert_eq!(unit2.source_path.as_deref(), Some("Bio/Unit 2/lec.pdf"));
}

#[test]
fn list_digests_units_override_wins() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(
        &root,
        ".arbor/courses.json",
        &json!({"version": 1, "courses": {"Bio": {"units": {"digests/unit-2.md": "Custom"}}}})
            .to_string(),
    );
    api_support::put(&root, "Bio/digests/unit-2.md", "# Unit 2\n");
    api_support::put(
        &root,
        "Bio/arbor-course.json",
        &json!({"version": 2, "records": [
            {"source_path": "Bio/Unit 2/lec.pdf", "digest_file": "digests/unit-2.md"}
        ]})
        .to_string(),
    );
    let listed = digests(&run, &root, "Bio").unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].unit.as_deref(), Some("Custom"));
}

#[test]
fn list_digests_missing_manifest_returns_nulls() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(&root, "Bio/digests/solo.md", "# Solo\n");
    let listed = digests(&run, &root, "Bio").unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].unit.is_none());
    assert!(listed[0].source_path.is_none());
}

#[test]
fn a_digest_whose_time_is_cut_short_or_no_time_keeps_its_name_as_its_date() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    let names = ["2026-01-05T", "2026-01-04T093", "2026-01-03T09h0"];
    for name in names {
        api_support::put(&root, &format!("Bio/digests/{name}.md"), "# A\n");
    }
    let listed = digests(&run, &root, "Bio").unwrap();
    let dates: Vec<_> = listed.iter().map(|d| d.date.as_str()).collect();
    assert_eq!(dates, names);
}

#[test]
fn a_digest_with_a_time_in_its_name_reads_day_and_time_and_the_list_is_newest_path_first() {
    let run = start();
    let root = library(&run, "lib");
    let listed = digests(&run, &root, "Bio").unwrap();
    let dates: Vec<_> = listed.iter().map(|d| d.date.as_str()).collect();
    assert_eq!(dates, ["2026-01-02 · 09:30", "2026-01-01"]);
    // A file with no heading is titled by its date.
    assert_eq!(listed[0].title, "Cells");
    assert_eq!(listed[1].title, "2026-01-01");
}

#[test]
fn a_class_with_no_digests_folder_lists_none_and_only_md_files_are_lectures() {
    let run = start();
    let root = library(&run, "lib");
    assert_eq!(digests(&run, &root, "Nothing").unwrap(), []);
    api_support::put(&root, "Bio/digests/notes.txt", "x");
    assert_eq!(digests(&run, &root, "Bio").unwrap().len(), 2);
}

#[test]
fn a_manifest_that_is_not_json_is_read_as_no_manifest() {
    let run = start();
    let root = library(&run, "lib");
    api_support::put(&root, "Bio/arbor-course.json", "{not json");
    let listed = digests(&run, &root, "Bio").unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed
        .iter()
        .all(|d| d.unit.is_none() && d.source_path.is_none()));
}

// --- read_markdown -----------------------------------------------------------------------------

fn markdown(run: &Running, root: &std::path::Path, path: &str) -> Result<String, ApiError> {
    read_markdown(
        &run.core,
        ReadMarkdownArgs {
            root: text(root),
            relative_path: path.into(),
        },
    )
}

#[test]
fn read_markdown_gives_the_file_and_names_the_path_it_did_not_find() {
    let run = start();
    let root = library(&run, "lib");
    assert_eq!(
        markdown(&run, &root, "Chem/digests/a.md").unwrap(),
        "# Bonds\n"
    );
    let error = markdown(&run, &root, "Chem/digests/none.md").unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::NotFound, "File not found: Chem/digests/none.md")
    );
    // A folder is not a file.
    let error = markdown(&run, &root, "Chem").unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[test]
fn read_markdown_refuses_a_path_that_leaves_the_library() {
    let run = start();
    let root = library(&run, "lib");
    for path in [UP_FILE, UP_NESTED, ABS_HOSTS, UP_NESTED_DOT] {
        let error = markdown(&run, &root, path).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{path:?}");
        assert_eq!(error.message, "Invalid path", "{path:?}");
    }
    // The library's own folder is not a file.
    assert_eq!(
        markdown(&run, &root, "").unwrap_err().kind,
        ErrorKind::NotFound
    );
}

// --- read_study_json ---------------------------------------------------------------------------

fn study(
    run: &Running,
    root: &std::path::Path,
    course: &str,
    file: &str,
) -> Result<StudyFile, ApiError> {
    read_study_json(
        &run.core,
        ReadStudyJsonArgs {
            root: text(root),
            course: course.into(),
            file: file.into(),
        },
    )
}

#[test]
fn study_json_reads_artifacts_and_rejects_traversal() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(
        &root,
        "Biology/study/flashcards.json",
        r#"{"schema_version":1,"course":"Biology","cards":[]}"#,
    );
    let file = study(&run, &root, "Biology", "flashcards.json").unwrap();
    assert_eq!(file.course.as_deref(), Some("Biology"));
    assert_eq!(file.schema_version, Some(1));
    assert_eq!(file.cards, Some(vec![]));
    assert!(study(&run, &root, "Biology", UP_COURSE).is_err());
}

#[test]
fn a_study_file_keeps_what_the_ui_shows_of_it_and_ignores_nothing_it_does_not_know() {
    let run = start();
    let root = library(&run, "lib");
    let file = study(&run, &root, "Bio", "flashcards.json").unwrap();
    let cards = file.cards.unwrap();
    assert_eq!(cards[0].id.as_deref(), Some("fc_1"));
    assert_eq!(cards[0].extra["front"], "Q");
    assert_eq!(cards[0].extra["tags"], json!(["x"]));
    assert_eq!(file.extra["note"], "kept");
    assert_eq!(file.questions, None);
}

#[test]
fn a_study_file_that_is_missing_or_not_the_right_json_fails_with_the_systems_or_parsers_text() {
    let run = start();
    let root = library(&run, "lib");
    let error = study(&run, &root, "Bio", "nothing.json").unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (
            ErrorKind::NotFound,
            "No such file or directory (os error 2)"
        )
    );
    api_support::put(&root, "Bio/study/bad.json", "{oops");
    api_support::put(&root, "Bio/study/list.json", "[1]");
    api_support::put(&root, "Bio/study/typed.json", r#"{"cards":"none"}"#);
    for file in ["bad.json", "list.json", "typed.json"] {
        let error = study(&run, &root, "Bio", file).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{file}");
        assert!(!error.message.is_empty());
    }
}

#[test]
fn a_study_file_whose_fields_are_not_of_the_types_it_names_is_an_error_not_a_value() {
    let run = start();
    let root = library(&run, "lib");
    // v0.6.3 gave any JSON the file held; a file read as `StudyFile` is refused where a field is of
    // another type, with the parser's text. Each: the file's text and what the error says.
    let files = [
        (
            "number_id.json",
            r#"{"cards":[{"id":7,"front":"Q"}]}"#,
            "invalid type: integer `7`, expected a string",
        ),
        (
            "text_version.json",
            r#"{"schema_version":"1","cards":[]}"#,
            "invalid type: string \"1\", expected u64",
        ),
        (
            "cards_object.json",
            r#"{"cards":{"id":"a"}}"#,
            "invalid type: map, expected a sequence",
        ),
        (
            "course_list.json",
            r#"{"course":["Bio"]}"#,
            "invalid type: sequence, expected a string",
        ),
        (
            "a_card_that_is_text.json",
            r#"{"questions":["x"]}"#,
            "invalid type: string \"x\", expected struct StudyItem",
        ),
    ];
    for (file, body, says) in files {
        api_support::put(&root, &format!("Bio/study/{file}"), body);
        let error = study(&run, &root, "Bio", file).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{file}");
        assert!(
            error.message.contains(says),
            "{file}: {:?} does not say {says:?}",
            error.message
        );
    }
    // the same fields of the right types, and what the types do not name, are read
    api_support::put(
        &root,
        "Bio/study/fine.json",
        r#"{"schema_version":1,"cards":[{"id":"a","front":7}],"other":[1,"x"]}"#,
    );
    let file = study(&run, &root, "Bio", "fine.json").unwrap();
    assert_eq!(file.cards.unwrap()[0].extra["front"], 7);
    assert_eq!(file.extra["other"], json!([1, "x"]));
}

#[test]
fn a_study_file_with_a_key_twice_gives_the_last_one_as_v063_did() {
    let run = start();
    let root = library(&run, "lib");
    // v0.6.3 read the file into a JSON value, where the last of two equal keys wins: for a key the
    // types name, for one they do not, and inside a card.
    api_support::put(
        &root,
        "Bio/study/twice.json",
        r#"{"course":"First","course":"Last","schema_version":1,"schema_version":2,"note":"a","note":"b","cards":[{"id":"x","id":"y","front":"1","front":"2"}],"cards":[{"id":"fc_9","id":"fc_8","front":"1","front":"2"}]}"#,
    );
    let file = study(&run, &root, "Bio", "twice.json").unwrap();
    assert_eq!(file.course.as_deref(), Some("Last"));
    assert_eq!(file.schema_version, Some(2));
    assert_eq!(file.extra["note"], "b");
    let cards = file.cards.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].id.as_deref(), Some("fc_8"));
    assert_eq!(cards[0].extra["front"], "2");
}

// --- study_artifact_stale ----------------------------------------------------------------------

fn stale(
    run: &Running,
    root: &std::path::Path,
    course: &str,
    skill: &str,
) -> Result<bool, ApiError> {
    study_artifact_stale(
        &run.core,
        StudyArtifactStaleArgs {
            root: text(root),
            course: course.into(),
            skill: skill.into(),
        },
    )
}

#[test]
fn study_artifact_stale_compares_sorted_raw_digest_bytes() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    api_support::put(&root, "Biology/digests/b.md", "second");
    api_support::put(&root, "Biology/digests/a.md", "first");
    api_support::put(
        &root,
        "Biology/study/manifest.json",
        r#"{
            "version": 1,
            "artifacts": {
                "flashcards": {
                    "file": "flashcards.json",
                    "content_sha256": "da83f63e1a473003712c18f5afc5a79044221943d1083c7c5a7ac7236d85e8d2",
                    "generated_at": "2026-08-23T00:00:00Z"
                }
            }
        }"#,
    );
    assert!(!stale(&run, &root, "Biology", "flashcards").unwrap());
    api_support::put(&root, "Biology/digests/b.md", "changed");
    assert!(stale(&run, &root, "Biology", "flashcards").unwrap());
}

#[test]
fn an_artifact_with_no_manifest_or_no_entry_is_not_stale_and_a_broken_manifest_is_an_error() {
    let run = start();
    let root = library(&run, "lib");
    assert!(!stale(&run, &root, "Bio", "flashcards").unwrap());
    api_support::put(&root, "Bio/study/manifest.json", r#"{"artifacts":{}}"#);
    assert!(!stale(&run, &root, "Bio", "quiz").unwrap());
    api_support::put(&root, "Bio/study/manifest.json", "{oops");
    assert_eq!(
        stale(&run, &root, "Bio", "quiz").unwrap_err().kind,
        ErrorKind::Io
    );
}

// --- reading state -----------------------------------------------------------------------------

fn read_state(
    run: &Running,
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, ReadingEntry> {
    read_reading_state(&run.core, ReadReadingStateArgs { root: text(root) }).unwrap()
}

fn write_state(
    run: &Running,
    root: &std::path::Path,
    digest: &str,
    fraction: f64,
) -> Result<(), ApiError> {
    write_reading_state(
        &run.core,
        WriteReadingStateArgs {
            root: text(root),
            digest: digest.into(),
            fraction,
        },
    )
}

#[test]
fn reading_state_is_empty_at_first_and_keeps_the_furthest_point_read() {
    let run = start();
    let root = library(&run, "lib");
    assert!(read_state(&run, &root).is_empty());
    write_state(&run, &root, "Bio/digests/2026-01-01.md", 0.4).unwrap();
    write_state(&run, &root, "Bio/digests/2026-01-01.md", 0.2).unwrap();
    let state = read_state(&run, &root);
    assert_eq!(state.len(), 1);
    let entry = &state["Bio/digests/2026-01-01.md"];
    assert_eq!(entry.fraction, 0.4);
    assert!(!entry.read);
    write_state(&run, &root, "Bio/digests/2026-01-01.md", 0.95).unwrap();
    assert!(read_state(&run, &root)["Bio/digests/2026-01-01.md"].read);
}

#[test]
fn a_fraction_is_kept_between_zero_and_one_and_a_date_is_written_in_rfc_3339() {
    let run = start();
    let root = library(&run, "lib");
    write_state(&run, &root, "Bio/digests/a.md", 7.0).unwrap();
    write_state(&run, &root, "Chem/digests/a.md", -3.0).unwrap();
    let state = read_state(&run, &root);
    assert_eq!(state["Bio/digests/a.md"].fraction, 1.0);
    assert_eq!(state["Chem/digests/a.md"].fraction, 0.0);
    for entry in state.values() {
        assert!(
            chrono_like(&entry.last_opened),
            "not RFC 3339: {}",
            entry.last_opened
        );
    }
}

/// `YYYY-MM-DDThh:mm:ss` followed by `Z` or an offset, and nothing else is checked.
fn chrono_like(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && (text.ends_with('Z') || text[19..].contains(['+', '-']))
}

#[test]
fn a_digest_path_that_is_not_one_of_the_library_s_is_refused_before_anything_is_written() {
    let run = start();
    let root = library(&run, "lib");
    for digest in [
        "",
        UP_FILE,
        UP_DIGEST,
        ABS_DIGEST,
        "Bio/a.md",
        "Bio/digests/a.txt",
        "Bio/digests/sub/a.md",
        "a\0b",
    ] {
        let error = write_state(&run, &root, digest, 0.5).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{digest:?}");
    }
    assert!(!root.join(".arbor").exists());
}

#[test]
fn a_library_that_is_not_there_gives_not_found_for_every_digest_function() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let expected = format!("Library folder not found: {}", missing.display());
    let errors = [
        digests(&run, &missing, "Bio").unwrap_err(),
        markdown(&run, &missing, "a.md").unwrap_err(),
        study(&run, &missing, "Bio", "f.json").unwrap_err(),
        stale(&run, &missing, "Bio", "flashcards").unwrap_err(),
        read_reading_state(
            &run.core,
            ReadReadingStateArgs {
                root: text(&missing),
            },
        )
        .unwrap_err(),
        write_state(&run, &missing, "Bio/digests/a.md", 0.5).unwrap_err(),
    ];
    for error in errors {
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::NotFound, expected.as_str())
        );
    }
    assert!(!missing.exists());
    let _ = fs::metadata(&missing);
}
