//! What an import does when something goes wrong or moves under it: the repo lock and the flags
//! lock, a copy that fails, a name another writer takes, a sync that pulls while the import
//! waits, and what a failed import takes back. Every library is a git repository of the test's
//! own scratch folder.

mod common;

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use arbor_core::import::picked::{CopyError, Picked, ReadHooks};
use arbor_core::import::ImportChoice::{KeepBoth, Rebuild, Replace, Update};
use arbor_core::import::{copy_to_free_name, overwrite_via_temp};
use arbor_core::ApiError;
use arbor_core::ErrorKind;
use common::import_world::{
    digested_manifest, no_flags, only, rewrite_later, temp_leftovers, while_a_sync_pulls,
    write_course_manifest, World, FLAGS_FAILED, HASH_V2, LIBRARY_BUSY,
};
use serde_json::json;

/// An import that holds the library's repo lock at the moment it copies. The copy reads the pick
/// a third time (to check it, to hash it for the clash, to copy it), so the lock is asked about
/// there, from a handle of its own: it can't be had while the import holds it.
#[test]
fn import_takes_the_repo_lock_for_the_flag_write_and_the_copy() {
    let world = World::digested("repo-lock");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let opens = std::cell::Cell::new(0usize);
    let held_at_the_copy = std::cell::Cell::new(None);
    let look = |_: &std::path::Path| {
        opens.set(opens.get() + 1);
        if opens.get() == 3 {
            held_at_the_copy.set(Some(world.repo_lock_is_held()));
        }
    };

    let imported = world
        .import(&[&pick])
        .choice(&pick, Replace)
        .run_with(&ReadHooks {
            before_open: &look,
            ..ReadHooks::none()
        })
        .unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(opens.get(), 3);
    assert_eq!(held_at_the_copy.get(), Some(true));
    assert!(
        world.repo_lock_comes_free(),
        "the lock was kept after the import"
    );
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture.pdf"),
        only(|f| f.replace_pending = true)
    );
}

/// A sync holds the lock; the import plans, waits for it, and goes ahead once the sync lets go.
#[test]
fn import_waits_for_a_sync_to_let_go_of_the_repo_lock() {
    let world = World::digested("repo-lock-wait");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let (imported, _) = while_a_sync_pulls(
        &world,
        || {},
        |hooks| {
            world
                .import(&[&pick])
                .choice(&pick, Replace)
                .waits(Duration::from_secs(30), Duration::from_secs(5))
                .run_with(hooks)
        },
    );

    assert_eq!(imported.unwrap(), vec!["lecture.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
}

#[test]
fn import_gives_up_and_changes_nothing_when_the_repo_lock_stays_held() {
    let world = World::digested("repo-lock-timeout");
    let held = world.hold_repo_lock();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let err = world
        .import(&[&pick])
        .choice(&pick, Replace)
        .waits(Duration::from_millis(250), Duration::from_secs(1))
        .run()
        .unwrap_err();

    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::Busy, LIBRARY_BUSY)
    );
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    drop(held);
}

#[test]
fn import_changes_nothing_when_the_flags_lock_stays_held() {
    let world = World::digested("flags-lock");
    let held = world.hold_flags_lock();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let err = world.choose(&pick, Replace).unwrap_err();

    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::Io, FLAGS_FAILED)
    );
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    drop(held);
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    let kept = world.choose(&pick, KeepBoth);
    assert_eq!(kept.unwrap(), vec!["lecture-2.pdf"]);
}

#[test]
fn import_names_the_file_a_copy_failed_on_and_takes_its_flag_back() {
    let world = World::digested("copy-fails");
    let course = world.course();
    // The stored path is now a directory, so writing the file there fails.
    fs::remove_file(course.join("lecture.pdf")).unwrap();
    fs::create_dir(course.join("lecture.pdf")).unwrap();
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-new");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let err = world
        .import(&[&fresh, &pick])
        .choice(&pick, Replace)
        .run()
        .unwrap_err();

    assert_eq!(err.kind, ErrorKind::Io);
    assert!(err.message.contains("lecture.pdf"), "{}", err.message);
    // The failed file's flag is undone and its temp file is gone, and the file copied before the
    // failure is taken back: a retry must not find it as a clash.
    assert!(!course.join("fresh.pdf").exists());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
}

