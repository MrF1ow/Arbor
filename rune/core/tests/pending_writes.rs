//! `rune-pending-writes.json`: the grades that are not saved yet, in a file no failure loses.
//!
//! Every store is opened at a path in a scratch folder. The file's text, its mode, how it is
//! replaced, what is done with a file that can't be used, and what a write that fails leaves are
//! all read from the folder and the test's own log.

mod common;
mod core_support;

use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::pending_writes::{Hold, Lane, PendingWrite, Queue, FILE, MODE, VERSION};
use arbor_core::PendingWrites;
use chrono::TimeZone;
use common::log_pipe::LogPipe;
use common::{capture_log, LogLines, Scratch};
use core_support::{until, Setup, WAIT};
use serde_json::{json, Value};

/// A scratch folder with the store's folder in it.
struct Folder {
    scratch: Scratch,
    dir: PathBuf,
}

impl Folder {
    fn new() -> Folder {
        let scratch = Scratch::new();
        let dir = scratch.dir.path().join("settings");
        fs::create_dir_all(&dir).unwrap();
        Folder { scratch, dir }
    }

    fn file(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    fn bad(&self) -> PathBuf {
        self.dir.join(format!("{FILE}.bad"))
    }

    fn open(&self) -> (Arc<PendingWrites>, LogLines) {
        let (log, lines) = capture_log();
        (
            PendingWrites::open(self.scratch.dir.path().join("settings").join(FILE), log),
            lines,
        )
    }

    /// The names in the folder, so a temp file that was left behind shows.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&fs::read(self.file()).unwrap()).unwrap()
    }
}

/// Makes a folder read-only, or whole again, and whole when dropped, so the scratch folder can go.
struct ReadOnly<'a>(&'a Path);

impl<'a> ReadOnly<'a> {
    fn new(dir: &'a Path) -> ReadOnly<'a> {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        ReadOnly(dir)
    }

    fn lift(&self) {
        fs::set_permissions(self.0, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        self.lift();
    }
}

fn write(id: &str, answer: &str) -> PendingWrite {
    PendingWrite {
        write_id: id.to_string(),
        args: json!({"question": 3, "answer": answer}),
        attempts: 0,
        first_failed_at: None,
    }
}

fn lane(root: &str, course: &str, writes: Vec<PendingWrite>) -> Lane {
    Lane {
        root: root.to_string(),
        course: course.to_string(),
        writes,
    }
}

fn text(lines: &LogLines) -> String {
    lines.lines().join("\n")
}

// --- the file ----------------------------------------------------------------------------------------

#[test]
fn the_file_is_the_queue_in_the_documented_form_with_its_keys_in_order() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    let mut failed = write("11111111-1111-4111-8111-111111111111", "B");
    failed.attempts = 2;
    failed.first_failed_at = Some(
        chrono::Utc
            .with_ymd_and_hms(2026, 12, 23, 10, 11, 12)
            .unwrap(),
    );
    store.change(|queue| {
        queue.lanes.push(lane(
            "bio-root",
            "Cells",
            vec![write("00000000-0000-4000-8000-000000000000", "A"), failed],
        ));
        queue.held.push(Hold {
            root: "bio-root".to_string(),
            course: "Cells".to_string(),
            digest: "digest.md".to_string(),
            digest_sha256: "abc123".to_string(),
            writes: vec![write("22222222-2222-4222-8222-222222222222", "C")],
        });
    });
    let expected = r#"{
  "version": 1,
  "lanes": [
    {
      "root": "bio-root",
      "course": "Cells",
      "writes": [
        {
          "write_id": "00000000-0000-4000-8000-000000000000",
          "args": {
            "question": 3,
            "answer": "A"
          },
          "attempts": 0,
          "first_failed_at": null
        },
        {
          "write_id": "11111111-1111-4111-8111-111111111111",
          "args": {
            "question": 3,
            "answer": "B"
          },
          "attempts": 2,
          "first_failed_at": "2026-12-23T10:11:12Z"
        }
      ]
    }
  ],
  "held": [
    {
      "root": "bio-root",
      "course": "Cells",
      "digest": "digest.md",
      "digest_sha256": "abc123",
      "writes": [
        {
          "write_id": "22222222-2222-4222-8222-222222222222",
          "args": {
            "question": 3,
            "answer": "C"
          },
          "attempts": 0,
          "first_failed_at": null
        }
      ]
    }
  ]
}
"#;
    assert_eq!(fs::read_to_string(folder.file()).unwrap(), expected);
    assert_eq!(VERSION, 1);
}

