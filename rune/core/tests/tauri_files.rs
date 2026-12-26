//! The files a library keeps for its members, compared with the ones v0.6.3 made (the fixtures in
//! `tests/fixtures/tauri`, see `PROVENANCE.txt` there). Core runs the steps the fixtures were
//! made with and the result is compared byte for byte, with only what differs from run to run
//! (the time of a write, the random part of a thread id) written over. A changed key order, a
//! changed line shape, a missing final newline or a different file name is a difference.
//!
//! The libraries here are made with `library_in`; the one database test copies the fixture
//! database into a library of its own before anything opens it, so the fixture is never opened.

mod common;

use std::fs;
use std::path::Path;

use arbor_core::chat_threads::ChatThreads;
use arbor_core::course_meta::read_course_meta;
use arbor_core::db::{db_path, with_connection};
use arbor_core::events::JobStatus;
use arbor_core::job_rows::RowStatus;
use arbor_core::job_trigger::JobTrigger;
use arbor_core::reading_state::ReadingState;
use arbor_core::search::search_documents;
use arbor_core::usage_log::usage_summary_at;
use arbor_core::JobRows;
use chrono::{DateTime, Utc};
use common::files::{tauri_fixture, tree, Lib};
use common::{capture_log, fixed_clock, library_in, Scratch};
use serde_json::{json, Value};

fn lib() -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    Lib::init(scratch, root)
}

fn chats(lib: &Lib) -> ChatThreads<'_> {
    ChatThreads {
        names: &lib.git,
        clock: &lib.clock,
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// ---- what differs from run to run ------------------------------------------------------------

/// Replaces every stretch of `text` that fits `shape` with what `rewrite` makes of it. In a shape,
/// `#` is a digit, `^` a lower-case hex digit and any other character is itself.
fn mask(text: &str, shape: &str, rewrite: impl Fn(&str) -> String) -> String {
    let shape: Vec<char> = shape.chars().collect();
    let chars: Vec<char> = text.chars().collect();
    let fits = |at: usize| {
        at + shape.len() <= chars.len()
            && shape.iter().enumerate().all(|(i, s)| match s {
                '#' => chars[at + i].is_ascii_digit(),
                '^' => chars[at + i].is_ascii_digit() || ('a'..='f').contains(&chars[at + i]),
                other => chars[at + i] == *other,
            })
    };
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        if fits(at) {
            let found: String = chars[at..at + shape.len()].iter().collect();
            out.push_str(&rewrite(&found));
            at += shape.len();
        } else {
            out.push(chars[at]);
            at += 1;
        }
    }
    out
}

const THREAD_ID: &str = "t-########T######Z-^^^^^^";
const STAMP_WITH_FRACTION: &str = "####-##-##T##:##:##.###Z";
const STAMP: &str = "####-##-##T##:##:##Z";

/// A thread id made now: its time and its random part are both this run's.
fn mask_new_ids(text: &str) -> String {
    mask(text, THREAD_ID, |_| "t-<id>".to_string())
}

/// A thread id made from a time a line carries: only its random part is this run's.
fn mask_random_part(text: &str) -> String {
    mask(text, THREAD_ID, |id| {
        format!("{}<random>", &id[..id.len() - 6])
    })
}

fn mask_write_times(text: &str) -> String {
    mask(text, STAMP_WITH_FRACTION, |_| "<time>".to_string())
}

/// Everything in a class's chat folder that v0.6.3 would have made differently if Core did:
/// the file names, the index as written, every thread file in the order the index lists them.
fn chat_folder(folder: &Path, whole_id: bool) -> String {
    let masked = |text: &str| {
        let text = if whole_id {
            mask_new_ids(text)
        } else {
            mask_random_part(text)
        };
        mask_write_times(&text)
    };
    let index_text = read(&folder.join("index.json"));
    let index: Value = serde_json::from_str(&index_text).unwrap();
    let mut out = format!("[names]\n{}\n", masked(&tree(folder).join("\n")));
    out.push_str(&format!("[index]\n{}\n", masked(&index_text)));
    for thread in index["threads"].as_array().unwrap() {
        let id = thread["id"].as_str().unwrap();
        let file = folder.join(format!("{id}.jsonl"));
        if file.is_file() {
            out.push_str(&format!("[{}]\n{}\n", masked(id), read(&file)));
        }
    }
    out
}

// ---- the steps the fixtures were made with ---------------------------------------------------