#[test]
fn import_with_a_damaged_flags_file_copies_nothing_and_a_retry_adds_no_second_copy() {
    let world = World::digested("damaged-flags");
    let course = world.course();
    let fresh = world.inbox_file("new.pdf", b"%PDF-new");
    let clash = world.inbox_file("lecture.pdf", b"%PDF-v2");
    fs::create_dir_all(world.lib.local_dir()).unwrap();
    fs::write(world.flags_file(), b"not json").unwrap();
    let before = world.names_in(&course);

    let err = world.import(&[&fresh, &clash]).run().unwrap_err();

    assert_eq!(err.kind, ErrorKind::Io);
    assert!(err.message.contains("damaged"), "{}", err.message);
    assert_eq!(world.names_in(&course), before);
    // The flags file is fixed and the same two files are picked again: each is stored once.
    fs::remove_file(world.flags_file()).unwrap();
    let imported = world.import(&[&fresh, &clash]).run().unwrap();
    assert_eq!(imported, vec!["new.pdf", "lecture-2.pdf"]);
    let mut expected = before;
    expected.extend(["lecture-2.pdf".to_string(), "new.pdf".to_string()]);
    expected.sort();
    assert_eq!(world.names_in(&course), expected);
}

/// The first pick is an update, which writes over the stored file and sets no flag; the second one
/// would set a flag. The update can't be taken back, so the damage has to be found before it.
#[test]
fn import_with_a_damaged_flags_file_updates_no_stored_file_earlier_in_the_batch() {
    let world = World::digested("damaged-flags-update");
    let course = world.course();
    fs::write(course.join("notes.pdf"), b"%PDF-notes").unwrap();
    let update = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let keep = world.inbox_file("notes.pdf", b"%PDF-notes-2");
    fs::create_dir_all(world.lib.local_dir()).unwrap();
    fs::write(world.flags_file(), b"not json").unwrap();
    let before = world.names_in(&course);

    let err = world
        .import(&[&update, &keep])
        .choice(&update, Update)
        .choice(&keep, KeepBoth)
        .run()
        .unwrap_err();

    assert_eq!(err.kind, ErrorKind::Io);
    assert!(err.message.contains("damaged"), "{}", err.message);
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
    assert_eq!(world.names_in(&course), before);
}

/// The first import made `fresh.pdf`; a second one, asked to update it, wrote its own file over it
/// and was told it is stored. The first import then fails: the file it takes back is not the
/// second one's.
#[test]
fn a_failed_import_takes_back_no_file_another_import_wrote_over_its_own() {
    let world = World::with_class("two-imports");
    let first = world.file_in("a", "fresh.pdf", b"%PDF-first");
    let fails = world.file_in("a", "other.pdf", &vec![b'x'; 200_000]);
    let second = world.file_in("b", "fresh.pdf", b"%PDF-second");
    let second_result = std::cell::RefCell::new(None);
    let step_in = |path: &std::path::Path, _: u64| {
        if path.to_str() == Some(fails.as_str()) && second_result.borrow().is_none() {
            *second_result.borrow_mut() = Some(world.choose(&second, Update));
            rewrite_later(path, b"%PDF-changed");
        }
    };

    let err = world
        .import(&[&first, &fails])
        .run_with(&ReadHooks {
            after_chunk: &step_in,
            ..ReadHooks::none()
        })
        .unwrap_err();

    assert!(err.message.contains("changed while"), "{}", err.message);
    assert_eq!(second_result.take().unwrap().unwrap(), ["fresh.pdf"]);
    let course = world.course();
    assert_eq!(world.names_in(&course), ["fresh.pdf"]);
    assert_eq!(fs::read(course.join("fresh.pdf")).unwrap(), b"%PDF-second");
}