#[test]
fn what_was_written_is_read_back_whole_by_the_next_start() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    store.change(|queue| {
        let mut first = write("a", "A");
        // A field a later version adds to a write's arguments comes back as it was written.
        first.args = json!({"question": 3, "later_field": {"x": [1, 2]}});
        queue.lanes.push(lane("bio-root", "Cells", vec![first]));
    });
    let written = store.snapshot();
    drop(store);
    let (again, lines) = folder.open();
    assert_eq!(again.snapshot(), written);
    assert_eq!(again.snapshot().len(), 1);
    assert_eq!(text(&lines), "");
}

#[test]
fn the_file_is_the_owners_alone_and_a_new_version_replaces_it_by_a_rename() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder.file()), MODE);
    assert_eq!(MODE, 0o600);
    // A handle opened on the first file still reads it after the next version is in place: the
    // file was replaced, not written over.
    let mut first = fs::File::open(folder.file()).unwrap();
    let first_inode = first.metadata().unwrap().ino();
    store.change(|queue| queue.lanes[0].writes.push(write("two", "2")));
    assert_ne!(fs::metadata(folder.file()).unwrap().ino(), first_inode);
    let mut old = String::new();
    first.read_to_string(&mut old).unwrap();
    assert!(old.contains("\"one\"") && !old.contains("\"two\""), "{old}");
    assert_eq!(mode(&folder.file()), MODE);
    // No temp file is left, and the folder holds the file and nothing else.
    assert_eq!(folder.names(), [FILE]);
}

#[test]
fn the_file_is_owner_only_though_its_folder_can_be_read_by_anyone() {
    let folder = Folder::new();
    // A folder anyone can read does not make the file readable.
    fs::set_permissions(&folder.dir, fs::Permissions::from_mode(0o755)).unwrap();
    let (store, _) = folder.open();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    assert_eq!(
        fs::metadata(folder.file()).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// --- a file that is not there or can't be used -------------------------------------------------------

#[test]
fn a_missing_file_is_an_empty_queue_and_nothing_is_made_or_renamed() {
    let folder = Folder::new();
    let (store, lines) = folder.open();
    assert!(store.snapshot().is_empty());
    assert!(store.is_writable());
    assert!(store.save());
    assert_eq!(folder.names(), Vec::<String>::new());
    assert_eq!(text(&lines), "");
}

/// Every way a file can be unusable, with the text that makes it so.
fn unusable_files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("not JSON", b"{ this is not json".to_vec()),
        ("empty", Vec::new()),
        ("not an object", b"[1, 2, 3]".to_vec()),
        (
            "another version",
            br#"{"version": 2, "lanes": [], "held": []}"#.to_vec(),
        ),
        ("no version", br#"{"lanes": [], "held": []}"#.to_vec()),
        (
            "lanes that are no list",
            br#"{"version": 1, "lanes": {}}"#.to_vec(),
        ),
        (
            "held that is no list",
            br#"{"version": 1, "held": "x"}"#.to_vec(),
        ),
    ]
}

#[test]
fn an_unusable_file_is_moved_to_bad_whole_and_the_queue_starts_empty_and_says_so() {
    for (why, bytes) in unusable_files() {
        let folder = Folder::new();
        fs::write(folder.file(), &bytes).unwrap();
        let (store, lines) = folder.open();
        assert!(store.snapshot().is_empty(), "{why}");
        assert!(store.is_writable(), "{why}");
        assert_eq!(fs::read(folder.bad()).unwrap(), bytes, "{why}");
        assert!(
            !folder.file().exists(),
            "{why}: the file is not copied but moved"
        );
        let log = text(&lines);
        assert!(
            log.contains(FILE) && log.contains(".bad") && log.contains("queue starts empty"),
            "{why}: {log}"
        );
        // The next change makes a new file; the moved one stays.
        store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("w", "x")])));
        assert_eq!(folder.json()["version"], 1, "{why}");
        assert_eq!(fs::read(folder.bad()).unwrap(), bytes, "{why}");
    }
}

