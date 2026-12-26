//! A write to a library's member files that fails leaves what was there before and nothing else:
//! no temporary file, no half line, no half-made migration. The failures are made for real: a
//! folder nobody may write in, a folder where a file should be, a file that may not grow past a
//! size (in a child process, which is the only way to set that limit), and a panic while a lock
//! is held. Every library is made with `library_in`.

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use arbor_core::chat_threads::ChatThreads;
use arbor_core::reading_state::ReadingState;
use arbor_core::{Clock, ErrorKind};
use chrono::{DateTime, Utc};
use common::files::{leftovers, names, tree, Lib, StepClock};
use common::{child_root, library_in, run_in_child, Scratch};
use serde_json::{json, Value};

const DIGEST: &str = "Biology/digests/lec.md";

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

fn reading(lib: &Lib) -> ReadingState<'_> {
    ReadingState {
        names: &lib.git,
        clock: &lib.clock,
    }
}

fn user(content: &str) -> Value {
    json!({"ts": "2026-10-17T12:00:00Z", "role": "user", "mode": "ask", "content": content})
}

/// A folder nobody may write in until this goes out of scope (so the scratch folder can be
/// deleted even when an assertion fails).
struct NoWrite(PathBuf);

impl NoWrite {
    fn new(folder: &Path) -> NoWrite {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        NoWrite(folder.to_path_buf())
    }
}

impl Drop for NoWrite {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// A change to a class's threads, tried once.
type Change<'a> = Box<dyn Fn() -> Result<(), arbor_core::ApiError> + 'a>;

/// A class with one thread that has one line; the thread's id.
fn class_with_a_thread(lib: &Lib) -> String {
    let thread = chats(lib).create(&lib.root, "Biology", "ask").unwrap();
    chats(lib)
        .append(&lib.root, "Biology", &thread.id, &[user("first question")])
        .unwrap();
    thread.id
}

fn bytes(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn a_folder_nobody_may_write_in_fails_each_change_and_leaves_the_old_files() {
    let lib = lib();
    let id = class_with_a_thread(&lib);
    let dir = lib.chat_dir("Biology");
    let index_before = bytes(&dir.join("index.json"));
    let thread_before = bytes(&dir.join(format!("{id}.jsonl")));
    let tree_before = tree(&dir);

    let changes: Vec<(&str, Change)> = vec![
        (
            "create",
            Box::new(|| chats(&lib).create(&lib.root, "Biology", "ask").map(|_| ())),
        ),
        (
            "rename",
            Box::new(|| {
                chats(&lib)
                    .rename(&lib.root, "Biology", &id, "Other")
                    .map(|_| ())
            }),
        ),
        (
            "set_mode",
            Box::new(|| {
                chats(&lib)
                    .set_mode(&lib.root, "Biology", &id, "explain")
                    .map(|_| ())
            }),
        ),
        (
            "delete",
            Box::new(|| chats(&lib).delete(&lib.root, "Biology", &id)),
        ),
    ];
    let _locked = NoWrite::new(&dir);
    for (name, change) in &changes {
        let error = change().expect_err(name);
        assert_eq!(error.kind, ErrorKind::Io, "{name}: {error:?}");
        assert!(
            error.message.contains("Permission denied"),
            "{name}: the system's text is kept: {}",
            error.message
        );
    }
    assert_eq!(bytes(&dir.join("index.json")), index_before);
    assert_eq!(bytes(&dir.join(format!("{id}.jsonl"))), thread_before);
    assert_eq!(
        tree(&dir),
        tree_before,
        "no temporary file, no other new file"
    );
}

#[test]
fn an_add_whose_index_cannot_be_written_takes_its_line_back() {
    let lib = lib();
    let id = class_with_a_thread(&lib);
    let dir = lib.chat_dir("Biology");
    let thread_file = dir.join(format!("{id}.jsonl"));
    let before = bytes(&thread_file);
    let index_before = bytes(&dir.join("index.json"));

    // The thread's own file may still be added to; the folder, where the new index is made, may not.
    let _locked = NoWrite::new(&dir);
    let error = chats(&lib)
        .append(&lib.root, "Biology", &id, &[user("second question")])
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);

    assert_eq!(bytes(&thread_file), before, "no line with no index entry");
    assert_eq!(bytes(&dir.join("index.json")), index_before);
    assert!(leftovers(&dir).is_empty());
}

#[test]
fn a_folder_where_the_index_should_be_fails_the_change_and_leaves_no_temp_file() {
    let lib = lib();
    let dir = lib.chat_dir("Biology");
    let blocker = dir.join("index.json");
    fs::create_dir_all(blocker.join("inside")).unwrap();

    let error = chats(&lib).create(&lib.root, "Biology", "ask").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);

    assert!(
        blocker.join("inside").is_dir(),
        "what was there is as it was"
    );
    assert_eq!(names(&dir), ["index.json"], "no temp file, no thread file");
}