/// The name is another writer's by the time the copy to it fails: that file is not the copy.
#[test]
fn a_copy_that_fails_removes_no_file_that_took_its_name_meanwhile() {
    let world = World::with_class("name-taken-over");
    let pick = world.inbox_file("a.pdf", b"%PDF-picked");
    let dest = world.course().join("a.pdf");
    let theirs = world.inbox_file("theirs.pdf", b"%PDF-theirs");
    let step_in = |path: &std::path::Path, _: u64| {
        // Once: the changed file can have a chunk more.
        if fs::rename(&theirs, &dest).is_ok() {
            rewrite_later(path, b"%PDF-changed");
        }
    };

    let err = world
        .import(&[&pick])
        .run_with(&ReadHooks {
            after_chunk: &step_in,
            ..ReadHooks::none()
        })
        .unwrap_err();

    assert!(err.message.contains("changed while"), "{}", err.message);
    assert_eq!(fs::read(&dest).unwrap(), b"%PDF-theirs");
}

/// The manifest has the source, its file is gone when the import looks and is there again when it
/// copies: nothing was chosen about that file, so it stays.
#[test]
fn import_writes_over_no_file_that_landed_at_a_missing_sources_name() {
    for choice in [Update, Rebuild, Replace] {
        let world = World::digested("landed-at-missing");
        let stored = world.course().join("lecture.pdf");
        fs::remove_file(&stored).unwrap();
        let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
        let land = || fs::write(&stored, b"%PDF-landed").unwrap();

        let err = world
            .import(&[&pick])
            .choice(&pick, choice)
            .race(&land)
            .run()
            .unwrap_err();

        assert_eq!(
            (err.kind, err.message.as_str()),
            (
                ErrorKind::Io,
                "Couldn't copy lecture.pdf: File exists (os error 17)"
            ),
            "{choice:?}"
        );
        assert_eq!(fs::read(&stored).unwrap(), b"%PDF-landed", "{choice:?}");
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    }
}

