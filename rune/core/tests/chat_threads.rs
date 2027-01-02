//! Chat threads: the ported v0.6.3 tests, and what the files do when a write fails. Every library
//! is made with `library_in` and has a git identity of its own (see `common::files`).

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::thread;

use arbor_core::chat_threads::{
    migrate_derived_file, normalize_stamp, title_from_user_message, validate_thread_id, ChatThreads,
};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use arbor_core::ErrorKind;
use common::files::{self, leftovers, names, Lib};
use common::{library_in, Scratch};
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

fn user(content: &str) -> Value {
    json!({"ts": "2026-10-17T12:00:00Z", "role": "user", "mode": "ask", "content": content})
}

fn jsonl_files(lib: &Lib, course: &str) -> Vec<String> {
    names(&lib.chat_dir(course))
        .into_iter()
        .filter(|name| name.ends_with(".jsonl"))
        .collect()
}

// ---- ported from v0.6.3 -------------------------------------------------------------------

#[test]
fn utc_now_rfc3339_parses_as_rfc3339() {
    let lib = lib();
    let created = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    for stamp in [&created.created_at, &created.updated_at] {
        assert!(
            chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
            "not RFC 3339: {stamp}"
        );
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(stamp.len(), "2026-12-23T10:11:12.345Z".len(), "{stamp}");
    }
}

#[test]
fn normalize_stamp_rewrites_only_the_old_form() {
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z.858"),
        "2026-11-15T02:44:14.858Z"
    );
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z.85"),
        "2026-11-15T02:44:14.85Z"
    );
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z.858123"),
        "2026-11-15T02:44:14.858123Z"
    );
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14.858Z"),
        "2026-11-15T02:44:14.858Z"
    );
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z"),
        "2026-11-15T02:44:14Z"
    );
    assert_eq!(normalize_stamp("garbage"), "garbage");
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z."),
        "2026-11-15T02:44:14Z."
    );
    assert_eq!(
        normalize_stamp("2026-11-15T02:44:14Z.8x"),
        "2026-11-15T02:44:14Z.8x"
    );
    assert_eq!(normalize_stamp(""), "");
}

fn four_threads_with_old_stamps() -> Value {
    // Old and good forms are mixed on purpose: a plain string compare would put every
    // "…SSZ.fff" stamp after every "…SS.fffZ" one, so this order needs normalising first.
    json!({
        "version": 1,
        "threads": [
            {"id": "t-20261115T020000Z-aaaaaa", "title": "oldest-bad", "mode": "ask",
             "created_at": "2026-11-15T02:00:00Z.100", "updated_at": "2026-11-15T02:00:00Z.100"},
            {"id": "t-20261115T020500Z-bbbbbb", "title": "newest-good", "mode": "ask",
             "created_at": "2026-11-15T02:05:00.000Z", "updated_at": "2026-11-15T02:05:00.000Z"},
            {"id": "t-20261115T020300Z-cccccc", "title": "middle-bad", "mode": "explain",
             "created_at": "2026-11-15T02:03:00Z.500", "updated_at": "2026-11-15T02:03:00Z.500"},
            {"id": "t-20261115T020100Z-dddddd", "title": "second-oldest-good", "mode": "ask",
             "created_at": "2026-11-15T02:01:00.250Z", "updated_at": "2026-11-15T02:01:00.250Z"},
        ],
    })
}

#[test]
fn list_heals_old_stamps_and_orders_by_real_time() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("index.json"),
        serde_json::to_vec(&four_threads_with_old_stamps()).unwrap(),
    )
    .unwrap();

    let listed = chats(&lib).list(&lib.root, "Biology").unwrap();
    let titles: Vec<&str> = listed.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "newest-good",
            "middle-bad",
            "second-oldest-good",
            "oldest-bad"
        ]
    );
    for t in &listed {
        assert!(chrono::DateTime::parse_from_rfc3339(&t.created_at).is_ok());
        assert!(chrono::DateTime::parse_from_rfc3339(&t.updated_at).is_ok());
    }
    assert_eq!(listed[1].updated_at, "2026-11-15T02:03:00.500Z");
    // The read path is read-only: the bad stamps stay on disk until the next write.
    let on_disk = fs::read_to_string(dir.join("index.json")).unwrap();
    assert!(on_disk.contains("Z.500"));
}

#[test]
fn writes_save_the_good_form_over_old_stamps() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    let index = json!({"version": 1, "threads": [
        {"id": "t-20261115T020000Z-aaaaaa", "title": "old", "mode": "ask",
         "created_at": "2026-11-15T02:00:00Z.100", "updated_at": "2026-11-15T02:00:00Z.100"}]});
    fs::write(dir.join("index.json"), serde_json::to_vec(&index).unwrap()).unwrap();

    chats(&lib).create(&lib.root, "Biology", "ask").unwrap();

    let on_disk = fs::read_to_string(dir.join("index.json")).unwrap();
    assert!(!on_disk.contains("Z."), "{on_disk}");
    assert!(on_disk.contains("2026-11-15T02:00:00.100Z"), "{on_disk}");
}

