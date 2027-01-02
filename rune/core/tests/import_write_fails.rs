//! A copy whose write fails partway: the error says what the system said and names the file, no
//! temp file and no half-written file is left under any name, the flags are as they were, and what
//! the import had copied before is taken back. The failure is a size limit on the process (a write
//! past it is `EFBIG`), so the scenarios run in a child process of their own.

mod common;

use std::fs;

use arbor_core::import::ImportChoice::{KeepBoth, Replace, Update};
use arbor_core::ErrorKind;
use common::import_world::{no_flags, temp_leftovers, World};
use common::{child_root, run_in_child, Scratch};

/// Larger than the room a file is given, so that the first chunk is written and a later one fails.
const BIG: usize = 300_000;
const ROOM: u64 = 100_000;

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

fn assert_too_large(error: &arbor_core::ApiError, name: &str) {
    assert_eq!(error.kind, ErrorKind::Io, "{error:?}");
    assert!(
        error
            .message
            .starts_with(&format!("Couldn't copy {name}: ")),
        "{}",
        error.message
    );
    assert!(error.message.contains("too large"), "{}", error.message);
}

/// Runs in a child process (the size limit is the process's own).
#[test]
fn child_a_copy_that_fails_partway() {
    let Some(_) = child_root() else { return };
    let world = World::digested("write-fails");
    let course = world.course();
    let big = vec![b'a'; BIG];
    let new_file = world.inbox_file("fresh.pdf", &big);
    let clashing = world.inbox_file("lecture.pdf", &big);
    let before = world.names_in(&course);
    limit_file_size(ROOM);

    // 1. A new file: some of it is written, then the write fails; nothing is left under its name.
    let error = world.import(&[&new_file]).run().unwrap_err();
    assert_too_large(&error, "fresh.pdf");
    assert_eq!(world.names_in(&course), before);

    // 2. A file kept beside a stored one, which comes with a flag: none is left, and no flag.
    let error = world
        .import(&[&clashing])
        .choice(&clashing, KeepBoth)
        .run()
        .unwrap_err();
    // The error names the picked file, not the name it was to be kept under.
    assert_too_large(&error, "lecture.pdf");
    assert_eq!(world.names_in(&course), before);
    assert_eq!(world.flags_of("Biology/lecture-2.pdf"), no_flags());

    // 3. A stored file written over, which comes with a flag: the old file is whole, no temp is
    // left, and the flag is as it was.
    for choice in [Update, Replace] {
        let error = world
            .import(&[&clashing])
            .choice(&clashing, choice)
            .run()
            .unwrap_err();
        assert_too_large(&error, "lecture.pdf");
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
        assert_eq!(world.names_in(&course), before);
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    }

    // 4. A batch: the small file that went in before the failing one is taken back.
    let small = world.inbox_file("small.pdf", b"%PDF-small");
    let error = world.import(&[&small, &new_file]).run().unwrap_err();
    assert_too_large(&error, "fresh.pdf");
    assert_eq!(world.names_in(&course), before);

    // 5. The same picks with room to write go through, once each.
    limit_file_size(u64::MAX / 2);
    let imported = world.import(&[&small, &new_file]).run().unwrap();
    assert_eq!(imported, vec!["small.pdf", "fresh.pdf"]);
    println!("write scenarios done");
}

#[test]
fn a_copy_that_fails_partway_says_why_and_leaves_no_file_and_no_flag() {
    let scratch = Scratch::new();
    let out = run_in_child("child_a_copy_that_fails_partway", &scratch, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("write scenarios done"), "{stdout}");
    scratch.assert_decoy_empty();
}

/// Every library of these tests is made by `library_in`, in the test's own scratch folder.
#[test]
fn the_library_of_a_world_lies_in_its_scratch_folder() {
    let world = World::with_class("scratch");
    common::assert_library_is_scratch(&world.lib.scratch, world.root());
}