/// A source whose file was gone is a file the import made, so a failure later in the batch takes
/// it back with its flag.
#[test]
fn a_failed_import_takes_back_the_file_it_made_for_a_missing_source() {
    let world = World::digested("missing-taken-back");
    let course = world.course();
    fs::remove_file(course.join("lecture.pdf")).unwrap();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let fails = world.inbox_file("other.pdf", b"%PDF-other");
    let step_in = |path: &std::path::Path, _: u64| {
        if path.to_str() == Some(fails.as_str()) {
            assert!(course.join("lecture.pdf").exists());
            rewrite_later(path, b"%PDF-changed");
        }
    };

    world
        .import(&[&pick, &fails])
        .choice(&pick, Rebuild)
        .run_with(&ReadHooks {
            after_chunk: &step_in,
            ..ReadHooks::none()
        })
        .unwrap_err();

    assert!(!course.join("lecture.pdf").exists());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

/// The worker changes another flag of the same source while the import copies. The failed import
/// takes back the one it set and not the worker's.
#[test]
fn a_failed_import_takes_back_only_the_flags_it_set() {
    for missing in [false, true] {
        for (choice, set_before) in [(Rebuild, false), (Replace, false), (Rebuild, true)] {
            let world = World::digested("flags-of-two");
            if missing {
                fs::remove_file(world.course().join("lecture.pdf")).unwrap();
            }
            if set_before {
                world.set_flags("Biology/lecture.pdf", |f| f.rebuild = true);
            }
            let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
            // The pick is read for its hash too, before the plan: the worker comes in at the copy.
            let copying = std::cell::Cell::new(false);
            let planned = || copying.set(true);
            let step_in = |path: &std::path::Path, _: u64| {
                if !copying.get() {
                    return;
                }
                assert_ne!(world.flags_of("Biology/lecture.pdf"), no_flags());
                world.set_flags("Biology/lecture.pdf", |f| f.auto_name = true);
                rewrite_later(path, b"%PDF-changed");
            };

            world
                .import(&[&pick])
                .choice(&pick, choice)
                .race(&planned)
                .run_with(&ReadHooks {
                    after_chunk: &step_in,
                    ..ReadHooks::none()
                })
                .unwrap_err();

            assert_eq!(
                world.flags_of("Biology/lecture.pdf"),
                only(|f| {
                    f.auto_name = true;
                    f.rebuild = set_before;
                }),
                "{choice:?}, missing: {missing}"
            );
        }
    }
}

/// A folder nothing can be made in. Dropped, it can be written to again.
struct ReadOnly(std::path::PathBuf);

impl ReadOnly {
    fn new(dir: std::path::PathBuf) -> ReadOnly {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        ReadOnly(dir)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// The pick's name differs from the stored file's in case only: the error names the stored file,
/// which is the one that was not written.
#[test]
fn import_that_cannot_write_over_a_stored_file_names_the_stored_file() {
    for choice in [Update, Rebuild, Replace] {
        let world = World::digested("overwrite-read-only");
        let course = world.course();
        let pick = world.inbox_file("LECTURE.PDF", b"%PDF-v2");
        let read_only = ReadOnly::new(course.clone());

        let err = world.choose(&pick, choice).unwrap_err();

        drop(read_only);
        assert_eq!(
            (err.kind, err.message.as_str()),
            (
                ErrorKind::Io,
                "Couldn't copy lecture.pdf: Permission denied (os error 13)"
            ),
            "{choice:?}"
        );
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    }
}

#[test]
fn import_takes_back_the_copies_it_made_when_a_later_flag_write_times_out() {
    let world = World::digested("flags-lock-batch");
    let course = world.course();
    let held = world.hold_flags_lock();
    let fresh = world.inbox_file("new.pdf", b"%PDF-new");
    let clash = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let before = world.names_in(&course);

    // `new.pdf` is copied first; the flag of `lecture-2.pdf` then can't be written.
    let err = world.import(&[&fresh, &clash]).run().unwrap_err();

    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::Io, FLAGS_FAILED)
    );
    assert_eq!(world.names_in(&course), before);
    drop(held);
    let imported = world.import(&[&fresh, &clash]).run().unwrap();
    assert_eq!(imported, vec!["new.pdf", "lecture-2.pdf"]);
}

#[test]
fn import_takes_back_a_kept_copy_and_its_flag_when_a_later_file_fails() {
    let world = World::digested("batch-takes-back");
    let course = world.course();
    // `notes.pdf` is on disk with no manifest entry: a pick of that name is kept beside it.
    fs::write(course.join("notes.pdf"), b"%PDF-notes").unwrap();
    // The stored path of `lecture.pdf` is a directory, so writing the file there fails.
    fs::remove_file(course.join("lecture.pdf")).unwrap();
    fs::create_dir(course.join("lecture.pdf")).unwrap();
    let notes = world.inbox_file("notes.pdf", b"%PDF-new-notes");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let before = world.names_in(&course);

    let err = world
        .import(&[&notes, &fresh, &pick])
        .choice(&pick, Replace)
        .run()
        .unwrap_err();

    assert!(err.message.contains("lecture.pdf"), "{}", err.message);
    assert_eq!(world.names_in(&course), before);
    assert_eq!(world.flags_of("Biology/notes-2.pdf"), no_flags());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

#[test]
fn import_takes_back_only_its_own_copy_when_a_file_took_the_planned_name_meanwhile() {
    let world = World::digested("batch-not-ours");
    let course = world.course();
    fs::remove_file(course.join("lecture.pdf")).unwrap();
    fs::create_dir(course.join("lecture.pdf")).unwrap();
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-picked");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let theirs = course.join("fresh.pdf");
    // A sync pulls `fresh.pdf` after the plan: the picked file lands as `fresh-2.pdf`, and the
    // failing update after it takes that copy back, and only that one.
    let appear = || fs::write(&theirs, b"%PDF-theirs").unwrap();

    let err = world
        .import(&[&fresh, &pick])
        .choice(&pick, Update)
        .race(&appear)
        .run()
        .unwrap_err();

    assert!(err.message.contains("lecture.pdf"), "{}", err.message);
    assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
    assert!(!course.join("fresh-2.pdf").exists());
    assert_eq!(world.flags_of("Biology/fresh-2.pdf"), no_flags());
}

#[test]
fn import_of_new_files_never_waits_for_the_repo_lock() {
    let world = World::digested("no-lock-for-new-files");
    let held = world.hold_repo_lock();
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");

    let imported = world
        .import(&[&fresh])
        .waits(Duration::from_millis(100), Duration::from_millis(100))
        .run()
        .unwrap();

    // A sync holds the lock, and a file nothing else has the name of goes in regardless.
    assert_eq!(imported, vec!["fresh.pdf"]);
    assert_eq!(
        fs::read(world.course().join("fresh.pdf")).unwrap(),
        b"%PDF-fresh"
    );
    drop(held);
}

// ---- the plan is made again under the lock -------------------------------------------------

#[test]
fn import_reads_an_unchanged_picked_file_for_its_hash_once_across_both_plans() {
    let world = World::digested("hash-once");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    // A sync holds the lock a while: the import plans, waits, and plans again.
    let (imported, opens) = while_a_sync_pulls(
        &world,
        || {},
        |hooks| {
            world
                .import(&[&pick])
                .choice(&pick, Rebuild)
                .run_with(hooks)
        },
    );

    assert_eq!(imported.unwrap(), vec!["lecture.pdf"]);
    // Once to check it, once for the hash, once for the copy.
    assert_eq!(opens, 3, "the clashing file was hashed more than once");
}

#[test]
fn import_looks_at_its_folder_again_when_a_pull_made_it_a_link_out_of_the_library() {
    let world = World::with_class("folder-swapped");
    world.write_manifest(
        "Biology",
        json!({"version": 2, "records": [], "sources": {
            "Biology/Unit 2/lecture.pdf": {"source_hash": HASH_V2},
        }}),
    );
    world.file_in("Biology/Unit 2", "lecture.pdf", b"%PDF-v2");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v3");
    let folder = world.course().join("Unit 2");
    let outside = world.lib.scratch.dir.path().join("outside");
    let (from, to) = (folder.clone(), outside.clone());

    let (imported, _) = while_a_sync_pulls(
        &world,
        move || {
            fs::rename(&from, &to).unwrap();
            std::os::unix::fs::symlink(&to, &from).unwrap();
        },
        |hooks| {
            world
                .import(&[&pick])
                .sub("Unit 2")
                .choice(&pick, KeepBoth)
                .run_with(hooks)
        },
    );

    let error = imported.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert_eq!(world.names_in(&outside), vec!["lecture.pdf"]);
}

#[test]
fn import_reads_a_picked_file_that_changed_while_it_waited_for_the_lock_again() {
    let world = World::digested("hash-changed");
    let course = world.course();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let picked_path = world.inbox_path("lecture.pdf");

    // While the import waits, the file is saved again with the bytes that were digested (the same
    // length as before): the first hash is stale.
    let (imported, opens) = while_a_sync_pulls(
        &world,
        move || rewrite_later(&picked_path, b"%PDF-v1"),
        |hooks| {
            world
                .import(&[&pick])
                .choice(&pick, Rebuild)
                .run_with(hooks)
        },
    );

    // It has the stored hash now: nothing is copied or flagged.
    assert_eq!(imported.unwrap(), Vec::<String>::new());
    // Once to check it, and one hash for each plan.
    assert_eq!(opens, 3);
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

#[test]
fn import_plans_again_once_it_holds_the_repo_lock_and_copies_no_file_a_pull_made_stored() {
    let world = World::digested("replan-stored-hash");
    let course = world.course();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    // A collaborator digested exactly the picked bytes: the pull brings their manifest. Only the
    // manifest is pulled here, so a copy would show in the stored file.
    let pulled = world.root().to_path_buf();

    let (imported, _) = while_a_sync_pulls(
        &world,
        move || write_course_manifest(&pulled, "Biology", digested_manifest(HASH_V2)),
        |hooks| {
            world
                .import(&[&pick])
                .choice(&pick, Rebuild)
                .run_with(hooks)
        },
    );

    // The file has the stored hash now: nothing is copied and nothing is flagged.
    assert_eq!(imported.unwrap(), Vec::<String>::new());
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
}

#[test]
fn import_plans_again_once_it_holds_the_repo_lock_and_flags_no_source_a_pull_removed() {
    let world = World::digested("replan-source-removed");
    let course = world.course();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let pulled = world.root().to_path_buf();

    let (imported, _) = while_a_sync_pulls(
        &world,
        move || {
            // A collaborator deleted the lecture and its source.
            fs::remove_file(pulled.join("Biology/lecture.pdf")).unwrap();
            fs::remove_file(pulled.join("Biology/digests/d.md")).unwrap();
            write_course_manifest(
                &pulled,
                "Biology",
                json!({"version": 2, "records": [], "sources": {}}),
            );
        },
        |hooks| {
            world
                .import(&[&pick])
                .choice(&pick, Rebuild)
                .run_with(hooks)
        },
    );

    // Nothing is stored under the name any more: the file comes in as a new one, with no flag set
    // on a source that is gone.
    assert_eq!(imported.unwrap(), vec!["lecture.pdf"]);
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v2");
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
}

// ---- the copy itself -----------------------------------------------------------------------

/// A new copy, one kept beside a stored file and one written over it.
#[test]
fn an_imported_file_has_the_permissions_of_the_picked_one() {
    let world = World::digested("permissions");
    let mode = |name: &str| {
        let meta = fs::metadata(world.course().join(name)).unwrap();
        meta.permissions().mode() & 0o777
    };
    // Not what a new file gets by itself, whatever the umask of the test is.
    let read_only = |name: &str, bytes: &[u8]| {
        let pick = world.inbox_file(name, bytes);
        fs::set_permissions(&pick, fs::Permissions::from_mode(0o440)).unwrap();
        pick
    };
    let fresh = read_only("fresh.pdf", b"%PDF-new");
    let clash = read_only("lecture.pdf", b"%PDF-v2");

    world.import(&[&fresh]).run().unwrap();
    world.choose(&clash, KeepBoth).unwrap();
    world.choose(&clash, Update).unwrap();

    for name in ["fresh.pdf", "lecture-2.pdf", "lecture.pdf"] {
        assert_eq!(mode(name), 0o440, "{name}");
    }
}

#[test]
fn copy_new_never_writes_over_an_existing_file() {
    let world = World::with_class("copy-new-exists");
    world.inbox_file("src.pdf", b"%PDF-picked");
    let dest = world.course().join("dest.pdf");
    fs::write(&dest, b"%PDF-theirs").unwrap();
    let hooks = ReadHooks::none();
    let src_path = world.inbox_path("src.pdf");
    let mut picked = Picked::open(&src_path, &hooks).unwrap();

    let err = arbor_core::import::picked::copy_new(&mut picked, &dest, "src.pdf").unwrap_err();

    assert!(matches!(err, CopyError::Taken), "{err:?}");
    assert_eq!(fs::read(&dest).unwrap(), b"%PDF-theirs");
    // A name nothing has yet is written, with the bytes of the source.
    let free = world.course().join("free.pdf");
    let mut picked = Picked::open(&src_path, &hooks).unwrap();
    arbor_core::import::picked::copy_new(&mut picked, &free, "free.pdf").unwrap();
    assert_eq!(fs::read(&free).unwrap(), b"%PDF-picked");
}

/// The copy fails after the destination exists (the source changes under it), so the failure is
/// one that has something to take back.
#[test]
fn copy_new_removes_the_file_it_created_when_the_copy_fails() {
    let world = World::with_class("copy-new-fails");
    world.inbox_file("src.pdf", &vec![b'a'; 200_000]);
    let src_path = world.inbox_path("src.pdf");
    let dest = world.course().join("dest.pdf");
    let grow = |path: &std::path::Path, read: u64| {
        if read == 64 * 1024 {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            std::io::Write::write_all(&mut file, b"more").unwrap();
        }
    };
    let hooks = ReadHooks {
        before_open: &|_| {},
        after_chunk: &grow,
        ..ReadHooks::none()
    };
    let mut picked = Picked::open(&src_path, &hooks).unwrap();

    let err = arbor_core::import::picked::copy_new(&mut picked, &dest, "src.pdf").unwrap_err();

    match err {
        CopyError::Failed(error) => {
            assert_eq!(error.kind, ErrorKind::Io);
            assert!(error.message.contains("changed while it was being read"));
        }
        other => panic!("{other:?}"),
    }
    assert!(!dest.exists(), "a half-written copy was left behind");
}

#[test]
fn copy_to_free_name_takes_the_lock_before_it_makes_the_next_name() {
    let world = World::with_class("copy-free-name");
    world.inbox_file("b.pdf", b"%PDF-picked");
    let src_path = world.inbox_path("b.pdf");
    let dir = world.course();
    fs::write(dir.join("b.pdf"), b"%PDF-theirs").unwrap();
    let hooks = ReadHooks::none();
    let mut picked = Picked::open(&src_path, &hooks).unwrap();
    let mut taken = HashSet::new();
    let mut asked = Vec::new();

    let (landed, moved, _) = copy_to_free_name(
        &mut picked,
        &src_path,
        dir.join("b.pdf"),
        &mut taken,
        &mut || {
            asked.push(dir.join("b-2.pdf").exists());
            Ok(())
        },
    )
    .unwrap();

    assert_eq!((landed, moved), (dir.join("b-2.pdf"), true));
    // Asked once, and before `b-2.pdf` was made.
    assert_eq!(asked, vec![false]);
    assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"%PDF-theirs");
    assert_eq!(fs::read(dir.join("b-2.pdf")).unwrap(), b"%PDF-picked");
    assert!(taken.contains("b.pdf"));
    // A free name needs no lock and is not moved.
    let mut picked = Picked::open(&src_path, &hooks).unwrap();
    let (landed, moved, _) = copy_to_free_name(
        &mut picked,
        &src_path,
        dir.join("c.pdf"),
        &mut taken,
        &mut || panic!("took the lock for a free name"),
    )
    .unwrap();
    assert_eq!((landed, moved), (dir.join("c.pdf"), false));
}

#[test]
fn copy_to_free_name_makes_nothing_when_the_lock_cannot_be_taken() {
    let world = World::with_class("copy-free-name-busy");
    world.inbox_file("b.pdf", b"%PDF-picked");
    let src_path = world.inbox_path("b.pdf");
    let dir = world.course();
    fs::write(dir.join("b.pdf"), b"%PDF-theirs").unwrap();
    let hooks = ReadHooks::none();
    let mut picked = Picked::open(&src_path, &hooks).unwrap();

    let err = copy_to_free_name(
        &mut picked,
        &src_path,
        dir.join("b.pdf"),
        &mut HashSet::new(),
        &mut || Err(ApiError::busy(LIBRARY_BUSY)),
    )
    .unwrap_err();

    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::Busy, LIBRARY_BUSY)
    );
    assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"%PDF-theirs");
    assert!(!dir.join("b-2.pdf").exists());
}