#[test]
fn a_file_that_can_not_be_read_is_moved_to_bad_too() {
    let folder = Folder::new();
    fs::write(folder.file(), br#"{"version": 1}"#).unwrap();
    fs::set_permissions(folder.file(), fs::Permissions::from_mode(0o000)).unwrap();
    let (store, lines) = folder.open();
    assert!(store.snapshot().is_empty());
    assert!(folder.bad().exists());
    assert!(!folder.file().exists());
    assert!(text(&lines).contains("can't be read"), "{}", text(&lines));
}

#[test]
fn a_newer_bad_file_replaces_the_older_one() {
    let folder = Folder::new();
    fs::write(folder.bad(), b"the older one").unwrap();
    fs::write(folder.file(), b"the newer one").unwrap();
    let (store, _) = folder.open();
    assert!(store.is_writable());
    assert_eq!(fs::read(folder.bad()).unwrap(), b"the newer one");
}

#[test]
fn a_file_that_can_not_be_moved_aside_is_never_written_in_this_run() {
    let folder = Folder::new();
    let unusable = b"{ this is not json".to_vec();
    fs::write(folder.file(), &unusable).unwrap();
    // A folder with something in it is in the place of `.bad`, and a file can't replace it.
    fs::create_dir_all(folder.bad().join("kept")).unwrap();
    let (store, lines) = folder.open();
    assert!(!store.is_writable());
    assert!(store.snapshot().is_empty());
    let log = text(&lines);
    assert!(log.contains("not written in this run"), "{log}");
    // A change is kept in memory and is not written; nor does a save write it.
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("w", "x")])));
    assert_eq!(store.snapshot().len(), 1);
    assert!(!store.save());
    assert_eq!(fs::read(folder.file()).unwrap(), unusable);
}

#[test]
fn a_write_that_does_not_parse_is_dropped_with_a_line_and_the_others_are_kept() {
    let folder = Folder::new();
    let file = json!({
        "version": 1,
        "lanes": [
            {"root": "bio-root", "course": "Cells", "writes": [
                {"write_id": "good-1", "args": {"answer": "kept"}, "attempts": 1, "first_failed_at": null},
                {"write_id": "bad-1", "args": {"answer": "SECRET-ANSWER-TEXT"}, "attempts": "many"},
                {"args": {"answer": "SECRET-ANSWER-TEXT"}, "attempts": 0, "first_failed_at": null},
                {"write_id": "good-2", "args": null, "attempts": 0, "first_failed_at": "2026-12-23T10:11:12Z"}
            ]},
            {"course": "No root", "writes": [
                {"write_id": "lost", "args": {"answer": "SECRET-ANSWER-TEXT"}, "attempts": 0, "first_failed_at": null}
            ]}
        ],
        "held": [
            {"root": "bio-root", "course": "Cells", "digest": "d.md", "digest_sha256": "h", "writes": [
                {"write_id": "held-1", "args": {}, "attempts": 0, "first_failed_at": null}
            ]},
            {"root": "bio-root", "course": "Cells", "writes": []}
        ]
    });
    fs::write(folder.file(), file.to_string()).unwrap();
    let (store, lines) = folder.open();
    let queue = store.snapshot();
    let kept: Vec<&str> = queue
        .lanes
        .iter()
        .flat_map(|lane| lane.writes.iter().map(|w| w.write_id.as_str()))
        .collect();
    assert_eq!(kept, ["good-1", "good-2"]);
    assert_eq!(queue.held.len(), 1);
    assert_eq!(queue.held[0].writes[0].write_id, "held-1");
    assert!(folder.file().exists(), "a usable file is not moved");
    assert_eq!(
        fs::read(folder.bad()).unwrap(),
        file.to_string().into_bytes(),
        "what was dropped stays in the copy"
    );
    let log = text(&lines);
    assert_eq!(log.matches("dropped").count(), 4, "{log}");
    assert!(!log.contains("SECRET-ANSWER-TEXT"), "{log}");
    assert!(
        !log.contains("kept"),
        "no argument of a write is logged: {log}"
    );
}

#[test]
fn a_lane_or_hold_whose_writes_are_missing_or_not_a_list_is_dropped_with_a_line_and_the_rest_is_kept(
) {
    let folder = Folder::new();
    let secret = json!({"write_id": "w", "args": {"answer": "SECRET-ANSWER-TEXT"},
                        "attempts": 0, "first_failed_at": null});
    let good = json!([{"write_id": "good", "args": {}, "attempts": 0, "first_failed_at": null}]);
    let held = |course: &str| json!({"root": "r", "course": course, "digest": "d.md", "digest_sha256": "h"});
    let file = json!({
        "version": 1,
        "lanes": [
            {"root": "r", "course": "no writes"},
            {"root": "r", "course": "one write, not a list", "writes": secret},
            {"root": "r", "course": "text", "writes": "SECRET-ANSWER-TEXT"},
            {"root": "r", "course": "null", "writes": null},
            {"root": "r", "course": "fine", "writes": good}
        ],
        "held": [
            held("held no writes"),
            {"writes": 5, "root": "r", "course": "held a number", "digest": "d.md", "digest_sha256": "h"},
            {"writes": good, "root": "r", "course": "held fine", "digest": "d.md", "digest_sha256": "h"}
        ]
    });
    fs::write(folder.file(), file.to_string()).unwrap();
    let (store, lines) = folder.open();
    let queue = store.snapshot();
    let lanes: Vec<&str> = queue
        .lanes
        .iter()
        .map(|lane| lane.course.as_str())
        .collect();
    assert_eq!(lanes, ["fine"]);
    let held: Vec<&str> = queue.held.iter().map(|hold| hold.course.as_str()).collect();
    assert_eq!(held, ["held fine"]);
    assert_eq!(queue.len(), 2);
    assert!(folder.file().exists(), "a usable file is not moved");
    assert_eq!(
        fs::read(folder.bad()).unwrap(),
        file.to_string().into_bytes(),
        "what was dropped stays in the copy"
    );
    let log = text(&lines);
    let said = lines
        .lines()
        .into_iter()
        .filter(|line| line.contains("writes are missing or not a list"))
        .count();
    assert_eq!(said, 6, "one line for each entry that was dropped: {log}");
    assert!(
        !log.contains("SECRET-ANSWER-TEXT"),
        "no argument of a write is logged: {log}"
    );
}