#[test]
fn title_from_user_message_collapses_and_truncates() {
    assert_eq!(title_from_user_message("  hello   world  "), "hello world");
    let long = "word ".repeat(20);
    let title = title_from_user_message(long.trim());
    assert!(title.chars().count() <= 61);
    assert!(title.ends_with('…'));
}

#[test]
fn a_title_is_cut_at_sixty_characters_or_at_the_last_word_that_ends_before_them() {
    // No space to cut at: exactly sixty characters, then the mark.
    assert_eq!(
        title_from_user_message(&"a".repeat(100)),
        format!("{}…", "a".repeat(60))
    );
    // Characters, not bytes.
    assert_eq!(
        title_from_user_message(&"é".repeat(70)),
        format!("{}…", "é".repeat(60))
    );
    // The sixtieth character is a space: the title ends at the word before it.
    assert_eq!(
        title_from_user_message(&"word ".repeat(20)),
        format!("{}word…", "word ".repeat(11))
    );
    // Sixty characters or fewer stay as they are.
    let sixty = format!("{}word", "word ".repeat(11));
    assert_eq!(sixty.chars().count(), 59);
    assert_eq!(title_from_user_message(&sixty), sixty);
    assert_eq!(title_from_user_message(&"b".repeat(60)), "b".repeat(60));
}

#[test]
fn create_append_title_and_updated_at() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    assert_eq!(created.title, "New chat");
    let updated = chats
        .append(&lib.root, "Biology", &created.id, &[user("What is ATP?")])
        .unwrap();
    assert_eq!(updated.title, "What is ATP?");
    assert!(updated.updated_at >= created.updated_at);
}

#[test]
fn list_orders_by_updated_at_desc() {
    let lib = lib();
    let chats = chats(&lib);
    let a = chats.create(&lib.root, "Biology", "ask").unwrap();
    let b = chats.create(&lib.root, "Biology", "explain").unwrap();
    chats
        .append(&lib.root, "Biology", &b.id, &[user("Bump b")])
        .unwrap();
    let listed = chats.list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, b.id);
    assert_eq!(listed[1].id, a.id);
}

#[test]
fn rename_validation() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    let blank = chats
        .rename(&lib.root, "Biology", &created.id, "   ")
        .unwrap_err();
    assert_eq!(blank.kind, ErrorKind::Invalid);
    assert_eq!(blank.message, "Title must be 1–120 characters");
    assert!(chats
        .rename(&lib.root, "Biology", &created.id, &"x".repeat(121))
        .is_err());
    let renamed = chats
        .rename(&lib.root, "Biology", &created.id, "  Membrane transport  ")
        .unwrap();
    assert_eq!(renamed.title, "Membrane transport");
}

#[test]
fn a_renamed_thread_and_one_with_a_new_mode_move_to_the_top_of_the_list() {
    let lib = lib();
    let chats = chats(&lib);
    let first = chats.create(&lib.root, "Biology", "ask").unwrap();
    let second = chats.create(&lib.root, "Biology", "ask").unwrap();
    let top = || chats.list(&lib.root, "Biology").unwrap()[0].id.clone();
    assert_eq!(top(), second.id);
    chats
        .rename(&lib.root, "Biology", &first.id, "Cells")
        .unwrap();
    assert_eq!(top(), first.id);
    chats
        .set_mode(&lib.root, "Biology", &second.id, "explain")
        .unwrap();
    assert_eq!(top(), second.id);
}

#[test]
fn delete_and_delete_all() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    chats.delete(&lib.root, "Biology", &created.id).unwrap();
    assert!(chats.list(&lib.root, "Biology").unwrap().is_empty());
    let again = chats.create(&lib.root, "Biology", "ask").unwrap();
    assert!(!again.id.is_empty());
    chats.delete_all(&lib.root, "Biology").unwrap();
    assert!(!lib.chat_dir("Biology").exists());
}

#[test]
fn library_chats_are_kept_apart_from_every_class() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, LIBRARY_CHAT_SCOPE, "ask").unwrap();
    let listed = chats.list(&lib.root, LIBRARY_CHAT_SCOPE).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, created.id);
    assert!(chats.list(&lib.root, "Biology").unwrap().is_empty());
    assert!(lib
        .chat_dir(LIBRARY_CHAT_SCOPE)
        .starts_with(lib.root.join(".arbor")));
    assert!(lib.chat_dir(LIBRARY_CHAT_SCOPE).is_dir());
    assert!(!lib.root.join(LIBRARY_CHAT_SCOPE).exists());
}