fn replay_chats(lib: &Lib) {
    let chats = chats(lib);
    let root = &lib.root;
    let t1 = chats.create(root, "Biology", "ask").unwrap();
    let t2 = chats.create(root, "Biology", "explain").unwrap();
    let t3 = chats.create(root, "Biology", "ask").unwrap();
    let t4 = chats.create(root, "Biology", "ask").unwrap();
    let long_q = "Why does the sodium potassium pump matter so much for the resting membrane potential of a neuron in the brain";
    chats
        .append(
            root,
            "Biology",
            &t1.id,
            &[
                json!({"ts":"2026-12-01T10:00:00Z","role":"user","mode":"ask","content":long_q}),
                json!({"ts":"2026-12-01T10:00:05Z","role":"assistant","mode":"ask","content":"Because it keeps the gradient — ½ the ATP of a neuron goes there. 神経 ✓",
                       "sources":[{"path":"Biology/digests/2026-11-30.md","heading":"Ion pumps","pages":{"from":3,"to":5}}],
                       "usage":{"output_tokens":120,"input_tokens":2048}}),
            ],
        )
        .unwrap();
    chats
        .append(
            root,
            "Biology",
            &t1.id,
            &[
                json!({"role":"user","ts":"2026-12-01T10:05:00Z","content":"  Short\n follow-up  ","mode":"ask","focus":{"text":"ATP","heading":null,"digest":"Biology/digests/2026-11-30.md"}}),
            ],
        )
        .unwrap();
    chats
        .append(
            root,
            "Biology",
            &t2.id,
            &[
                json!({"ts":"2026-12-02T09:00:00Z","role":"user","mode":"explain","content":"Explain osmosis"}),
                json!({"ts":"2026-12-02T09:00:03Z","role":"assistant","mode":"explain","content":"Water moves toward higher solute concentration.","citations":[{"id":"c1","quote":"water \"moves\""}]}),
            ],
        )
        .unwrap();
    chats
        .rename(root, "Biology", &t3.id, &format!("  {}  ", "T".repeat(120)))
        .unwrap();
    chats.set_mode(root, "Biology", &t4.id, "explain").unwrap();
    let scoped = chats.create(root, ".library", "ask").unwrap();
    chats
        .append(
            root,
            ".library",
            &scoped.id,
            &[json!({"ts":"2026-12-03T08:00:00Z","role":"user","mode":"ask","content":"What do my classes cover?"})],
        )
        .unwrap();
}

/// A class's chats as one file with session markers, as a version before threads kept them: the
/// file v0.6.3 set aside as `.migrated` is that file as it was.
fn legacy_class_file() -> String {
    read(&fixture_chat("Chemistry.jsonl.migrated"))
}

fn replay_legacy_chats(lib: &Lib) {
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    fs::write(chat.join("Chemistry.jsonl"), legacy_class_file()).unwrap();
    let old = lib.root.join(".arbor").join("chat");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("Physics.jsonl"), legacy_class_file()).unwrap();
    assert_eq!(chats(lib).list(&lib.root, "Chemistry").unwrap().len(), 2);
    assert_eq!(chats(lib).list(&lib.root, "Physics").unwrap().len(), 2);
}

fn replay_reading_state(lib: &Lib) {
    let state = ReadingState {
        names: &lib.git,
        clock: &lib.clock,
    };
    let root = &lib.root;
    for (digest, fraction) in [
        ("Biology/digests/2026-11-30.md", 0.4),
        ("Biology/digests/2026-12-01.md", 0.95),
        ("Chemistry/digests/week1.md", 1.5),
        ("Chemistry/digests/week2.md", -0.2),
        ("Biology/digests/2026-11-30.md", 0.2),
        ("Biology/digests/2026-12-02.md", 0.1),
    ] {
        state.write(root, digest, fraction).unwrap();
    }
    assert!(state.remove(root, "Biology/digests/2026-12-02.md").unwrap());
}

fn fixture_chat(class: &str) -> std::path::PathBuf {
    tauri_fixture("library/.arbor/users/member@example.com/chat").join(class)
}

// ---- the comparisons -----------------------------------------------------------------------

#[test]
fn chat_threads_are_written_as_v063_wrote_them() {
    let lib = lib();
    replay_chats(&lib);
    for class in ["Biology", ".library"] {
        assert_eq!(
            chat_folder(&lib.chat_dir(class), true),
            chat_folder(&fixture_chat(class), true),
            "{class}"
        );
    }
}

#[test]
fn a_legacy_class_file_is_split_and_set_aside_as_v063_did() {
    let lib = lib();
    replay_legacy_chats(&lib);
    for class in ["Chemistry", "Physics"] {
        assert_eq!(
            chat_folder(&lib.chat_dir(class), false),
            chat_folder(&fixture_chat(class), false),
            "{class}"
        );
        let set_aside = format!("{class}.jsonl.migrated");
        assert_eq!(
            read(&lib.user_dir().join("chat").join(&set_aside)),
            read(&fixture_chat(&set_aside)),
            "{set_aside}"
        );
    }
    // The file of the old folder stays there as `.bak`, with what it had.
    assert_eq!(
        read(&lib.root.join(".arbor/chat/Physics.jsonl.bak")),
        read(&tauri_fixture("library/.arbor/chat/Physics.jsonl.bak"))
    );
    assert!(!lib.root.join(".arbor/chat/Physics.jsonl").exists());
}