/// A whole write, as the file holds one.
fn whole_write(id: &str) -> Value {
    json!({"write_id": id, "args": {"answer": "an answer"}, "attempts": 0, "first_failed_at": null})
}

/// Files that each hold one entry the store can't read and one it can: what is dropped, and the
/// id of the write that is kept.
fn files_with_a_dropped_entry() -> Vec<(&'static str, Value)> {
    vec![
        (
            "a write with a damaged attempts",
            json!({"version": 1, "held": [], "lanes": [{"root": "r", "course": "c", "writes": [
                whole_write("kept"),
                {"write_id": "lost", "args": {"answer": "an answer"}, "attempts": "many",
                 "first_failed_at": null}
            ]}]}),
        ),
        (
            "a held group without its digest hash",
            json!({"version": 1, "lanes": [{"root": "r", "course": "c", "writes": [whole_write("kept")]}],
                   "held": [{"root": "r", "course": "c", "digest": "d.md",
                             "writes": [whole_write("lost")]}]}),
        ),
        (
            "a lane without a course",
            json!({"version": 1, "held": [], "lanes": [
                {"root": "r", "course": "c", "writes": [whole_write("kept")]},
                {"root": "r", "writes": [whole_write("lost")]}
            ]}),
        ),
        (
            "a lane whose writes are not a list",
            json!({"version": 1, "held": [], "lanes": [
                {"root": "r", "course": "c", "writes": [whole_write("kept")]},
                {"root": "r", "course": "d", "writes": whole_write("lost")}
            ]}),
        ),
    ]
}

fn ids_of(queue: &Queue) -> Vec<String> {
    queue
        .lanes
        .iter()
        .flat_map(|lane| &lane.writes)
        .chain(queue.held.iter().flat_map(|hold| &hold.writes))
        .map(|write| write.write_id.clone())
        .collect()
}

#[test]
fn each_kind_of_drop_leaves_the_whole_old_file_beside_the_new_one() {
    for (kind, file) in files_with_a_dropped_entry() {
        let folder = Folder::new();
        let old = serde_json::to_vec_pretty(&file).unwrap();
        fs::write(folder.file(), &old).unwrap();
        // Any mode the file had: the copy is the owner's alone whatever it was.
        fs::set_permissions(folder.file(), fs::Permissions::from_mode(0o644)).unwrap();
        let (store, lines) = folder.open();
        assert_eq!(ids_of(&store.snapshot()), ["kept"], "{kind}");
        assert_eq!(fs::read(folder.bad()).unwrap(), old, "{kind}: the copy");
        assert_eq!(
            fs::metadata(folder.bad()).unwrap().mode() & 0o777,
            MODE,
            "{kind}: the copy's mode"
        );
        assert_eq!(fs::read(folder.file()).unwrap(), old, "{kind}: read only");
        let log = text(&lines);
        assert!(
            log.contains(&folder.bad().display().to_string()),
            "{kind}: the line says where the copy is: {log}"
        );

        // The next write leaves the entry out of the file, and the copy still holds it.
        store.change(|_| ());
        assert_eq!(ids_of(&store.snapshot()), ["kept"], "{kind}");
        let now = folder.json().to_string();
        assert!(
            now.contains("kept") && !now.contains("lost"),
            "{kind}: {now}"
        );
        let copy = String::from_utf8(fs::read(folder.bad()).unwrap()).unwrap();
        assert!(copy.contains("lost"), "{kind}: the copy is whole: {copy}");
        assert!(
            !log.contains("an answer"),
            "{kind}: no argument is logged: {log}"
        );
    }
}