#[test]
fn invalid_thread_ids_rejected() {
    let lib = lib();
    let chats = chats(&lib);
    for bad in [
        files::UP_ESCAPE,
        "t-20261017T120000Z-abc",
        "t-20261017T120000Z-ABCDEF",
        "not-a-thread",
    ] {
        let error = chats.read(&lib.root, "Biology", bad).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad}");
        assert_eq!(error.message, "Invalid thread id");
    }
    for bad in [files::UP_FILE, "foo/bar", files::ABSOLUTE, "study"] {
        assert_eq!(
            chats.list(&lib.root, bad).unwrap_err().kind,
            ErrorKind::Invalid,
            "{bad}"
        );
    }
}

fn legacy_session_file() -> String {
    let lines = [
        json!({"ts":"2026-10-17T10:00:00Z","role":"session","content":""}),
        json!({"ts":"2026-10-17T10:00:01Z","role":"note","content":"orphan"}),
        json!({"ts":"2026-10-17T11:00:00Z","role":"session","content":""}),
        json!({"ts":"2026-10-17T11:00:01Z","role":"user","mode":"quiz","content":"Quiz mode question"}),
        json!({"ts":"2026-10-17T11:00:02Z","role":"assistant","mode":"quiz","content":"Quiz answer"}),
        json!({"ts":"2026-10-17T12:00:00Z","role":"session","content":""}),
        json!({"ts":"2026-10-17T12:00:01Z","role":"user","mode":"explain","content":"Normal explain question"}),
        json!({"ts":"2026-10-17T12:00:02Z","role":"assistant","mode":"explain","content":"Normal answer"}),
    ];
    lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
}

#[test]
fn migration_splits_legacy_file() {
    let lib = lib();
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    let legacy = chat.join("Biology.jsonl");
    fs::write(&legacy, legacy_session_file()).unwrap();

    let chats = chats(&lib);
    let listed = chats.list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 2);
    let titles: Vec<_> = listed.iter().map(|t| t.title.as_str()).collect();
    assert!(titles.contains(&"Quiz mode question"));
    assert!(titles.contains(&"Normal explain question"));
    let explain = listed
        .iter()
        .find(|t| t.title == "Normal explain question")
        .unwrap();
    assert_eq!(explain.mode, "explain");
    let quiz = listed
        .iter()
        .find(|t| t.title == "Quiz mode question")
        .unwrap();
    assert_eq!(quiz.mode, "ask");
    assert!(chat.join("Biology.jsonl.migrated").is_file());
    assert!(!legacy.is_file());
    assert_eq!(chats.list(&lib.root, "Biology").unwrap().len(), 2);
}

#[test]
fn migration_renames_legacy_when_index_already_exists() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    let legacy = lib.user_dir().join("chat").join("Biology.jsonl");
    fs::write(&legacy, "{\"role\":\"session\"}\n").unwrap();
    fs::write(dir.join("index.json"), r#"{"version":1,"threads":[]}"#).unwrap();

    chats(&lib).list(&lib.root, "Biology").unwrap();
    assert!(!legacy.is_file());
    assert!(legacy.with_file_name("Biology.jsonl.migrated").is_file());
}

#[test]
fn migration_retry_does_not_duplicate_orphan_thread_files() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    let legacy = lib.user_dir().join("chat").join("Biology.jsonl");
    fs::write(
        &legacy,
        concat!(
            "{\"ts\":\"2026-10-17T10:00:00Z\",\"role\":\"session\"}\n",
            "{\"ts\":\"2026-10-17T10:00:01Z\",\"role\":\"user\",\"mode\":\"ask\",\"content\":\"One\"}\n",
            "{\"ts\":\"2026-10-17T10:00:02Z\",\"role\":\"assistant\",\"mode\":\"ask\",\"content\":\"A\"}\n",
        ),
    )
    .unwrap();
    fs::write(
        dir.join("t-20261017T100001Z-dead01.jsonl"),
        "{\"role\":\"user\",\"content\":\"orphan\"}\n",
    )
    .unwrap();

    let listed = chats(&lib).list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "One");
    assert_eq!(jsonl_files(&lib, "Biology").len(), 1);
}

// ---- the file formats --------------------------------------------------------------------

