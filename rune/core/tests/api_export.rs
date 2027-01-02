//! Tests for `arbor_core::api::export::anki` (RFC D15, B68).

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;

use arbor_core::api::export::{anki, AnkiArgs};
use arbor_core::ErrorKind;

use api_support::{library, outside, put, text};
use core_support::Setup;

#[test]
fn exports_tsv_sanitizing_tabs_and_newlines_and_joining_tags() {
    let run = Setup::new().start();
    let root = library(&run, "export_ok");
    common::assert_library_is_scratch(&run.scratch, &root);
    let out = outside(&run);
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{
            "schema_version": 1,
            "course": "Bio",
            "cards": [
                {"id": "fc_1", "front": "What is\tATP?", "back": "Line 1\nLine 2\r\nDone", "tags": ["bio", "cells"]},
                {"id": "fc_2", "front": "Simple", "back": "Answer", "tags": []}
            ]
        }"#,
    );

    let res = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Bio".into(),
            dir: text(&out),
        },
    )
    .expect("export succeeds");

    assert_eq!(res.count, 2);
    assert_eq!(res.path, out.join("anki-export.tsv"));
    let body = fs::read_to_string(&res.path).unwrap();
    assert_eq!(
        body,
        "What is ATP?\tLine 1 Line 2  Done\tbio cells\nSimple\tAnswer\t"
    );
}

#[test]
fn empty_or_missing_deck_refuses_and_writes_nothing() {
    let run = Setup::new().start();
    let root = library(&run, "export_empty");
    let out = outside(&run);

    // Missing flashcards.json (Chem has no study dir)
    let err = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Chem".into(),
            dir: text(&out),
        },
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert_eq!(err.message, "This class has no cards to export.");
    assert!(!out.join("anki-export.tsv").exists());

    // Empty cards array
    put(
        &root,
        "Chem/study/flashcards.json",
        r#"{"schema_version": 1, "course": "Chem", "cards": []}"#,
    );
    let err = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Chem".into(),
            dir: text(&out),
        },
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert_eq!(err.message, "This class has no cards to export.");
    assert!(!out.join("anki-export.tsv").exists());
}

#[test]
fn relative_dir_is_rejected_without_writing() {
    let run = Setup::new().start();
    let root = library(&run, "export_rel");

    let err = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Bio".into(),
            dir: "relative/dir".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert_eq!(err.message, "Export folder must be an absolute path.");
}

#[test]
fn overwrites_existing_file_and_replaces_symlink_without_following() {
    let run = Setup::new().start();
    let root = library(&run, "export_symlink");
    let out = outside(&run);
    let target = out.join("do-not-touch.txt");
    fs::write(&target, "ORIGINAL").unwrap();
    let dest = out.join("anki-export.tsv");
    symlink(&target, &dest).unwrap();

    let res = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Bio".into(),
            dir: text(&out),
        },
    )
    .expect("export replaces symlink");

    assert_eq!(res.path, dest);
    assert_eq!(res.count, 1);
    assert!(!fs::symlink_metadata(&dest)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), "ORIGINAL");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "Q\tA\tx");

    // Overwrite again with updated cards
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{"schema_version": 1, "course": "Bio", "cards": [{"id": "fc_2", "front": "Q2", "back": "A2"}]}"#,
    );
    let res2 = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Bio".into(),
            dir: text(&out),
        },
    )
    .expect("overwrite succeeds");
    assert_eq!(res2.count, 1);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "Q2\tA2\t");
}

#[test]
fn missing_output_folder_returns_io_error_with_no_leftover_temp_files() {
    let run = Setup::new().start();
    let root = library(&run, "export_missing_dir");
    let missing = outside(&run).join("no-such-folder");

    let err = anki(
        &run.core,
        AnkiArgs {
            root: text(&root),
            course: "Bio".into(),
            dir: text(&missing),
        },
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Io);
    assert!(!err.message.is_empty());
}