#[test]
fn a_copy_of_what_was_dropped_replaces_an_older_one() {
    let folder = Folder::new();
    fs::write(folder.bad(), b"the older one").unwrap();
    let (_, file) = files_with_a_dropped_entry().remove(0);
    let old = serde_json::to_vec(&file).unwrap();
    fs::write(folder.file(), &old).unwrap();
    let (store, _) = folder.open();
    assert!(store.is_writable());
    assert_eq!(fs::read(folder.bad()).unwrap(), old);
    assert!(
        !folder.names().iter().any(|name| name.contains("tmp")),
        "no temp file is left: {:?}",
        folder.names()
    );
}

#[test]
fn a_file_that_loses_nothing_leaves_no_copy_and_a_key_it_does_not_know_alone_makes_none() {
    let folder = Folder::new();
    let file = json!({
        "version": 1,
        "mystery_of_the_file": 1,
        "lanes": [{"root": "r", "course": "c", "mystery_of_the_lane": 2,
                   "writes": [whole_write("one")]}],
        "held": [{"root": "r", "course": "c", "digest": "d.md", "digest_sha256": "h",
                  "mystery_of_the_hold": 4, "writes": [whole_write("two")]}]
    });
    fs::write(folder.file(), file.to_string()).unwrap();
    let (store, _) = folder.open();
    assert_eq!(ids_of(&store.snapshot()), ["one", "two"]);
    store.change(|_| ());
    assert!(!folder.bad().exists(), "{:?}", folder.names());
    assert!(!folder.json().to_string().contains("mystery"));
}

#[test]
fn a_copy_that_fails_leaves_the_old_file_as_it_was_and_the_store_writes_nothing_in_this_run() {
    let folder = Folder::new();
    let (_, file) = files_with_a_dropped_entry().remove(1);
    let old = serde_json::to_vec_pretty(&file).unwrap();
    fs::write(folder.file(), &old).unwrap();
    // A folder with something in it is in the place of `.bad`, and a file can't replace it.
    fs::create_dir_all(folder.bad().join("kept")).unwrap();
    let (store, lines) = folder.open();
    assert!(!store.is_writable());
    assert_eq!(ids_of(&store.snapshot()), ["kept"], "what was read is used");
    let log = text(&lines);
    assert!(
        log.contains("not written in this run")
            && log.contains(&folder.bad().display().to_string()),
        "{log}"
    );
    store.change(|queue| queue.lanes.push(lane("r", "d", vec![write("new", "x")])));
    assert!(!store.save());
    assert_eq!(
        fs::read(folder.file()).unwrap(),
        old,
        "the old file is untouched"
    );
    assert!(folder.bad().join("kept").exists());
}

#[test]
fn a_key_the_form_does_not_have_is_logged_by_name_where_it_is_left_out_and_nothing_else_is_lost() {
    let folder = Folder::new();
    let file = json!({
        "version": 1,
        "mystery_of_the_file": 1,
        "lanes": [{"root": "r", "course": "c", "mystery_of_the_lane": 2, "writes": [
            {"write_id": "w", "args": {"mystery_inside_args": "SECRET-ANSWER-TEXT"},
             "attempts": 0, "first_failed_at": null, "mystery_of_the_write": 3}
        ]}],
        "held": [{"root": "r", "course": "c", "digest": "d.md", "digest_sha256": "h",
                  "mystery_of_the_hold": 4, "writes": []}]
    });
    fs::write(folder.file(), file.to_string()).unwrap();
    let (store, lines) = folder.open();
    // What the form has is kept, and an argument is kept whole, whatever its fields.
    let queue = store.snapshot();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue.lanes[0].writes[0].args,
        json!({"mystery_inside_args": "SECRET-ANSWER-TEXT"})
    );
    assert_eq!(queue.held.len(), 1);
    let log = text(&lines);
    for key in [
        "mystery_of_the_file",
        "mystery_of_the_lane",
        "mystery_of_the_write",
        "mystery_of_the_hold",
    ] {
        assert_eq!(
            lines
                .lines()
                .iter()
                .filter(|line| line.contains(key) && line.contains("left out"))
                .count(),
            1,
            "{key} in: {log}"
        );
    }
    assert!(!log.contains("mystery_inside_args"), "{log}");
    assert!(!log.contains("SECRET-ANSWER-TEXT"), "{log}");
}

// --- a write that fails -------------------------------------------------------------------------------

