//! The flags file Arbor and the worker's `source_flags.py` both write: its format byte for byte,
//! its lock, what a damaged file does, and what a write that fails leaves. Every library is a git
//! repository of the test's own scratch folder.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use arbor_core::source_flags::{FlagsFile, SourceFlags, LOCK_FAILED};
use arbor_core::{ApiError, ErrorKind};
use common::files::tree;
use common::import_world::{no_flags, only, World, FLAGS_FAILED};

// The two constants below are the bytes the worker's own `source_flags.py` writes, not a
// hand-written copy of its format. They came from running the real module:
//
//   cd python && uv run python - <<'PY'
//   import subprocess, tempfile
//   from pathlib import Path
//   from arbor_worker import source_flags as sf
//   with tempfile.TemporaryDirectory() as d:
//       root = Path(d)
//       subprocess.run(["git", "init", "-q", d], check=True)
//       subprocess.run(["git", "-C", d, "config", "user.email", "a@example.com"], check=True)
//       sf.set_flag(root, "Biology/week3/notes.pdf", "auto_name")
//       sf.set_flag(root, "Biology/zeta.docx", "rebuild")
//       sf.set_flag(root, "Biology/week3/notes.pdf", "replace_pending")
//       sf.set_flag(root, "Biology/Café é.pdf", "auto_name")
//       sf.set_flag(root, "Biology/😀 notes.pdf", "rebuild")
//       sf.set_flag(root, "Biology/del\x7f.pdf", "replace_pending")
//       print(sf.flags_path(root).read_text(encoding="utf-8"), end="")   # PYTHON_FLAGS_FILE
//       sf.clear_flag(root, "Biology/zeta.docx", "rebuild")
//       print(sf.flags_path(root).read_text(encoding="utf-8"), end="")   # ..._AFTER_CLEAR
//   PY
//
// Python escapes every character outside printable ASCII (`\u00e9`, a surrogate pair for the
// emoji, `\u007f` for DEL), sorts the keys by code point and ends with a newline.
const PYTHON_FLAGS_FILE: &str = r#"{
  "Biology/Caf\u00e9 \u00e9.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": false
  },
  "Biology/del\u007f.pdf": {
    "auto_name": false,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/week3/notes.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/zeta.docx": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  },
  "Biology/\ud83d\ude00 notes.pdf": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  }
}
"#;
/// The same file after the worker's `clear_flag(.., "Biology/zeta.docx", "rebuild")`.
const PYTHON_FLAGS_FILE_AFTER_CLEAR: &str = r#"{
  "Biology/Caf\u00e9 \u00e9.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": false
  },
  "Biology/del\u007f.pdf": {
    "auto_name": false,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/week3/notes.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/\ud83d\ude00 notes.pdf": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  }
}
"#;

fn world(label: &str) -> World {
    let world = World::new(label);
    fs::create_dir_all(world.lib.local_dir()).unwrap();
    world
}

fn update(
    world: &World,
    source: &str,
    change: impl FnOnce(&mut SourceFlags),
) -> Result<SourceFlags, ApiError> {
    FlagsFile::open(world.root(), &world.lib.git, &world.lib.git)
        .unwrap()
        .update(source, change, Duration::from_millis(200))
}

#[test]
fn source_flags_round_trip_a_file_the_worker_wrote() {
    let world = world("flags-python");
    let path = world.flags_file();
    assert!(path.ends_with(".arbor/users/member@example.com/local/source-flags.json"));
    fs::write(&path, PYTHON_FLAGS_FILE).unwrap();

    assert_eq!(
        world.flags_of("Biology/week3/notes.pdf"),
        SourceFlags {
            auto_name: true,
            rebuild: false,
            replace_pending: true
        }
    );
    assert_eq!(
        world.flags_of("Biology/zeta.docx"),
        only(|f| f.rebuild = true)
    );
    assert_eq!(world.flags_of("Biology/other.pdf"), no_flags());
    // The keys Python escaped (`\u00e9`, a surrogate pair, `\u007f`) read back as the names.
    assert_eq!(
        world.flags_of("Biology/Café é.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(
        world.flags_of("Biology/😀 notes.pdf"),
        only(|f| f.rebuild = true)
    );
    assert_eq!(
        world.flags_of("Biology/del\u{7f}.pdf"),
        only(|f| f.replace_pending = true)
    );

    // A write that changes nothing leaves the worker's bytes alone.
    update(&world, "Biology/zeta.docx", |f| f.rebuild = true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
    // Clearing the last flag of an entry drops it, in the worker's exact format.
    update(&world, "Biology/zeta.docx", |f| f.rebuild = false).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        PYTHON_FLAGS_FILE_AFTER_CLEAR
    );
    // The other entry, and its two flags, survived.
    assert_eq!(
        world.flags_of("Biology/week3/notes.pdf"),
        SourceFlags {
            auto_name: true,
            rebuild: false,
            replace_pending: true
        }
    );
}

#[test]
fn source_flags_write_the_file_the_worker_writes() {
    let world = world("flags-rust");
    let path = world.flags_file();

    update(&world, "Biology/week3/notes.pdf", |f| f.auto_name = true).unwrap();
    update(&world, "Biology/zeta.docx", |f| f.rebuild = true).unwrap();
    update(&world, "Biology/week3/notes.pdf", |f| {
        f.replace_pending = true
    })
    .unwrap();
    update(&world, "Biology/Café é.pdf", |f| f.auto_name = true).unwrap();
    update(&world, "Biology/😀 notes.pdf", |f| f.rebuild = true).unwrap();
    update(&world, "Biology/del\u{7f}.pdf", |f| {
        f.replace_pending = true
    })
    .unwrap();

    // Byte for byte what the worker's `set_flag` calls leave (`PYTHON_FLAGS_FILE`): keys sorted,
    // two-space indent, every character outside printable ASCII escaped as `\uXXXX` (a surrogate
    // pair above U+FFFF), a trailing newline.
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
    update(&world, "Biology/zeta.docx", |f| f.rebuild = false).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        PYTHON_FLAGS_FILE_AFTER_CLEAR
    );
}