#[test]
fn a_line_is_written_compact_with_its_keys_in_order_at_every_depth() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    let line = json!({
        "ts": "2026-12-01T10:00:00Z", "role": "assistant", "mode": "ask", "content": "神経 ✓",
        "sources": [{"path": "p", "heading": "h", "pages": {"to": 5, "from": 3}}],
    });
    chats
        .append(&lib.root, "Biology", &created.id, &[line])
        .unwrap();
    let text = fs::read_to_string(
        lib.chat_dir("Biology")
            .join(format!("{}.jsonl", created.id)),
    )
    .unwrap();
    assert_eq!(
        text,
        "{\"content\":\"神経 ✓\",\"mode\":\"ask\",\"role\":\"assistant\",\
         \"sources\":[{\"heading\":\"h\",\"pages\":{\"from\":3,\"to\":5},\"path\":\"p\"}],\
         \"ts\":\"2026-12-01T10:00:00Z\"}\n"
    );
    // The index is compact, in the order of its fields, with no final newline.
    let index = fs::read_to_string(lib.chat_dir("Biology").join("index.json")).unwrap();
    assert!(
        index.starts_with("{\"version\":1,\"threads\":[{\"id\":\"t-"),
        "{index}"
    );
    assert!(
        index.contains("\",\"title\":\"") && index.contains("\",\"mode\":\"ask\",\"created_at\":")
    );
    assert!(!index.ends_with('\n'));
}

#[test]
fn reading_gives_the_lines_that_parse_and_leaves_the_file_alone() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    let path = lib
        .chat_dir("Biology")
        .join(format!("{}.jsonl", created.id));
    fs::write(
        &path,
        "{\"role\":\"user\",\"content\":\"a\"}\nnot json\n\n{\"role\":\"assistant\"}\n",
    )
    .unwrap();
    let before = fs::read(&path).unwrap();
    let lines = chats.read(&lib.root, "Biology", &created.id).unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        fs::read(&path).unwrap(),
        before,
        "a bad line is skipped, never removed"
    );
    // A thread with no file reads as no lines.
    fs::remove_file(&path).unwrap();
    assert!(chats
        .read(&lib.root, "Biology", &created.id)
        .unwrap()
        .is_empty());
}

#[test]
fn an_index_that_does_not_parse_fails_the_call_and_is_not_repaired() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.json"), "{not json").unwrap();
    let chats = chats(&lib);
    for result in [
        chats.list(&lib.root, "Biology").map(|_| ()),
        chats.create(&lib.root, "Biology", "ask").map(|_| ()),
    ] {
        assert_eq!(result.unwrap_err().kind, ErrorKind::Io);
    }
    assert_eq!(
        fs::read_to_string(dir.join("index.json")).unwrap(),
        "{not json"
    );
    assert!(leftovers(&dir).is_empty());
}

#[test]
fn an_index_field_of_the_wrong_type_makes_the_file_corrupt() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.json"), r#"{"version":"1","threads":[]}"#).unwrap();
    assert_eq!(
        chats(&lib).list(&lib.root, "Biology").unwrap_err().kind,
        ErrorKind::Io
    );
}

#[test]
fn unknown_index_fields_are_dropped_by_the_next_write_and_a_newer_version_is_kept() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("index.json"),
        r#"{"version":2,"extra":true,"threads":[{"id":"t-20261115T020000Z-aaaaaa","title":"x","mode":"ask","created_at":"a","updated_at":"b","pinned":true}]}"#,
    )
    .unwrap();
    let chats = chats(&lib);
    assert_eq!(chats.list(&lib.root, "Biology").unwrap().len(), 1);
    chats.create(&lib.root, "Biology", "ask").unwrap();
    let written: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("index.json")).unwrap()).unwrap();
    assert_eq!(written["version"], 2);
    assert!(written.get("extra").is_none());
    assert!(written["threads"][0].get("pinned").is_none());
}

#[test]
fn thread_ids_are_checked_to_the_letter() {
    for good in ["t-20261017T120000Z-abc123", "t-20261017T120000Z-000000"] {
        assert!(validate_thread_id(good).is_ok(), "{good}");
    }
    for bad in [
        "",
        "t-20261017T120000Z-abc12",
        "t-20261017T120000Z-abc1234",
        "t-20261017T120000Z-abcdeF",
        "t-20261017T120000Z-abcdeg",
        "t-20261017T120000Y-abc123",
        "t-2026101ZT120000Z-abc123",
        "x-20261017T120000Z-abc123",
        "t-20261017T12000ZZ-abc123",
        "t-20261017_120000Z-abc123",
        "t-20261017T120000Z_abc123",
    ] {
        assert_eq!(
            validate_thread_id(bad).unwrap_err().kind,
            ErrorKind::Invalid,
            "{bad}"
        );
    }
}