#[test]
fn copy_to_free_name_counts_up_past_names_that_are_taken_one_after_another() {
    let world = World::with_class("copy-free-name-count");
    world.inbox_file("b.pdf", b"%PDF-picked");
    let src_path = world.inbox_path("b.pdf");
    let dir = world.course();
    fs::write(dir.join("b.pdf"), b"1").unwrap();
    fs::write(dir.join("b-2.pdf"), b"2").unwrap();
    // A link to nothing: `exists()` says no, but the name can't be created.
    std::os::unix::fs::symlink("nowhere", dir.join("b-3.pdf")).unwrap();
    let hooks = ReadHooks::none();
    let mut picked = Picked::open(&src_path, &hooks).unwrap();

    let (landed, moved, _) = copy_to_free_name(
        &mut picked,
        &src_path,
        dir.join("b.pdf"),
        &mut HashSet::new(),
        &mut || Ok(()),
    )
    .unwrap();

    assert!(moved);
    assert_eq!(landed, dir.join("b-4.pdf"));
    assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"1");
    assert_eq!(fs::read(dir.join("b-2.pdf")).unwrap(), b"2");
}

fn fill_with(bytes: &'static [u8]) -> impl FnOnce(&std::path::Path) -> Result<(), CopyError> {
    move |temp| fs::write(temp, bytes).map_err(|e| CopyError::Failed(ApiError::io(e.to_string())))
}

