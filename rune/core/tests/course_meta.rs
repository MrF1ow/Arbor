//! Class settings: the ported v0.6.3 tests, and the file as the worker writes it. Every library is
//! made with `library_in`.

mod common;

use std::fs;

use arbor_core::course_meta::{course_meta_fields_for_command, read_course_meta};
use arbor_core::ErrorKind;
use common::files::Lib;
use common::{library_in, Scratch};
use serde_json::{json, Map, Value};

fn lib() -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    Lib::init(scratch, root)
}

fn write_courses(lib: &Lib, bytes: &[u8]) {
    let dir = lib.root.join(".arbor");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("courses.json"), bytes).unwrap();
}

#[test]
fn corrupt_file_reads_empty() {
    let lib = lib();
    write_courses(&lib, b"{not json");
    assert_eq!(read_course_meta(&lib.root).unwrap(), json!({}));
    assert_eq!(
        fs::read(lib.root.join(".arbor/courses.json")).unwrap(),
        b"{not json",
        "never repaired"
    );
}

#[test]
fn non_object_json_reads_empty_courses() {
    let lib = lib();
    write_courses(&lib, b"[]");
    assert_eq!(read_course_meta(&lib.root).unwrap(), json!({}));
}

#[test]
fn fields_json_sends_only_exam_date_when_only_exam_date_given() {
    let text = course_meta_fields_for_command(None, None, Some("2026-12-01"), None).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.get("exam_date"), Some(&json!("2026-12-01")));
    assert!(parsed.get("icon").is_none());
    assert!(parsed.get("color").is_none());
}

#[test]
fn fields_json_icon_color_when_frontend_shape() {
    let text = course_meta_fields_for_command(Some("leaf"), None, None, None).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.get("icon"), Some(&json!("leaf")));
    assert!(parsed.get("color").unwrap().is_null());
    assert!(parsed.get("exam_date").is_none());
    // Compact, keys in alphabetical order, as v0.6.3 made it.
    assert_eq!(text, r#"{"color":null,"icon":"leaf"}"#);
}

#[test]
fn fields_json_clears_exam_date_with_empty_string() {
    let text = course_meta_fields_for_command(None, None, Some(""), None).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.get("exam_date"), Some(&json!("")));
}

#[test]
fn fields_json_clears_units_with_empty_object() {
    let empty = Map::new();
    let text = course_meta_fields_for_command(None, None, None, Some(&empty)).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.get("units"), Some(&json!({})));
}

#[test]
fn a_missing_file_or_one_without_courses_reads_empty_and_one_that_is_there_is_read() {
    let lib = lib();
    assert_eq!(read_course_meta(&lib.root).unwrap(), json!({}));
    write_courses(&lib, br#"{"version":1}"#);
    assert_eq!(read_course_meta(&lib.root).unwrap(), json!({}));
    write_courses(&lib, br#"{"version":1,"courses":"none"}"#);
    assert_eq!(read_course_meta(&lib.root).unwrap(), json!({}));
    write_courses(
        &lib,
        br#"{"version":1,"courses":{"Biology":{"icon":"leaf","color":null,"extra":[1]}},"future":true}"#,
    );
    assert_eq!(
        read_course_meta(&lib.root).unwrap(),
        json!({"Biology": {"icon": "leaf", "color": null, "extra": [1]}}),
        "fields of another version come through as written"
    );
}

#[test]
fn where_there_is_nothing_to_read_there_are_no_classes() {
    let lib = lib();
    let settings = lib.root.join(".arbor");
    fs::create_dir_all(&settings).unwrap();
    let file = settings.join("courses.json");
    std::os::unix::fs::symlink(settings.join("gone.json"), &file).unwrap();
    assert_eq!(
        read_course_meta(&lib.root).unwrap(),
        json!({}),
        "a link to nothing"
    );
    fs::remove_dir_all(&settings).unwrap();
    fs::write(&settings, "").unwrap();
    assert_eq!(
        read_course_meta(&lib.root).unwrap(),
        json!({}),
        "a file for a folder"
    );
    let missing = lib.root.join("no library");
    assert_eq!(read_course_meta(&missing).unwrap(), json!({}), "no library");
}

#[test]
fn a_file_that_leads_out_of_the_library_is_refused() {
    let lib = lib();
    let outside = lib.scratch.dir.path().join("elsewhere.json");
    fs::write(&outside, br#"{"courses":{"Secret":{}}}"#).unwrap();
    fs::create_dir_all(lib.root.join(".arbor")).unwrap();
    std::os::unix::fs::symlink(&outside, lib.root.join(".arbor").join("courses.json")).unwrap();
    let error = read_course_meta(&lib.root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(error.message, "Invalid path");
}