#[test]
fn a_missing_thread_is_not_found_and_a_refused_argument_is_invalid() {
    let lib = lib();
    let chats = chats(&lib);
    let missing = "t-20261017T120000Z-abc123";
    for error in [
        chats
            .append(&lib.root, "Biology", missing, &[user("x")])
            .unwrap_err(),
        chats
            .rename(&lib.root, "Biology", missing, "x")
            .unwrap_err(),
        chats
            .set_mode(&lib.root, "Biology", missing, "ask")
            .unwrap_err(),
        chats.delete(&lib.root, "Biology", missing).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert_eq!(error.message, "Thread not found");
    }
    assert_eq!(
        chats
            .create(&lib.root, "Biology", "quiz")
            .unwrap_err()
            .message,
        "Invalid chat mode: quiz"
    );
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    let note = json!({"role": "note", "content": "x"});
    assert_eq!(
        chats
            .append(&lib.root, "Biology", &created.id, &[note])
            .unwrap_err()
            .message,
        "Invalid chat line role: note"
    );
    assert_eq!(
        chats
            .append(
                &lib.root,
                "Biology",
                &created.id,
                &[json!({"content": "x"})]
            )
            .unwrap_err()
            .message,
        "Chat line must have a role"
    );
}

#[test]
fn a_file_that_ends_in_the_middle_of_a_line_is_not_joined_to_the_next() {
    let lib = lib();
    let chats = chats(&lib);
    let created = chats.create(&lib.root, "Biology", "ask").unwrap();
    let path = lib
        .chat_dir("Biology")
        .join(format!("{}.jsonl", created.id));
    fs::write(&path, "{\"role\":\"user\",\"content\":\"cut off").unwrap();
    chats
        .append(&lib.root, "Biology", &created.id, &[user("next")])
        .unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.starts_with("{\"role\":\"user\",\"content\":\"cut off\n{"));
    assert_eq!(
        chats.read(&lib.root, "Biology", &created.id).unwrap().len(),
        1
    );
}

#[test]
fn a_legacy_file_in_the_old_folder_moves_to_the_users_folder_and_keeps_a_bak() {
    let lib = lib();
    let old = lib.root.join(".arbor").join("chat");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("Physics.jsonl"), legacy_session_file()).unwrap();
    let listed = chats(&lib).list(&lib.root, "Physics").unwrap();
    assert_eq!(listed.len(), 2);
    assert!(old.join("Physics.jsonl.bak").is_file());
    assert!(!old.join("Physics.jsonl").exists());
    assert!(lib
        .user_dir()
        .join("chat")
        .join("Physics.jsonl.migrated")
        .is_file());
}

#[test]
fn migrating_a_derived_file_keeps_the_new_one_when_there_is_one() {
    let lib = lib();
    let (old, new, bak) = (
        lib.root.join("old.json"),
        lib.root.join("new.json"),
        lib.root.join("old.json.bak"),
    );
    fs::write(&old, "old").unwrap();
    fs::write(&new, "new").unwrap();
    migrate_derived_file(&old, &new, &bak).unwrap();
    assert_eq!(fs::read_to_string(&new).unwrap(), "new");
    assert!(old.exists() && !bak.exists());
    fs::remove_file(&new).unwrap();
    fs::write(&bak, "older").unwrap();
    migrate_derived_file(&old, &new, &bak).unwrap();
    assert_eq!(fs::read_to_string(&new).unwrap(), "old");
    assert!(
        !old.exists(),
        "with a bak already there the old file is removed"
    );
    assert_eq!(fs::read_to_string(&bak).unwrap(), "older");
}

// ---- the user's folder -------------------------------------------------------------------

#[test]
fn chats_go_in_the_folder_of_the_git_email_or_the_fallback() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "bare");
    let lib = Lib::init_without_identity(scratch, root);
    chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    assert!(lib
        .root
        .join(".arbor/users/arbor@localhost/chat/Biology/index.json")
        .is_file());
    assert!(!lib.user_dir().exists());
}

// ---- concurrency -------------------------------------------------------------------------