#[test]
fn overwrite_via_temp_leaves_the_old_file_whole_and_no_temp_when_the_copy_fails_partway() {
    let world = World::with_class("overwrite-fails");
    let dir = world.course();
    let dest = dir.join("lecture.pdf");
    fs::write(&dest, b"%PDF-old").unwrap();

    let err = overwrite_via_temp(&dest, |temp| {
        fs::write(temp, b"%PDF-half").unwrap();
        // The half-written temp is the copy's to remove, as `copy_new` does.
        let _ = fs::remove_file(temp);
        Err(CopyError::Failed(ApiError::io(
            "Couldn't copy lecture.pdf: disk full",
        )))
    })
    .unwrap_err();

    assert_eq!(err.message, "Couldn't copy lecture.pdf: disk full");
    assert_eq!(fs::read(&dest).unwrap(), b"%PDF-old");
    assert_eq!(temp_leftovers(&dir), Vec::<String>::new());
    // A copy that works replaces the file whole.
    overwrite_via_temp(&dest, fill_with(b"%PDF-new")).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"%PDF-new");
    assert_eq!(temp_leftovers(&dir), Vec::<String>::new());
}

#[test]
fn overwrite_via_temp_removes_its_temp_when_the_rename_fails() {
    let world = World::with_class("overwrite-rename-fails");
    let dir = world.course();
    // A folder with something in it can't be renamed over.
    let dest = dir.join("lecture.pdf");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("keep.txt"), b"keep").unwrap();

    let result = overwrite_via_temp(&dest, fill_with(b"%PDF-new"));

    assert_eq!(result.unwrap_err().kind, ErrorKind::Io);
    assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(temp_leftovers(&dir), Vec::<String>::new());
}