#[test]
fn source_flags_a_write_keeps_the_other_keys_and_entries_set_meanwhile() {
    let world = world("flags-keep");
    update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
    update(&world, "Biology/b.pdf", |f| f.rebuild = true).unwrap();
    // Another writer set `replace_pending` on the first entry after we read it.
    update(&world, "Biology/a.pdf", |f| f.replace_pending = true).unwrap();
    // This writer re-reads under the lock, so its own change cannot drop that key.
    let before = update(&world, "Biology/a.pdf", |f| f.rebuild = true).unwrap();

    assert_eq!(
        before,
        SourceFlags {
            auto_name: true,
            rebuild: false,
            replace_pending: true
        }
    );
    assert_eq!(
        world.flags_of("Biology/a.pdf"),
        SourceFlags {
            auto_name: true,
            rebuild: true,
            replace_pending: true
        }
    );
    assert_eq!(world.flags_of("Biology/b.pdf"), only(|f| f.rebuild = true));
}

#[test]
fn source_flags_an_entry_with_every_flag_false_is_removed_and_a_missing_file_reads_as_none() {
    let world = world("flags-empty");
    let path = world.flags_file();
    assert_eq!(world.flags_of("Biology/a.pdf"), no_flags());
    assert!(!path.exists());

    update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
    update(&world, "Biology/a.pdf", |f| f.auto_name = false).unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
    // Clearing a flag that is not there writes nothing, not even the file.
    let other = self::world("flags-no-write");
    update(&other, "Biology/a.pdf", |_| {}).unwrap();
    assert!(!other.flags_file().exists());
}

#[test]
fn source_flags_refuse_to_rewrite_a_damaged_file() {
    let world = world("flags-damaged");
    let path = world.flags_file();
    for damaged in ["not json", "[1, 2]", ""] {
        fs::write(&path, damaged).unwrap();
        let err = update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Io, "{damaged:?}");
        assert!(
            err.message.contains("damaged"),
            "{damaged:?}: {}",
            err.message
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
        // A reader treats it as empty.
        assert_eq!(world.flags_of("Biology/a.pdf"), no_flags());
        // The check an import makes before it copies says the same.
        let flags = FlagsFile::open(world.root(), &world.lib.git, &world.lib.git).unwrap();
        assert!(flags
            .ensure_changeable()
            .unwrap_err()
            .message
            .contains("damaged"));
    }
}

#[test]
fn source_flags_fail_without_changing_anything_when_the_lock_stays_held() {
    let world = world("flags-locked");
    let path = world.flags_file();
    fs::write(&path, PYTHON_FLAGS_FILE).unwrap();
    let held = world.hold_flags_lock();

    let started = Instant::now();
    let err = update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap_err();

    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::Io, FLAGS_FAILED)
    );
    assert_eq!(err.message, LOCK_FAILED);
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "gave up before the timeout"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
    drop(held);
    update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
    assert_eq!(
        world.flags_of("Biology/a.pdf"),
        only(|f| f.auto_name = true)
    );
}