#[test]
fn a_migration_that_fails_part_way_leaves_the_old_file_and_what_it_made_is_gone() {
    let lib = lib();
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    let legacy = chat.join("Biology.jsonl");
    let lines: Vec<Value> = vec![
        json!({"ts":"2026-10-17T11:00:00Z","role":"session","content":""}),
        json!({"ts":"2026-10-17T11:00:01Z","role":"user","mode":"ask","content":"First"}),
        json!({"ts":"2026-10-17T12:00:00Z","role":"session","content":""}),
        json!({"ts":"2026-10-17T12:00:01Z","role":"user","mode":"ask","content":"Second"}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(&legacy, &text).unwrap();
    // The index can't be made because something is where it goes, after the thread files are.
    let blocker = chat.join("Biology").join("index.json");
    fs::create_dir_all(blocker.join("inside")).unwrap();

    let error = chats(&lib).list(&lib.root, "Biology").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);

    assert_eq!(
        fs::read_to_string(&legacy).unwrap(),
        text,
        "the old file stays"
    );
    assert_eq!(
        names(&chat.join("Biology")),
        ["index.json"],
        "the threads it made are gone"
    );
    assert!(!chat.join("Biology.jsonl.migrated").exists());

    // Taking away what was in the way lets the next look migrate, from the start.
    fs::remove_dir_all(&blocker).unwrap();
    let listed = chats(&lib).list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 2);
    assert!(chat.join("Biology.jsonl.migrated").is_file());
    assert!(leftovers(&chat).is_empty());
}

#[test]
fn a_legacy_file_that_cannot_be_set_aside_keeps_the_threads_made_from_it() {
    let lib = lib();
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    let legacy = chat.join("Biology.jsonl");
    fs::write(&legacy, format!("{}\n", user("First"))).unwrap();
    // A file can't be renamed over a folder: only the last step fails.
    let blocker = chat.join("Biology.jsonl.migrated");
    fs::create_dir_all(blocker.join("inside")).unwrap();

    let error = chats(&lib).list(&lib.root, "Biology").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(legacy.is_file(), "the old file stays");
    let made = tree(&chat.join("Biology"));
    assert_eq!(made.len(), 2, "the index and its thread stay: {made:?}");

    fs::remove_dir_all(&blocker).unwrap();
    let listed = chats(&lib).list(&lib.root, "Biology").unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        chats(&lib)
            .read(&lib.root, "Biology", &listed[0].id)
            .unwrap(),
        [user("First")]
    );
    assert_eq!(tree(&chat.join("Biology")), made, "nothing is split twice");
    assert!(blocker.is_file() && !legacy.exists());
}

#[test]
fn a_legacy_file_that_is_a_link_out_of_the_library_is_refused_and_left_alone() {
    let lib = lib();
    let chat = lib.user_dir().join("chat");
    fs::create_dir_all(&chat).unwrap();
    let outside = lib.scratch.dir.path().join("outside.jsonl");
    fs::write(&outside, "{\"role\":\"user\",\"content\":\"x\"}\n").unwrap();
    symlink(&outside, chat.join("Biology.jsonl")).unwrap();

    let error = chats(&lib).list(&lib.root, "Biology").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(
        fs::read_to_string(&outside).unwrap(),
        "{\"role\":\"user\",\"content\":\"x\"}\n"
    );
    assert!(!chat.join("Biology").exists());
}

#[test]
fn an_old_folders_file_that_is_a_link_out_of_the_library_is_not_copied_in() {
    let lib = lib();
    let old_dir = lib.root.join(".arbor/chat");
    fs::create_dir_all(&old_dir).unwrap();
    let outside = lib.scratch.dir.path().join("outside.jsonl");
    fs::write(&outside, format!("{}\n", user("theirs"))).unwrap();
    symlink(&outside, old_dir.join("Biology.jsonl")).unwrap();

    let error = chats(&lib).list(&lib.root, "Biology").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(names(&old_dir), ["Biology.jsonl"], "the link stays");
    assert!(outside.is_file());
    assert!(!lib.user_dir().join("chat").exists(), "nothing was copied");
}

#[test]
fn reading_state_in_a_folder_nobody_may_write_in_fails_and_keeps_the_old_file() {
    let lib = lib();
    reading(&lib).write(&lib.root, DIGEST, 0.4).unwrap();
    let dir = lib.local_dir();
    let file = dir.join("reading.json");
    let before = bytes(&file);

    let _locked = NoWrite::new(&dir);
    let written = reading(&lib).write(&lib.root, "Biology/digests/other.md", 0.9);
    let removed = reading(&lib).remove(&lib.root, DIGEST);
    for error in [written.unwrap_err(), removed.unwrap_err()] {
        assert_eq!(error.kind, ErrorKind::Io);
        assert!(
            error.message.contains("Permission denied"),
            "{}",
            error.message
        );
    }
    assert_eq!(bytes(&file), before);
    assert_eq!(names(&dir), ["reading.json"]);
}