#[test]
fn overwrite_via_temp_leaves_alone_a_file_it_did_not_make() {
    let world = World::with_class("overwrite-not-ours");
    let dir = world.course();
    let dest = dir.join("lecture.pdf");
    fs::write(&dest, b"%PDF-old").unwrap();
    let mut theirs = None;

    let result = overwrite_via_temp(&dest, |temp| {
        // Somebody else already has a file by this name.
        fs::write(temp, b"not ours").unwrap();
        theirs = Some(temp.to_path_buf());
        Err(CopyError::Taken)
    });

    let error = result.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (
            ErrorKind::Io,
            "Couldn't copy lecture.pdf: File exists (os error 17)"
        )
    );
    assert_eq!(fs::read(theirs.unwrap()).unwrap(), b"not ours");
    assert_eq!(fs::read(&dest).unwrap(), b"%PDF-old");
}

#[test]
fn overwrite_via_temp_names_its_temp_so_it_fits_the_file_name_limit() {
    // 255 bytes is the longest name a file can have on Linux and macOS.
    let world = World::with_class("overwrite-temp-name-limit");
    let dir = world.course();
    let names = [
        format!("{}.pdf", "a".repeat(251)),
        // Three bytes a character: a cut at a fixed byte count would fall inside one.
        format!("{}.pdf", "€".repeat(83)),
    ];
    for name in names {
        assert!(name.len() <= 255);
        let dest = dir.join(&name);
        fs::write(&dest, b"%PDF-old").unwrap();
        let mut temp_name = None;

        let result = overwrite_via_temp(&dest, |temp| {
            temp_name = Some(temp.file_name().unwrap().len());
            fs::write(temp, b"%PDF-new").unwrap();
            Ok(())
        });

        assert!(
            temp_name.unwrap() <= 255,
            "temp name of {} bytes",
            temp_name.unwrap()
        );
        result.unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"%PDF-new");
        assert_eq!(temp_leftovers(&dir), Vec::<String>::new());
    }
}

/// Every library of these tests is made by `library_in`, in the test's own scratch folder.
#[test]
fn the_library_of_a_world_lies_in_its_scratch_folder() {
    let world = World::with_class("scratch");
    common::assert_library_is_scratch(&world.lib.scratch, world.root());
}