#[test]
fn many_threads_appending_creating_renaming_and_deleting_lose_nothing() {
    let lib = Arc::new(lib());
    let first = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    let appended = 16usize;
    let per_thread = 5usize;
    let mut handles = Vec::new();
    for t in 0..appended {
        let lib = Arc::clone(&lib);
        let id = first.id.clone();
        handles.push(thread::spawn(move || {
            let chats = chats(&lib);
            for n in 0..per_thread {
                chats
                    .append(&lib.root, "Biology", &id, &[user(&format!("t{t} n{n}"))])
                    .unwrap();
            }
        }));
    }
    let created = Arc::new(std::sync::Mutex::new(Vec::new()));
    for _ in 0..4 {
        let (lib, created) = (Arc::clone(&lib), Arc::clone(&created));
        handles.push(thread::spawn(move || {
            let chats = chats(&lib);
            for _ in 0..5 {
                let meta = chats.create(&lib.root, "Biology", "explain").unwrap();
                chats
                    .rename(&lib.root, "Biology", &meta.id, "renamed")
                    .unwrap();
                created.lock().unwrap().push(meta.id);
            }
        }));
    }
    let doomed = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    {
        let lib = Arc::clone(&lib);
        let id = doomed.id.clone();
        handles.push(thread::spawn(move || {
            chats(&lib).delete(&lib.root, "Biology", &id).unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let chats = chats(&lib);
    let listed = chats.list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 1 + 20, "the first thread and the twenty made");
    assert!(listed.iter().all(|t| t.id != doomed.id));
    let created = created.lock().unwrap();
    for id in created.iter() {
        let entry = listed
            .iter()
            .find(|t| &t.id == id)
            .expect("a made thread is listed once");
        assert_eq!(entry.title, "renamed");
    }
    let lines = chats.read(&lib.root, "Biology", &first.id).unwrap();
    assert_eq!(
        lines.len(),
        appended * per_thread,
        "every line is there, once"
    );
    let mut contents: Vec<String> = lines
        .iter()
        .map(|l| l["content"].as_str().unwrap().to_string())
        .collect();
    contents.sort();
    contents.dedup();
    assert_eq!(contents.len(), appended * per_thread);
    assert!(leftovers(&lib.chat_dir("Biology")).is_empty());
    assert!(!lib
        .chat_dir("Biology")
        .join(format!("{}.jsonl", doomed.id))
        .exists());
}

// ---- no chat text in an error or a log line ------------------------------------------------

const PRIVATE: &str = "sk-test-NOT-A-REAL-KEY the private question about my health";

#[test]
fn no_error_of_the_chat_files_carries_chat_text() {
    let lib = lib();
    let chats = chats(&lib);
    let dir = lib.chat_dir("Biology");
    fs::create_dir_all(&dir).unwrap();
    let mut errors: Vec<String> = Vec::new();

    // An index whose fields have the wrong type, or are cut off, with the text in them.
    for index in [
        format!(r#"{{"version":1,"threads":"{PRIVATE}"}}"#),
        format!(r#"{{"version":"{PRIVATE}","threads":[]}}"#),
        format!(
            r#"{{"version":1,"threads":[{{"id":"t-20261017T120000Z-abcdef","title":7,"mode":"{PRIVATE}","created_at":1,"updated_at":2}}]}}"#
        ),
        format!(r#"{{"version":1,"threads":[{{"title":"{PRIVATE}"#),
        format!(r#"{{"version":1,"threads":[ {PRIVATE} ]}}"#),
    ] {
        fs::write(dir.join("index.json"), index).unwrap();
        errors.push(chats.list(&lib.root, "Biology").unwrap_err().message);
        errors.push(
            chats
                .create(&lib.root, "Biology", "ask")
                .unwrap_err()
                .message,
        );
    }
    fs::remove_file(dir.join("index.json")).unwrap();

    // A line the writer refuses, and a thread file that can't be read as text.
    let thread = chats.create(&lib.root, "Biology", "ask").unwrap();
    errors.push(
        chats
            .append(
                &lib.root,
                "Biology",
                &thread.id,
                &[json!({"role": "system", "content": PRIVATE})],
            )
            .unwrap_err()
            .message,
    );
    errors.push(
        chats
            .append(
                &lib.root,
                "Biology",
                &thread.id,
                &[json!({"content": PRIVATE})],
            )
            .unwrap_err()
            .message,
    );
    let mut bytes = PRIVATE.as_bytes().to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    fs::write(dir.join(format!("{}.jsonl", thread.id)), bytes).unwrap();
    errors.push(
        chats
            .read(&lib.root, "Biology", &thread.id)
            .unwrap_err()
            .message,
    );

    assert!(errors.iter().all(|e| !e.is_empty()), "{errors:?}");
    for message in &errors {
        assert!(
            !message.contains("sk-test") && !message.contains("private question"),
            "{message}"
        );
    }
}

#[test]
fn the_chat_modules_have_no_log_to_write_chat_text_to() {
    // They are given no log writer, and none of their sources names one.
    for (name, source) in files::member_file_sources() {
        for word in ["LogWriter", "log::", ".log(", "println!", "eprintln!"] {
            assert!(!source.contains(word), "{name} names {word}");
        }
    }
}

// ---- links in the chat folders ------------------------------------------------------------

/// A class's oldest chat file as a link to another file of the library, which is returned.
fn linked_legacy(lib: &Lib) -> (std::path::PathBuf, String) {
    let old_dir = lib.root.join(".arbor/chat");
    fs::create_dir_all(&old_dir).unwrap();
    let kept = lib.root.join("keep.jsonl");
    let text = format!("{}\n", user("First"));
    fs::write(&kept, &text).unwrap();
    symlink(&kept, old_dir.join("Biology.jsonl")).unwrap();
    (kept, text)
}

#[test]
fn moving_an_old_chat_file_that_is_a_link_leaves_the_file_it_leads_to() {
    for bak_is_there in [false, true] {
        let lib = lib();
        let (kept, text) = linked_legacy(&lib);
        let old_dir = lib.root.join(".arbor/chat");
        if bak_is_there {
            fs::write(old_dir.join("Biology.jsonl.bak"), "older").unwrap();
        }
        let listed = chats(&lib).list(&lib.root, "Biology").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(fs::read_to_string(&kept).unwrap(), text, "{bak_is_there}");
        assert_eq!(names(&old_dir), ["Biology.jsonl.bak"]);
        // The class goes on working, also once what the set-aside link leads to is gone.
        fs::remove_file(&kept).unwrap();
        assert_eq!(chats(&lib).list(&lib.root, "Biology").unwrap(), listed);
        chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    }
}

#[test]
fn a_link_where_a_legacy_file_is_set_aside_is_replaced_not_followed() {
    let lib = lib();
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    let text = format!("{}\n", user("First"));
    fs::write(chat.join("Biology.jsonl"), &text).unwrap();
    let outside = lib.scratch.dir.path().join("outside.jsonl");
    fs::write(&outside, "theirs").unwrap();
    let aside = chat.join("Biology.jsonl.migrated");
    symlink(&outside, &aside).unwrap();

    assert_eq!(chats(&lib).list(&lib.root, "Biology").unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "theirs");
    assert!(!fs::symlink_metadata(&aside).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&aside).unwrap(), text);
}

#[test]
fn deleting_a_thread_whose_file_is_a_link_takes_the_link_only() {
    let lib = lib();
    let outside = lib.scratch.dir.path().join("outside.jsonl");
    fs::write(&outside, "theirs").unwrap();
    for target in [outside.clone(), lib.root.join("nowhere.jsonl")] {
        let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
        let file = lib.chat_dir("Biology").join(format!("{}.jsonl", made.id));
        symlink(&target, &file).unwrap();
        chats(&lib).delete(&lib.root, "Biology", &made.id).unwrap();
        assert!(chats(&lib).list(&lib.root, "Biology").unwrap().is_empty());
        assert!(fs::symlink_metadata(&file).is_err(), "the link is gone");
    }
    assert_eq!(fs::read_to_string(&outside).unwrap(), "theirs");
}

#[test]
fn adding_no_lines_leaves_a_half_line_as_it_is() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    let file = lib.chat_dir("Biology").join(format!("{}.jsonl", made.id));
    fs::write(&file, "{\"role\":\"us").unwrap();
    chats(&lib)
        .append(&lib.root, "Biology", &made.id, &[])
        .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "{\"role\":\"us");
}

// ---- the line of a chat answer ------------------------------------------------------------

fn assistant(content: &str) -> Value {
    json!({"ts": "2026-10-17T12:00:01.000Z", "role": "assistant", "mode": "ask", "content": content,
        "supported": false, "citations": []})
}

fn thread_file(lib: &Lib, thread: &str) -> std::path::PathBuf {
    lib.chat_dir("Biology").join(format!("{thread}.jsonl"))
}

#[test]
fn find_gives_the_entry_the_index_lists_and_not_found_for_any_other() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    assert_eq!(
        chats(&lib).find(&lib.root, "Biology", &made.id).unwrap(),
        made
    );
    let error = chats(&lib)
        .find(&lib.root, "Biology", "t-20261222T101112Z-abcdef")
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::NotFound, "Thread not found")
    );
    assert_eq!(
        chats(&lib)
            .find(&lib.root, "Biology", "x")
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    // Looking changes nothing: no file was made for the class nobody asked about.
    assert!(!lib.chat_dir("Chemistry").exists());
    assert!(chats(&lib).find(&lib.root, "Chemistry", &made.id).is_err());
    assert!(!lib.chat_dir("Chemistry").exists());
}

#[test]
fn an_answer_line_is_added_like_any_other_and_the_index_follows() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    chats(&lib)
        .append(&lib.root, "Biology", &made.id, &[user("Why?")])
        .unwrap();
    let (entry, _saved) = chats(&lib)
        .append_answer(&lib.root, "Biology", &made.id, &assistant("Because."))
        .unwrap();
    assert_eq!(entry.title, "Why?");
    let lines = chats(&lib).read(&lib.root, "Biology", &made.id).unwrap();
    assert_eq!(lines, [user("Why?"), assistant("Because.")]);
    assert_eq!(
        chats(&lib).list(&lib.root, "Biology").unwrap()[0].updated_at,
        entry.updated_at
    );
    // The line is v0.6.3's: the keys in alphabetical order, one line, a newline at its end.
    let text = fs::read_to_string(thread_file(&lib, &made.id)).unwrap();
    assert!(text.ends_with(
        "{\"citations\":[],\"content\":\"Because.\",\"mode\":\"ask\",\"role\":\"assistant\",\
         \"supported\":false,\"ts\":\"2026-10-17T12:00:01.000Z\"}\n"
    ));
}

#[test]
fn a_saved_answer_is_replaced_where_it_is_and_the_lines_around_it_and_the_index_stay() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    chats(&lib)
        .append(&lib.root, "Biology", &made.id, &[user("Why?")])
        .unwrap();
    let (_entry, saved) = chats(&lib)
        .append_answer(
            &lib.root,
            "Biology",
            &made.id,
            &assistant("Because (cut short)"),
        )
        .unwrap();
    // The window adds a line after the answer and the user renames the thread.
    chats(&lib)
        .append(&lib.root, "Biology", &made.id, &[user("And?")])
        .unwrap();
    chats(&lib)
        .rename(&lib.root, "Biology", &made.id, "Renamed")
        .unwrap();
    let index = fs::read(lib.chat_dir("Biology").join("index.json")).unwrap();
    let again = chats(&lib)
        .replace_answer(
            &lib.root,
            "Biology",
            &made.id,
            &saved,
            &assistant("Because, fully."),
        )
        .unwrap();
    assert_eq!(
        chats(&lib).read(&lib.root, "Biology", &made.id).unwrap(),
        [user("Why?"), assistant("Because, fully."), user("And?")]
    );
    assert_eq!(
        fs::read(lib.chat_dir("Biology").join("index.json")).unwrap(),
        index
    );
    // What it gives back finds the line again, now that it is a different length.
    chats(&lib)
        .replace_answer(&lib.root, "Biology", &made.id, &again, &assistant("Third."))
        .unwrap();
    assert_eq!(
        chats(&lib).read(&lib.root, "Biology", &made.id).unwrap(),
        [user("Why?"), assistant("Third."), user("And?")]
    );
    assert!(leftovers(&lib.chat_dir("Biology")).is_empty());
}

