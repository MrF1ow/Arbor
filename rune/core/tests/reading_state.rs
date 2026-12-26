//! Reading state: the ported v0.6.3 tests, the file as v0.6.3 writes it, and how it reads when it
//! isn't what it should be. Every library is made with `library_in`.

mod common;

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::thread;

use arbor_core::reading_state::ReadingState;
use arbor_core::ErrorKind;
use common::files::{self, leftovers, Lib};
use common::{library_in, Scratch};

fn lib() -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    Lib::init(scratch, root)
}

fn state(lib: &Lib) -> ReadingState<'_> {
    ReadingState {
        names: &lib.git,
        clock: &lib.clock,
    }
}

fn reading_file(lib: &Lib) -> std::path::PathBuf {
    lib.local_dir().join("reading.json")
}

#[test]
fn write_keeps_furthest_fraction() {
    let lib = lib();
    let digest = "Biology/digests/lec.md";
    state(&lib).write(&lib.root, digest, 0.4).unwrap();
    state(&lib).write(&lib.root, digest, 0.2).unwrap();
    let read = state(&lib).read(&lib.root).unwrap();
    assert_eq!(read[digest]["fraction"].as_f64(), Some(0.4));
}

#[test]
fn removing_a_lecture_deletes_only_its_entry_so_it_reads_as_unread() {
    let lib = lib();
    let gone = "Bio/digests/2026-01-01.md";
    let kept = "Bio/digests/2026-01-02.md";
    state(&lib).write(&lib.root, gone, 0.95).unwrap();
    state(&lib).write(&lib.root, kept, 0.4).unwrap();

    assert!(state(&lib).remove(&lib.root, gone).unwrap());

    let read = state(&lib).read(&lib.root).unwrap();
    let entries = read.as_object().unwrap();
    assert!(
        !entries.contains_key(gone),
        "the replaced lecture reads as unread"
    );
    assert_eq!(
        entries[kept]["fraction"].as_f64(),
        Some(0.4),
        "another lecture's entry is untouched"
    );
    // Safe to run twice: a second removal finds nothing and says so.
    assert!(!state(&lib).remove(&lib.root, gone).unwrap());
}

#[test]
fn removing_an_entry_that_was_never_written_creates_no_file() {
    let lib = lib();
    assert!(!state(&lib).remove(&lib.root, "Bio/digests/a.md").unwrap());
    assert!(!reading_file(&lib).exists());
}

#[test]
fn removing_an_entry_rejects_an_invalid_digest_path() {
    let lib = lib();
    let error = state(&lib).remove(&lib.root, files::UP_MD).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(error.message, "Invalid digest path");
}

#[test]
fn fraction_at_least_ninety_marks_read() {
    let lib = lib();
    let digest = "Bio/digests/a.md";
    state(&lib).write(&lib.root, digest, 0.95).unwrap();
    assert_eq!(
        state(&lib).read(&lib.root).unwrap()[digest]["read"].as_bool(),
        Some(true)
    );
    state(&lib)
        .write(&lib.root, "Bio/digests/b.md", 0.89)
        .unwrap();
    assert_eq!(
        state(&lib).read(&lib.root).unwrap()["Bio/digests/b.md"]["read"].as_bool(),
        Some(false)
    );
}

#[test]
fn rejects_invalid_digest_paths() {
    let lib = lib();
    for digest in [
        files::UP_MD,
        files::ABSOLUTE_MD,
        "Bio/notes/a.md",
        files::UP_IN_DIGEST,
    ] {
        assert!(
            state(&lib).write(&lib.root, digest, 0.5).is_err(),
            "expected rejection for {digest}"
        );
    }
    assert!(
        !reading_file(&lib).exists(),
        "a refused write makes no file"
    );
}

#[test]
fn file_under_user_local_reading_json() {
    let lib = lib();
    state(&lib)
        .write(&lib.root, "Chem/digests/w1.md", 0.1)
        .unwrap();
    assert!(reading_file(&lib).is_file());
}

#[test]
fn missing_or_corrupt_file_reads_empty() {
    let lib = lib();
    assert!(state(&lib)
        .read(&lib.root)
        .unwrap()
        .as_object()
        .unwrap()
        .is_empty());
    fs::create_dir_all(lib.local_dir()).unwrap();
    fs::write(reading_file(&lib), b"{not json").unwrap();
    assert!(state(&lib)
        .read(&lib.root)
        .unwrap()
        .as_object()
        .unwrap()
        .is_empty());
    assert_eq!(
        fs::read_to_string(reading_file(&lib)).unwrap(),
        "{not json",
        "a read never repairs it"
    );
}

#[test]
fn concurrent_writes_preserve_max_fraction_per_digest() {
    let lib = Arc::new(lib());
    let same_digest = "Physics/digests/ch1.md";
    let digests = [
        "Biology/digests/a.md",
        "Chem/digests/b.md",
        same_digest,
        "Math/digests/c.md",
    ];
    let fraction_for = |round: u32, i: usize, digest: &str| {
        if digest == same_digest {
            if round.is_multiple_of(2) {
                (round as f64 + 1.0) / 100.0
            } else {
                0.01
            }
        } else {
            ((round + i as u32) as f64 + 1.0) / 50.0
        }
    };
    let mut handles = Vec::new();
    for round in 0..50u32 {
        for (i, digest) in digests.iter().enumerate() {
            let lib = Arc::clone(&lib);
            let digest = digest.to_string();
            let fraction = fraction_for(round, i, &digest);
            handles.push(thread::spawn(move || {
                state(&lib).write(&lib.root, &digest, fraction)
            }));
        }
    }
    let mut max_by_digest: HashMap<String, f64> = HashMap::new();
    for round in 0..50u32 {
        for (i, digest) in digests.iter().enumerate() {
            let fraction = fraction_for(round, i, digest).clamp(0.0, 1.0);
            let entry = max_by_digest.entry(digest.to_string()).or_insert(0.0);
            if fraction > *entry {
                *entry = fraction;
            }
        }
    }
    for handle in handles {
        handle.join().unwrap().expect("concurrent write failed");
    }
    let read = state(&lib).read(&lib.root).unwrap();
    for digest in digests {
        let stored = read[digest]["fraction"]
            .as_f64()
            .expect("digest missing after the writes");
        let expected = max_by_digest[digest];
        assert!(
            (stored - expected).abs() < 1e-9,
            "{digest}: {stored} vs {expected}"
        );
    }
    assert!(leftovers(&lib.local_dir()).is_empty());
}