/// A write that fails (the folder takes no new file) says what the system said, leaves no temp
/// file and no half-written flags file, and leaves the flags as they were.
#[test]
fn source_flags_a_write_that_fails_leaves_the_flags_as_they_were_and_no_temp() {
    let world = world("flags-write-fails");
    let path = world.flags_file();
    update(&world, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
    let before = fs::read(&path).unwrap();
    let local = world.lib.local_dir();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o500)).unwrap();
    if fs::File::create(local.join("probe")).is_ok() {
        // Running as root: nothing is refused here.
        fs::remove_file(local.join("probe")).unwrap();
        fs::set_permissions(&local, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let files_before = tree(&local);

    let err = update(&world, "Biology/b.pdf", |f| f.rebuild = true).unwrap_err();

    fs::set_permissions(&local, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(err.kind, ErrorKind::Io);
    assert!(err.message.contains("Permission denied"), "{}", err.message);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(tree(&local), files_before);
    assert_eq!(
        world.flags_of("Biology/a.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/b.pdf"), no_flags());
}

/// Names a library can hold, as keys of the file: whatever they are, the file stays text that
/// Python reads (printable ASCII only, every other character escaped) and what was written is read
/// back.
#[test]
fn source_flags_keep_awkward_names_as_keys_in_the_format_the_worker_reads() {
    let world = world("flags-awkward");
    let path = world.flags_file();
    let mut names: Vec<String> = common::awkward::all();
    names.extend(
        [
            "名前.txt",
            "Biology/\u{0}x.pdf",
            "a\"b\\c.pdf",
            "\u{1f469}\u{200d}\u{1f469}.pdf",
        ]
        .map(String::from),
    );
    let flags = FlagsFile::open(world.root(), &world.lib.git, &world.lib.git).unwrap();
    for name in &names {
        let key = format!("Biology/{name}");
        flags
            .update(&key, |f| f.rebuild = true, Duration::from_millis(200))
            .unwrap();
        assert_eq!(flags.read(&key), only(|f| f.rebuild = true), "{key:?}");
    }
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.bytes()
            .all(|b| b == b'\n' || (b' '..=b'~').contains(&b)),
        "the file has a character the worker would have escaped"
    );
    assert!(text.ends_with("}\n"));
    // The entries are what was written; `serde_json` lists keys in code point order, as the
    // worker's `sort_keys` does.
    let parsed: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text).unwrap();
    let mut expected: Vec<String> = names.iter().map(|n| format!("Biology/{n}")).collect();
    expected.sort();
    expected.dedup();
    assert_eq!(parsed.keys().cloned().collect::<Vec<_>>(), expected);
}

/// The worker reads a flag as `bool(value)`: a hand-edited file with `1` or `"yes"` sets it.
#[test]
fn source_flags_read_a_set_flag_by_its_truth_as_the_worker_does() {
    let world = world("flags-truthy");
    let cases: [(&str, serde_json::Value, bool); 14] = [
        ("true", serde_json::json!(true), true),
        ("false", serde_json::json!(false), false),
        ("one", serde_json::json!(1), true),
        ("zero", serde_json::json!(0), false),
        ("minus", serde_json::json!(-3), true),
        ("float", serde_json::json!(0.5), true),
        ("float-zero", serde_json::json!(0.0), false),
        ("text", serde_json::json!("yes"), true),
        ("text-false", serde_json::json!("false"), true),
        ("empty-text", serde_json::json!(""), false),
        ("list", serde_json::json!([0]), true),
        ("empty-list", serde_json::json!([]), false),
        ("fields", serde_json::json!({"a": null}), true),
        ("null", serde_json::Value::Null, false),
    ];
    let mut doc = serde_json::Map::new();
    for (name, value, _) in &cases {
        doc.insert(
            format!("Biology/{name}.pdf"),
            serde_json::json!({ "auto_name": value }),
        );
    }
    fs::write(
        world.flags_file(),
        serde_json::Value::Object(doc).to_string(),
    )
    .unwrap();

    for (name, value, set) in &cases {
        assert_eq!(
            world.flags_of(&format!("Biology/{name}.pdf")).auto_name,
            *set,
            "{value}"
        );
    }
    let mut expected: Vec<String> = cases
        .iter()
        .filter(|(_, _, set)| *set)
        .map(|(name, _, _)| format!("Biology/{name}.pdf"))
        .collect();
    expected.sort();
    let file = FlagsFile::open(world.root(), &world.lib.git, &world.lib.git).unwrap();
    assert_eq!(file.auto_named(), expected);
}

/// A file that is not a JSON object has no flagged source, as the worker reads it.
#[test]
fn source_flags_name_no_flagged_source_for_a_file_that_is_missing_or_damaged() {
    let world = world("flags-auto-named-none");
    let file = FlagsFile::open(world.root(), &world.lib.git, &world.lib.git).unwrap();
    assert!(file.auto_named().is_empty());
    for body in ["not json", "[1, 2]", "", "null"] {
        fs::write(world.flags_file(), body).unwrap();
        assert!(file.auto_named().is_empty(), "{body:?}");
    }
}

/// Every library of these tests is made by `library_in`, in the test's own scratch folder.
#[test]
fn the_library_of_a_world_lies_in_its_scratch_folder() {
    let world = World::with_class("scratch");
    common::assert_library_is_scratch(&world.lib.scratch, world.root());
}