#[test]
fn the_files_of_a_library_are_the_same_set_as_v063_made() {
    let lib = lib();
    replay_chats(&lib);
    replay_legacy_chats(&lib);
    replay_reading_state(&lib);
    let masked = |names: Vec<String>| -> Vec<String> {
        let mut names: Vec<String> = names
            .into_iter()
            .map(|name| mask_write_times(&mask_new_ids(&name)))
            .collect();
        names.sort();
        names
    };
    let made = masked(tree(&lib.root.join(".arbor")));
    // Made by the worker (courses, provider calls) or the database: not by these writers.
    let expected = masked(
        tree(&tauri_fixture("library/.arbor"))
            .into_iter()
            .filter(|name| {
                !name.ends_with("courses.json") && !name.ends_with("provider_calls.jsonl")
            })
            .collect(),
    );
    assert_eq!(made, expected);
}

#[test]
fn reading_state_is_written_as_v063_wrote_it() {
    let lib = lib();
    replay_reading_state(&lib);
    let made = read(&lib.local_dir().join("reading.json"));
    let theirs = read(&tauri_fixture(
        "library/.arbor/users/member@example.com/local/reading.json",
    ));
    // v0.6.3 kept the entries in the order a hash map gave, which differs from run to run: the
    // same entries are compared as maps, and the text as it is when they are in key order
    // (the order Core writes, and the order this fixture happens to be in).
    let made_value: Value = serde_json::from_str(&mask(&made, STAMP, |_| "<time>".into())).unwrap();
    let their_value: Value =
        serde_json::from_str(&mask(&theirs, STAMP, |_| "<time>".into())).unwrap();
    assert_eq!(made_value, their_value);
    assert_eq!(
        mask(&made, STAMP, |_| "<time>".into()),
        mask(&theirs, STAMP, |_| "<time>".into())
    );
    assert!(made.ends_with("}\n") && !made.ends_with("\n\n"));
}

#[test]
fn class_settings_made_by_the_worker_read_as_v063_read_them() {
    let lib = lib();
    fs::create_dir_all(lib.root.join(".arbor")).unwrap();
    fs::write(
        lib.root.join(".arbor").join("courses.json"),
        read(&tauri_fixture("library/.arbor/courses.json")),
    )
    .unwrap();
    let read_back = read_course_meta(&lib.root).unwrap();
    let theirs: Value =
        serde_json::from_str(&read(&tauri_fixture("course-meta-read.json"))).unwrap();
    assert_eq!(read_back, theirs);
    assert_eq!(
        serde_json::to_string_pretty(&read_back).unwrap(),
        read(&tauri_fixture("course-meta-read.json")),
        "the keys come in the order v0.6.3 gave them"
    );
}

#[test]
fn the_usage_summary_of_the_workers_log_is_what_v063_made_of_it() {
    let lib = lib();
    fs::create_dir_all(lib.local_dir()).unwrap();
    fs::write(
        lib.local_dir().join("provider_calls.jsonl"),
        read(&tauri_fixture(
            "library/.arbor/users/member@example.com/local/provider_calls.jsonl",
        )),
    )
    .unwrap();
    let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-26T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let summary = usage_summary_at(&lib.git, &lib.root, 7, now).unwrap();
    assert_eq!(
        serde_json::to_string_pretty(&summary).unwrap(),
        read(&tauri_fixture("usage-summary.json"))
    );
}