#[test]
fn removing_entries_while_others_are_written_loses_neither() {
    let lib = Arc::new(lib());
    let gone = |n: usize| format!("Biology/digests/gone-{n}.md");
    let kept = |n: usize| format!("Biology/digests/kept-{n}.md");
    let rounds = 40usize;
    for n in 0..rounds {
        state(&lib).write(&lib.root, &gone(n), 0.5).unwrap();
    }
    let mut handles = Vec::new();
    for n in 0..rounds {
        let (writer, remover) = (Arc::clone(&lib), Arc::clone(&lib));
        let (gone, kept) = (gone(n), kept(n));
        handles.push(thread::spawn(move || {
            state(&writer).write(&writer.root, &kept, 0.5).unwrap();
        }));
        handles.push(thread::spawn(move || {
            assert!(state(&remover).remove(&remover.root, &gone).unwrap());
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let read = state(&lib).read(&lib.root).unwrap();
    for n in 0..rounds {
        assert!(read.get(gone(n)).is_none(), "{} came back", gone(n));
        assert!(read.get(kept(n)).is_some(), "{} was lost", kept(n));
    }
}

// ---- the file, as v0.6.3 writes it ---------------------------------------------------------

#[test]
fn the_file_is_pretty_with_a_final_newline_and_the_digests_in_key_order() {
    let lib = lib();
    for digest in ["Chem/digests/b.md", "Bio/digests/a.md"] {
        state(&lib).write(&lib.root, digest, 0.5).unwrap();
    }
    let text = fs::read_to_string(reading_file(&lib)).unwrap();
    assert!(text.ends_with("}\n"), "{text}");
    assert!(text.starts_with("{\n  \"version\": 1,\n  \"digests\": {\n    \"Bio/digests/a.md\": {\n      \"fraction\": 0.5,\n      \"last_opened\": \"2026-12-23T10:11:12Z\"\n    },\n    \"Chem/digests/b.md\""), "{text}");
}

#[test]
fn a_fraction_is_kept_between_zero_and_one() {
    let lib = lib();
    state(&lib)
        .write(&lib.root, "Bio/digests/a.md", 1.7)
        .unwrap();
    state(&lib)
        .write(&lib.root, "Bio/digests/b.md", -3.0)
        .unwrap();
    let read = state(&lib).read(&lib.root).unwrap();
    assert_eq!(read["Bio/digests/a.md"]["fraction"].as_f64(), Some(1.0));
    assert_eq!(read["Bio/digests/b.md"]["fraction"].as_f64(), Some(0.0));
}

#[test]
fn a_file_of_another_version_or_with_a_wrong_type_reads_empty_and_a_write_replaces_it() {
    let lib = lib();
    fs::create_dir_all(lib.local_dir()).unwrap();
    for text in [
        r#"{"version":2,"digests":{"Bio/digests/a.md":{"fraction":0.9,"last_opened":"x"}}}"#,
        r#"{"version":1,"digests":{"Bio/digests/a.md":{"fraction":"high","last_opened":"x"}}}"#,
        r#"{"version":1,"digests":[]}"#,
    ] {
        fs::write(reading_file(&lib), text).unwrap();
        assert!(
            state(&lib)
                .read(&lib.root)
                .unwrap()
                .as_object()
                .unwrap()
                .is_empty(),
            "{text}"
        );
    }
    state(&lib)
        .write(&lib.root, "Bio/digests/b.md", 0.3)
        .unwrap();
    let read = state(&lib).read(&lib.root).unwrap();
    assert_eq!(read.as_object().unwrap().len(), 1);
}

#[test]
fn a_link_where_the_state_goes_is_replaced_and_never_written_through() {
    let lib = lib();
    let lecture = lib.root.join("lecture.md");
    fs::write(&lecture, "# Lecture\n").unwrap();
    let digest = "Biology/digests/lec.md";
    fs::create_dir_all(lib.local_dir()).unwrap();
    std::os::unix::fs::symlink(&lecture, reading_file(&lib)).unwrap();
    state(&lib).write(&lib.root, digest, 0.5).unwrap();
    assert_eq!(fs::read_to_string(&lecture).unwrap(), "# Lecture\n");
    // The same for a removal, on a state that is a link to a real one.
    let elsewhere = lib.root.join("state.json");
    fs::rename(reading_file(&lib), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, reading_file(&lib)).unwrap();
    let before = fs::read_to_string(&elsewhere).unwrap();
    assert!(state(&lib).remove(&lib.root, digest).unwrap());
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), before);
    assert_eq!(
        state(&lib).read(&lib.root).unwrap(),
        serde_json::json!({}),
        "the entry is gone from the state"
    );
}