#[test]
fn a_saved_answer_that_moved_is_found_by_its_bytes_and_one_that_is_gone_is_added() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    let (_entry, saved) = chats(&lib)
        .append_answer(&lib.root, "Biology", &made.id, &assistant("Old"))
        .unwrap();
    // A line is put in front of it: the saved place is no longer its place.
    let file = thread_file(&lib, &made.id);
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("{}\n{text}", user("In front"))).unwrap();
    let moved = chats(&lib)
        .replace_answer(&lib.root, "Biology", &made.id, &saved, &assistant("New"))
        .unwrap();
    assert_eq!(
        chats(&lib).read(&lib.root, "Biology", &made.id).unwrap(),
        [user("In front"), assistant("New")]
    );
    // The line is gone altogether (the file was cut back): the new one is the last line.
    fs::write(&file, format!("{}\n", user("Only this"))).unwrap();
    chats(&lib)
        .replace_answer(&lib.root, "Biology", &made.id, &moved, &assistant("Again"))
        .unwrap();
    assert_eq!(
        chats(&lib).read(&lib.root, "Biology", &made.id).unwrap(),
        [user("Only this"), assistant("Again")]
    );
}

#[test]
fn replacing_an_answer_of_a_thread_that_is_gone_is_not_found_and_writes_nothing() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    let (_entry, saved) = chats(&lib)
        .append_answer(&lib.root, "Biology", &made.id, &assistant("Old"))
        .unwrap();
    chats(&lib).delete(&lib.root, "Biology", &made.id).unwrap();
    let before = files::tree(&lib.chat_dir("Biology"));
    let error = chats(&lib)
        .replace_answer(&lib.root, "Biology", &made.id, &saved, &assistant("New"))
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::NotFound, "Thread not found")
    );
    assert_eq!(files::tree(&lib.chat_dir("Biology")), before);
}

#[test]
fn an_answer_line_that_is_not_a_chat_line_is_refused_before_a_file_is_touched() {
    let lib = lib();
    let made = chats(&lib).create(&lib.root, "Biology", "ask").unwrap();
    let (_entry, saved) = chats(&lib)
        .append_answer(&lib.root, "Biology", &made.id, &assistant("Old"))
        .unwrap();
    let before = fs::read(thread_file(&lib, &made.id)).unwrap();
    let bad = json!({"role": "system", "content": "x"});
    assert_eq!(
        chats(&lib)
            .append_answer(&lib.root, "Biology", &made.id, &bad)
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    assert_eq!(
        chats(&lib)
            .replace_answer(&lib.root, "Biology", &made.id, &saved, &bad)
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    assert_eq!(fs::read(thread_file(&lib, &made.id)).unwrap(), before);
}