#[test]
fn the_jobs_database_v063_left_reads_and_takes_new_rows() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    // A copy, before anything opens it: the fixture itself is never opened.
    fs::create_dir_all(db_path(&root).parent().unwrap()).unwrap();
    fs::copy(tauri_fixture("jobs-v063.sqlite"), db_path(&root)).unwrap();
    let (log, _lines) = capture_log();
    let rows = JobRows::new(log.clone(), fixed_clock());

    let listed = rows.list(&root, 50).unwrap();
    let find = |status: &str| {
        listed
            .iter()
            .find(|row| row.status == status)
            .unwrap_or_else(|| panic!("a {status} row"))
            .clone()
    };
    assert_eq!(listed.len(), 5);
    let done = find("succeeded");
    assert_eq!(done.trigger_kind, "study");
    assert_eq!(done.model_id.as_deref(), Some("grok-test"));
    assert_eq!(done.course.as_deref(), Some("Biology"));
    assert_eq!(done.exit_code, Some(0));
    assert!(done.finished_at.is_some());
    let failed = find("failed");
    assert_eq!(failed.error_summary.as_deref(), Some("boom"));
    assert_eq!(failed.exit_code, Some(1));
    assert_eq!(find("queued").finished_at, None);
    assert_eq!(find("running").trigger_kind, "watch");
    assert_eq!(find("cancelled").trigger_kind, "manual");

    let lines: Vec<String> = rows
        .events(&root, &done.id)
        .unwrap()
        .into_iter()
        .map(|event| event.line)
        .collect();
    assert_eq!(
        lines,
        [
            r#"{"type":"progress","message":"Cards: 12"}"#,
            r#"{"type":"done"}"#
        ]
    );

    // A row Core makes sits beside the old ones, in the same shape.
    let id = rows
        .create(
            &root,
            JobTrigger::Manual,
            "claude-test",
            "{}",
            RowStatus::Running,
        )
        .unwrap();
    rows.append_event(&root, id.as_str(), r#"{"type":"done"}"#)
        .unwrap();
    rows.finish(&root, id.as_str(), JobStatus::Succeeded, 0, None)
        .unwrap();
    assert_eq!(rows.list(&root, 50).unwrap().len(), 6);
    let theirs = &done.id;
    let ours = id.as_str().to_string();
    assert!(ours.starts_with("job-") && theirs.starts_with("job-"));
    assert!(ours[4..].chars().all(|c| c.is_ascii_hexdigit()));

    // The search table is v0.6.3's: empty, and takes the row the indexer writes.
    assert!(search_documents(&root, &log, "osmosis", 5)
        .unwrap()
        .is_empty());
    with_connection(&root, &log, |conn| {
        conn.execute(
            "INSERT INTO search_index (course, path, kind, title, body, page_range, source_path)
             VALUES ('Biology', 'Biology/digests/a.md', 'digest', 'Cells', 'osmosis moves water', NULL, NULL)",
            [],
        )
        .map_err(|e| arbor_core::ApiError::io(e.to_string()))?;
        Ok(())
    })
    .unwrap();
    let hits = search_documents(&root, &log, "osmosis", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "Biology/digests/a.md");
}

// ---- the comparison itself fails when the files differ -------------------------------------

/// The fixture's class folder copied into a library of the test, to be changed there.
fn copy_of_fixture(lib: &Lib, class: &str) -> std::path::PathBuf {
    let to = lib.scratch.dir.path().join("copy").join(class);
    fs::create_dir_all(&to).unwrap();
    for name in tree(&fixture_chat(class)) {
        fs::copy(fixture_chat(class).join(&name), to.join(&name)).unwrap();
    }
    to
}

#[test]
fn the_comparison_sees_a_changed_key_order_and_a_changed_line_shape() {
    let lib = lib();
    let copy = copy_of_fixture(&lib, "Biology");
    let original = chat_folder(&fixture_chat("Biology"), true);
    assert_eq!(
        chat_folder(&copy, true),
        original,
        "an exact copy is the same"
    );

    // The keys of each thread of the index in another order.
    let index = read(&copy.join("index.json"));
    fs::write(
        copy.join("index.json"),
        index.replace(r#"{"id":"#, r#"{"mode":"ask","id":"#),
    )
    .unwrap();
    assert_ne!(chat_folder(&copy, true), original, "key order of the index");
    fs::write(copy.join("index.json"), &index).unwrap();
    assert_eq!(chat_folder(&copy, true), original);

    // The index with a newline at its end.
    fs::write(copy.join("index.json"), format!("{index}\n")).unwrap();
    assert_ne!(
        chat_folder(&copy, true),
        original,
        "a final newline of the index"
    );
    fs::write(copy.join("index.json"), &index).unwrap();

    // A thread line with its keys in the order they were given, and one with no newline at its end.
    let file = copy.join("t-20261225T131650Z-10750a.jsonl");
    let lines = read(&file);
    let given_order = r#"{"ts":"2026-12-02T09:00:00Z","role":"user","mode":"explain","content":"Explain osmosis"}"#;
    let second = lines.lines().nth(1).unwrap();
    fs::write(&file, format!("{given_order}\n{second}\n")).unwrap();
    assert_ne!(chat_folder(&copy, true), original, "key order of a line");
    fs::write(&file, lines.trim_end()).unwrap();
    assert_ne!(chat_folder(&copy, true), original, "a missing newline");
    fs::write(&file, &lines).unwrap();

    // A file with another name.
    fs::rename(&file, file.with_file_name("t-20261225T131650Z-10750a.json")).unwrap();
    assert_ne!(chat_folder(&copy, true), original, "a file name");
}