#[test]
fn a_folder_where_the_reading_file_should_be_fails_the_write_and_leaves_no_temp_file() {
    let lib = lib();
    let blocker = lib.local_dir().join("reading.json");
    fs::create_dir_all(blocker.join("inside")).unwrap();

    let error = reading(&lib).write(&lib.root, DIGEST, 0.4).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(blocker.join("inside").is_dir());
    assert_eq!(names(&lib.local_dir()), ["reading.json"]);
}

/// A clock that panics the first time it is read and then runs on.
struct PanicsOnce {
    armed: AtomicBool,
    then: StepClock,
}

impl Clock for PanicsOnce {
    fn now(&self) -> DateTime<Utc> {
        if self.armed.swap(false, Ordering::SeqCst) {
            panic!("the clock failed while a lock was held");
        }
        self.then.now()
    }
}

#[test]
fn a_panic_while_a_lock_is_held_does_not_lock_the_files_out() {
    let lib = lib();
    let clock = PanicsOnce {
        armed: AtomicBool::new(true),
        then: StepClock::new(),
    };
    let threads = ChatThreads {
        names: &lib.git,
        clock: &clock,
    };
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = threads.create(&lib.root, "Biology", "ask");
    }));
    assert!(
        panicked.is_err(),
        "the clock was read with the index lock held"
    );
    // The lock is poisoned now; the next change takes it over and goes through.
    assert_eq!(
        threads.create(&lib.root, "Biology", "ask").unwrap().mode,
        "ask"
    );
    assert_eq!(chats(&lib).list(&lib.root, "Biology").unwrap().len(), 1);

    let clock = PanicsOnce {
        armed: AtomicBool::new(true),
        then: StepClock::new(),
    };
    let state = ReadingState {
        names: &lib.git,
        clock: &clock,
    };
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = state.write(&lib.root, DIGEST, 0.5);
    }));
    assert!(
        panicked.is_err(),
        "the clock was read with the write lock held"
    );
    state.write(&lib.root, DIGEST, 0.5).unwrap();
    assert_eq!(
        state.read(&lib.root).unwrap()[DIGEST]["fraction"].as_f64(),
        Some(0.5)
    );
}

// ---- files that may not grow ---------------------------------------------------------------

fn limit_file_size(bytes: u64) {
    let limit = libc::rlimit {
        rlim_cur: bytes as libc::rlim_t,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: plain calls with a value that lives through them; this process only.
    unsafe {
        // A write past the limit is an error (`EFBIG`), not the signal that ends the process.
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

/// Runs in a child process (the size limit is the process's own).
#[test]
fn child_files_that_may_not_grow() {
    let Some(_) = child_root() else { return };
    let lib = lib();
    let id = class_with_a_thread(&lib);
    let dir = lib.chat_dir("Biology");
    let thread_file = dir.join(format!("{id}.jsonl"));
    let index_file = dir.join("index.json");
    reading(&lib).write(&lib.root, DIGEST, 0.4).unwrap();
    let reading_file = lib.local_dir().join("reading.json");

    // 1. A line longer than the room left is written up to the limit and then fails: the file is
    // cut back, so no half line stays.
    let (thread_before, index_before) = (bytes(&thread_file), bytes(&index_file));
    limit_file_size(thread_before.len().max(index_before.len()) as u64 + 40);
    let long = "x".repeat(5000);
    let error = chats(&lib)
        .append(&lib.root, "Biology", &id, &[user(&long)])
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("too large"), "{}", error.message);
    assert_eq!(bytes(&thread_file), thread_before, "no half line");
    assert_eq!(bytes(&index_file), index_before);

    // 2. A new index that does not fit: the new version is removed, the old one stays.
    limit_file_size(index_before.len() as u64 + 20);
    let error = chats(&lib).create(&lib.root, "Biology", "ask").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("too large"), "{}", error.message);
    assert_eq!(bytes(&index_file), index_before);
    assert!(leftovers(&dir).is_empty());

    // 3. The same for the reading state.
    let reading_before = bytes(&reading_file);
    limit_file_size(reading_before.len() as u64 + 20);
    let error = reading(&lib)
        .write(
            &lib.root,
            "Biology/digests/a-lecture-with-a-long-name.md",
            0.5,
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("too large"), "{}", error.message);
    assert_eq!(bytes(&reading_file), reading_before);
    assert!(leftovers(&lib.local_dir()).is_empty());
    println!("size limit scenarios done");
}

#[test]
fn files_that_may_not_grow_fail_the_write_and_keep_what_was_there() {
    let scratch = Scratch::new();
    let out = run_in_child("child_files_that_may_not_grow", &scratch, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("size limit scenarios done"), "{stdout}");
    scratch.assert_decoy_empty();
}