#[test]
fn a_write_that_fails_is_logged_the_queue_is_kept_and_the_next_change_writes_everything() {
    let folder = Folder::new();
    let (store, lines) = folder.open();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    let read_only = ReadOnly::new(&folder.dir);
    store.change(|queue| {
        queue.lanes[0]
            .writes
            .push(write("two", "SECRET-ANSWER-TEXT"))
    });
    // The file still holds the old queue, the memory the new one, and the log says why.
    assert_eq!(
        folder.json()["lanes"][0]["writes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.snapshot().len(), 2);
    let log = text(&lines);
    assert!(
        log.contains("could not write") && log.contains(FILE),
        "{log}"
    );
    assert!(log.contains("tried again"), "{log}");
    assert!(!log.contains("SECRET-ANSWER-TEXT"), "{log}");
    read_only.lift();
    // The next change writes what failed and what came after.
    store.change(|queue| queue.lanes[0].writes.push(write("three", "3")));
    let written = folder.json()["lanes"][0]["writes"].clone();
    let ids: Vec<&str> = written
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["write_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["one", "two", "three"]);
    assert_eq!(folder.names(), [FILE]);
}

#[test]
fn a_save_writes_what_a_failed_write_left_and_says_whether_the_file_holds_the_queue() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    let read_only = ReadOnly::new(&folder.dir);
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    assert!(!folder.file().exists());
    assert!(!store.save(), "the folder can't be written");
    read_only.lift();
    assert!(store.save());
    assert_eq!(folder.json()["lanes"][0]["writes"][0]["write_id"], "one");
    // Nothing has changed since: a second save has nothing to write and says the file is whole.
    let before = fs::metadata(folder.file()).unwrap().ino();
    assert!(store.save());
    assert_eq!(fs::metadata(folder.file()).unwrap().ino(), before);
}

#[test]
fn a_rename_that_fails_leaves_the_old_file_and_no_temp_file() {
    let folder = Folder::new();
    let (store, lines) = folder.open();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    let old = fs::read(folder.file()).unwrap();
    // The file's place is taken by a folder, so the rename can't put the new version there.
    fs::remove_file(folder.file()).unwrap();
    fs::create_dir_all(folder.file().join("inside")).unwrap();
    store.change(|queue| queue.lanes[0].writes.push(write("two", "2")));
    assert_eq!(folder.names(), [FILE], "the temp file was removed");
    assert!(text(&lines).contains("could not write"), "{}", text(&lines));
    assert_eq!(store.snapshot().len(), 2);
    fs::remove_dir_all(folder.file()).unwrap();
    assert!(store.save());
    assert!(fs::read(folder.file()).unwrap().len() > old.len());
}

#[test]
fn threads_that_change_the_queue_together_leave_the_file_with_the_last_state() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let store = store.clone();
            std::thread::spawn(move || {
                for n in 0..25 {
                    store.change(|queue| {
                        if queue.lanes.is_empty() {
                            queue.lanes.push(lane("r", "c", Vec::new()));
                        }
                        queue.lanes[0].writes.push(write(&format!("{t}-{n}"), "x"));
                    });
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let on_disk: Queue = {
        let (again, _) = folder.open();
        again.snapshot()
    };
    assert_eq!(on_disk, store.snapshot());
    assert_eq!(on_disk.len(), 200);
    assert_eq!(folder.names(), [FILE]);
}

#[test]
fn a_panic_in_a_change_leaves_the_store_usable_and_says_so_once() {
    let folder = Folder::new();
    let (store, lines) = folder.open();
    let poisoner = store.clone();
    let _ = std::thread::spawn(move || {
        poisoner.change(|_| panic!("a change that panics"));
    })
    .join();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    store.change(|queue| queue.lanes[0].writes.push(write("two", "2")));
    assert_eq!(
        folder.json()["lanes"][0]["writes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let said = lines
        .lines()
        .into_iter()
        .filter(|line| line.contains("took back the lock of the pending writes"))
        .count();
    assert_eq!(said, 1, "{}", text(&lines));
}

#[test]
fn a_change_that_panics_leaves_the_queue_exactly_as_it_was_in_memory_and_in_the_file() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    store.change(|queue| queue.lanes.push(lane("r", "c", vec![write("one", "1")])));
    let before = store.snapshot();
    let on_disk = fs::read(folder.file()).unwrap();
    let panicking = store.clone();
    let _ = std::thread::spawn(move || {
        panicking.change(|queue| {
            // Half of a change is made, and then the change panics.
            queue.lanes[0].writes.push(write("half", "H"));
            queue
                .lanes
                .push(lane("r2", "c2", vec![write("other", "O")]));
            panic!("a change that panics half way");
        });
    })
    .join();
    assert_eq!(
        store.snapshot(),
        before,
        "the queue in memory is half changed"
    );
    // The next save, and the next change, write the queue as it was.
    assert!(store.save());
    assert_eq!(fs::read(folder.file()).unwrap(), on_disk);
    store.change(|queue| queue.lanes[0].writes.push(write("two", "2")));
    let ids: Vec<String> = folder.json()["lanes"][0]["writes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["write_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["one", "two"]);
    assert_eq!(folder.json()["lanes"].as_array().unwrap().len(), 1);
}

// --- Core's use of the store ---------------------------------------------------------------------------

/// A Core whose store has a write that could not be saved, because its folder was read-only. The
/// folder is whole again when the test gets it.
fn core_with_an_unsaved_write() -> (core_support::Running, PathBuf) {
    let run = Setup::new().start();
    let file = run.core.pending_writes().path().to_path_buf();
    assert_eq!(file, run.scratch.dirs().config().join(FILE));
    assert!(
        file.starts_with(&run.scratch.root),
        "the file is in the scratch folder"
    );
    let folder = file.parent().unwrap().to_path_buf();
    let read_only = ReadOnly::new(&folder);
    run.core.pending_writes().change(|queue| {
        queue
            .lanes
            .push(lane("r", "c", vec![write("unsaved", "SECRET-ANSWER-TEXT")]))
    });
    assert!(!file.exists());
    read_only.lift();
    assert!(!run.log().contains("SECRET-ANSWER-TEXT"), "{}", run.log());
    (run, file)
}

fn holds_the_unsaved_write(file: &Path) -> bool {
    fs::read_to_string(file).is_ok_and(|text| text.contains("\"unsaved\""))
}

#[test]
fn begin_quit_saves_a_queue_that_could_not_be_saved_before_it_waits_for_anything() {
    let (run, file) = core_with_an_unsaved_write();
    run.core.begin_quit();
    // On the caller's thread, before `begin_quit` returned.
    assert!(holds_the_unsaved_write(&file));
}

#[test]
fn quit_now_saves_a_queue_that_could_not_be_saved_and_returns_within_two_seconds() {
    let (run, file) = core_with_an_unsaved_write();
    let started = Instant::now();
    run.core.quit_now();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(holds_the_unsaved_write(&file));
}

#[test]
fn shutdown_saves_a_queue_that_could_not_be_saved() {
    let (run, file) = core_with_an_unsaved_write();
    run.core.shutdown();
    assert!(holds_the_unsaved_write(&file));
}

#[test]
fn a_write_that_fails_again_at_the_quit_is_tried_again_at_the_end_of_shutdown() {
    let run = Setup::new().start();
    let file = run.core.pending_writes().path().to_path_buf();
    let folder = file.parent().unwrap().to_path_buf();
    let read_only = ReadOnly::new(&folder);
    run.core.pending_writes().change(|queue| {
        queue
            .lanes
            .push(lane("r", "c", vec![write("unsaved", "x")]))
    });
    // `begin_quit` can't save it either; the folder is made whole while the quit goes on.
    run.core.begin_quit();
    assert!(!file.exists());
    read_only.lift();
    run.core.shutdown();
    assert!(holds_the_unsaved_write(&file));
}

/// The last save of a `shutdown` comes after waits that may have used up its deadline. It waits for
/// no lock then, but it is still made.
#[test]
fn a_save_whose_time_has_run_out_is_still_made_when_the_locks_are_free() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    let read_only = ReadOnly::new(&folder.dir);
    store.change(|queue| {
        queue
            .lanes
            .push(lane("r", "c", vec![write("unsaved", "x")]))
    });
    assert!(!folder.file().exists());
    read_only.lift();
    let over = Instant::now();
    std::thread::sleep(Duration::from_millis(5));
    assert!(store.save_by(Duration::from_secs(10), over));
    assert!(holds_the_unsaved_write(&folder.file()));
}

#[test]
fn a_core_dropped_without_a_quit_saves_the_queue_too() {
    // Nothing but the drop of the last handle ends this Core.
    let (scratch, _events, _secrets, core) = Setup::new().start_unguarded().unwrap();
    let file = core.pending_writes().path().to_path_buf();
    assert!(file.starts_with(&scratch.root));
    let read_only = ReadOnly::new(file.parent().unwrap());
    core.pending_writes().change(|queue| {
        queue
            .lanes
            .push(lane("r", "c", vec![write("unsaved", "x")]))
    });
    assert!(!file.exists());
    read_only.lift();
    drop(core);
    assert!(until(WAIT, || holds_the_unsaved_write(&file)));
}

// --- a change that does not return, and a save with nothing to write ------------------------------------

/// A thread that is inside `change`, holding the queue's lock: its closure waits for the sender
/// that is returned (or for ten seconds). The thread ends when the sender is used or dropped.
fn change_that_does_not_return(
    run: &core_support::Running,
) -> (Sender<()>, std::thread::JoinHandle<()>) {
    let (inside_tx, inside_rx) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let store = run.core.pending_writes().clone();
    let thread = std::thread::spawn(move || {
        store.change(|queue| {
            let _ = inside_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            queue.lanes.push(lane("r", "c", vec![write("late", "x")]));
        });
    });
    inside_rx
        .recv_timeout(WAIT)
        .expect("the change never began");
    (release, thread)
}

#[test]
fn quit_now_returns_within_two_seconds_while_a_change_holds_the_queue() {
    let run = Setup::new().start();
    let (release, thread) = change_that_does_not_return(&run);
    let started = Instant::now();
    run.core.quit_now();
    let took = started.elapsed();
    drop(release);
    thread.join().unwrap();
    assert!(took < Duration::from_secs(2), "quit_now took {took:?}");
    let log = run.log();
    assert!(
        log.contains("the pending writes") && log.contains("was not free"),
        "the line says the lock was not had: {log}"
    );
}

#[test]
fn begin_quit_returns_within_two_seconds_while_a_change_holds_the_queue() {
    let run = Setup::new().start();
    let (release, thread) = change_that_does_not_return(&run);
    let started = Instant::now();
    run.core.begin_quit();
    let took = started.elapsed();
    drop(release);
    thread.join().unwrap();
    assert!(took < Duration::from_secs(2), "begin_quit took {took:?}");
}

#[test]
fn shutdown_returns_by_the_ceiling_plus_two_seconds_while_a_change_holds_the_queue() {
    let setup = Setup::new();
    // The log waits, so the quit's own thread does not end its steps and `shutdown` goes on at the
    // ceiling: the save at its end, and the wait for Core's threads, are what is timed.
    let pipe = LogPipe::new(&setup.scratch);
    let run = setup.start();
    let (release, thread) = change_that_does_not_return(&run);
    let mut pipe = pipe;
    pipe.jam(run.core.log());
    let bound = arbor_core::Timings::fast().quit_ceiling + arbor_core::backend::THREAD_WAIT;
    let started = Instant::now();
    run.core.shutdown();
    let took = started.elapsed();
    drop(release);
    thread.join().unwrap();
    pipe.release();
    // The slack is less than the least wait a shutdown could add past its deadline (a save's lock,
    // 400 ms), so one that does shows.
    assert!(
        took < bound + Duration::from_millis(250),
        "shutdown took {took:?}"
    );
}

#[test]
fn a_save_with_nothing_to_write_does_not_copy_and_serialise_the_queue() {
    let folder = Folder::new();
    let (store, _) = folder.open();
    let writes: Vec<PendingWrite> = (0..5_000)
        .map(|n| write(&format!("id-{n}"), "an answer that takes room in the file"))
        .collect();
    store.change(|queue| queue.lanes.push(lane("r", "c", writes)));
    assert!(store.save(), "the file holds the queue already");
    // Each of these would copy the queue and write its 5,000 entries out as text (tens of
    // milliseconds in a build for tests) if the store did not first look at what the file holds.
    // The second is the save a quit makes, on the thread of the window.
    for (what, save) in [
        ("save", &(|| store.save()) as &dyn Fn() -> bool),
        ("save_within", &|| store.save_within(Duration::from_secs(5))),
    ] {
        let started = Instant::now();
        for _ in 0..100 {
            assert!(save(), "{what}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "100 calls of {what} took {:?}",
            started.elapsed()
        );
    }
}

#[test]
fn a_quit_save_waits_for_the_files_lock_its_limit_and_no_more() {
    let folder = Folder::new();
    let (store, lines) = folder.open();
    // A change whose write fails (the folder is read-only), so the file does not hold it.
    let read_only = ReadOnly::new(&folder.dir);
    store.change(|queue| {
        queue
            .lanes
            .push(lane("r", "c", vec![write("unsaved", "x")]))
    });
    read_only.lift();
    assert!(!folder.file().exists());

    // A write that does not end holds the file's lock: here a thread of its own holds it for a
    // second and a half. A wait without limit takes that long, a wait of 100 ms does not.
    let (entered_tx, entered) = channel::<()>();
    let holder = {
        let store = store.clone();
        std::thread::spawn(move || {
            store.holding_the_file_lock(|| {
                entered_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(1500));
            })
        })
    };
    entered.recv_timeout(WAIT).unwrap();
    let begun = Instant::now();
    let saved = store.save_within(Duration::from_millis(100));
    let took = begun.elapsed();
    holder.join().unwrap();

    assert!(!saved, "nothing was saved while the file's lock was held");
    assert!(
        took >= Duration::from_millis(100) && took < Duration::from_millis(1200),
        "{took:?}"
    );
    assert!(!folder.file().exists());
    let log = text(&lines);
    assert!(
        log.contains("the pending writes file") && log.contains("was not free"),
        "{log}"
    );
    // The lock let go, the same save writes what the quit could not.
    assert!(store.save_within(Duration::from_secs(5)));
    assert!(holds_the_unsaved_write(&folder.file()));
}
