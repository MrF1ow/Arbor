//! What an import copies, names and flags: the picks, the clashes with stored sources, the choice
//! for each clash, and how the names are given. Every library is a git repository of the test's
//! own scratch folder.

mod common;

use std::fs;
use std::time::Duration;

use arbor_core::import::ImportChoice::{self, KeepBoth, Rebuild, Replace, Skip, Update};
use arbor_core::source_flags::FlagsFile;
use arbor_core::ErrorKind;
use common::import_world::{
    digested_manifest, no_flags, only, temp_leftovers, World, HASH_OLD, HASH_V1, HASH_V2,
    JOB_RUNNING,
};
use serde_json::json;

#[test]
fn import_sources_subfolder_rejects_missing_class_before_mkdir() {
    let world = World::new("no-class");
    let src = world.inbox_file("lecture.pdf", b"%PDF");
    for bad_sub in ["Unit 2", "study"] {
        let err = world
            .import(&[&src])
            .course("NoSuch")
            .sub(bad_sub)
            .run()
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound, "{bad_sub}");
        assert!(err.message.contains("Class not found"), "{}", err.message);
        assert!(!world.root().join("NoSuch").exists());
    }
}

#[test]
fn import_sources_subfolder_copies_and_validates() {
    let world = World::with_class("sub");
    let src = world.inbox_file("lecture.pdf", b"%PDF");

    let imported = world.import(&[&src]).sub("Unit 2").run().unwrap();
    assert_eq!(imported, vec!["lecture.pdf"]);
    assert!(world.course().join("Unit 2").join("lecture.pdf").is_file());

    for bad in [common::files::UP_FILE, "a/b", ".hidden", "study"] {
        let err = world.import(&[&src]).sub(bad).run().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Invalid, "{bad}");
        assert!(!err.message.is_empty(), "expected a message for {bad}");
    }
}

#[test]
fn import_sources_copies_supported_files_and_keeps_both_when_the_name_is_on_disk() {
    let world = World::with_class("copies");
    let first = world.inbox_file("lecture.pdf", b"%PDF");

    let imported = world.import(&[&first]).run().unwrap();
    assert_eq!(imported, vec!["lecture.pdf"]);
    assert!(world.course().join("lecture.pdf").is_file());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());

    // No manifest: the file on disk is a clash (`not_digested`), and with no choice the new file
    // is kept as a second one.
    let first = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let again = world.import(&[&first]).run().unwrap();
    assert_eq!(again, vec!["lecture-2.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF"
    );
    assert_eq!(
        fs::read(world.course().join("lecture-2.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture-2.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());

    let txt = world.inbox_file("notes.txt", b"text");
    let err = world.import(&[&txt]).run().unwrap_err();
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert!(
        err.message.starts_with("Unsupported file type"),
        "{}",
        err.message
    );
}

#[test]
fn import_sources_keeps_both_when_an_undigested_file_with_the_name_exists() {
    let world = World::new("keep-both");
    let course = world.root().join("Clin Med 2");
    fs::create_dir_all(&course).unwrap();
    fs::write(course.join("Clin Med 1.pdf"), b"%PDF-old").unwrap();
    let incoming = world.inbox_file("Clin Med 1.pdf", b"%PDF-new");

    let imported = world
        .import(&[&incoming])
        .course("Clin Med 2")
        .run()
        .unwrap();

    assert_eq!(imported, vec!["Clin Med 1-2.pdf"]);
    assert_eq!(
        fs::read(course.join("Clin Med 1.pdf")).unwrap(),
        b"%PDF-old"
    );
    assert_eq!(
        fs::read(course.join("Clin Med 1-2.pdf")).unwrap(),
        b"%PDF-new"
    );
}

#[test]
fn import_sources_skips_copy_when_file_already_in_course() {
    let world = World::new("inplace");
    let course = world.root().join("Clin Med 2");
    fs::create_dir_all(&course).unwrap();
    let existing = course.join("Clin Med 1.pdf");
    fs::write(&existing, b"%PDF-existing").unwrap();

    let imported = world
        .import(&[&existing.to_string_lossy()])
        .course("Clin Med 2")
        .run()
        .unwrap();

    assert_eq!(imported, vec!["Clin Med 1.pdf"]);
    assert_eq!(fs::read(&existing).unwrap(), b"%PDF-existing");
    assert!(!course.join("Clin Med 1-2.pdf").exists());
}

#[test]
fn import_sources_skips_nested_file_already_in_course() {
    let world = World::with_class("nested");
    let nested = world.course().join("inbox");
    fs::create_dir_all(&nested).unwrap();
    let existing = nested.join("lecture.pdf");
    fs::write(&existing, b"%PDF-nested").unwrap();

    let imported = world.import(&[&existing.to_string_lossy()]).run().unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert!(!world.course().join("lecture.pdf").exists());
    assert_eq!(fs::read(&existing).unwrap(), b"%PDF-nested");
}

#[test]
fn import_sources_unique_names_only_for_same_batch() {
    let world = World::with_class("batch");
    let a = world.file_in("a", "lecture.pdf", b"%PDF-a");
    let b = world.file_in("b", "lecture.pdf", b"%PDF-b");

    let imported = world.import(&[&a, &b]).run().unwrap();

    assert_eq!(imported, vec!["lecture.pdf", "lecture-2.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-a"
    );
    assert_eq!(
        fs::read(world.course().join("lecture-2.pdf")).unwrap(),
        b"%PDF-b"
    );
    // Two new files that share a name are not a clash with a source: no auto-name.
    assert_eq!(world.flags_of("Biology/lecture-2.pdf"), no_flags());
}

#[test]
fn import_sources_unique_names_ignore_case_in_same_batch() {
    let world = World::with_class("case");
    let a = world.file_in("a", "Lecture.pdf", b"%PDF-a");
    let b = world.file_in("b", "lecture.pdf", b"%PDF-b");

    let imported = world.import(&[&a, &b]).run().unwrap();

    assert_eq!(imported, vec!["Lecture.pdf", "lecture-2.pdf"]);
    assert_eq!(
        fs::read(world.course().join("Lecture.pdf")).unwrap(),
        b"%PDF-a"
    );
    assert_eq!(
        fs::read(world.course().join("lecture-2.pdf")).unwrap(),
        b"%PDF-b"
    );
}

#[test]
fn import_update_overwrites_the_stored_file_and_sets_no_flag() {
    let world = World::digested("update");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Update).unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert!(!world.course().join("lecture-2.pdf").exists());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

#[test]
fn import_rebuild_overwrites_the_stored_file_and_sets_the_rebuild_flag() {
    let world = World::digested("rebuild");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Rebuild).unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture.pdf"),
        only(|f| f.rebuild = true)
    );
}

#[test]
fn import_replace_overwrites_the_stored_file_and_sets_the_replace_pending_flag() {
    let world = World::digested("replace");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Replace).unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture.pdf"),
        only(|f| f.replace_pending = true)
    );
}

#[test]
fn import_keep_both_stores_the_file_as_a_second_source_flagged_for_auto_naming() {
    let world = World::digested("keep-both-choice");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, KeepBoth).unwrap();

    assert_eq!(imported, vec!["lecture-2.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    assert_eq!(
        fs::read(world.course().join("lecture-2.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture-2.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

#[test]
fn import_keep_both_clashes_with_a_source_whose_file_was_deleted() {
    let world = World::digested("keep-both-deleted");
    fs::remove_file(world.course().join("lecture.pdf")).unwrap();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    // No choice at all: still a clash, with the old file gone from disk.
    let imported = world.import(&[&pick]).run().unwrap();

    assert_eq!(imported, vec!["lecture-2.pdf"]);
    assert!(!world.course().join("lecture.pdf").exists());
    assert_eq!(
        world.flags_of("Biology/lecture-2.pdf"),
        only(|f| f.auto_name = true)
    );
}

#[test]
fn import_keep_both_counts_up_past_names_the_manifest_holds_and_adds_to_the_stem() {
    let world = World::digested("keep-both-count");
    // `lecture-2.pdf` is a deleted source's path in the manifest.
    let mut manifest = world.read_manifest("Biology");
    manifest["sources"]["Biology/lecture-2.pdf"] = json!({"source_hash": "h"});
    world.write_manifest("Biology", manifest);
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, KeepBoth).unwrap();
    assert_eq!(imported, vec!["lecture-3.pdf"]);

    // The suffix goes on the imported stem, so a name already ending in -2 gets another.
    let mut manifest = world.read_manifest("Biology");
    manifest["sources"]["Biology/notes-2.pdf"] = json!({"source_hash": "h"});
    world.write_manifest("Biology", manifest);
    let notes = world.inbox_file("notes-2.pdf", b"%PDF-n");
    let imported = world.choose(&notes, KeepBoth).unwrap();
    assert_eq!(imported, vec!["notes-2-2.pdf"]);
}

#[test]
fn import_skip_copies_nothing_and_leaves_the_file_out_of_the_result() {
    let world = World::digested("skip");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-new");

    let imported = world
        .import(&[&pick, &fresh])
        .choice(&pick, Skip)
        .run()
        .unwrap();

    assert_eq!(imported, vec!["fresh.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    assert!(!world.course().join("lecture-2.pdf").exists());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
}

#[test]
fn import_never_copies_a_file_with_the_stored_hash_whatever_its_choice() {
    let world = World::digested("same-hash");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v1");

    let choices: [Option<ImportChoice>; 6] = [
        None,
        Some(Update),
        Some(Rebuild),
        Some(Replace),
        Some(KeepBoth),
        Some(Skip),
    ];
    for choice in choices {
        let mut import = world.import(&[&pick]);
        if let Some(choice) = choice {
            import = import.choice(&pick, choice);
        }
        let imported = import.run().unwrap();
        assert!(imported.is_empty(), "{choice:?}: {imported:?}");
        assert!(!world.course().join("lecture-2.pdf").exists(), "{choice:?}");
        assert_eq!(
            world.flags_of("Biology/lecture.pdf"),
            no_flags(),
            "{choice:?}"
        );
    }
    // A job running doesn't refuse a file that would not be copied.
    let imported = world
        .import(&[&pick])
        .choice(&pick, Replace)
        .busy()
        .run()
        .unwrap();
    assert!(imported.is_empty());
}

#[test]
fn import_compares_the_source_s_latest_hash_not_an_older_records() {
    let world = World::digested("latest-hash");
    // An old record carries the hash of an earlier version; `sources` has the latest.
    let mut manifest = world.read_manifest("Biology");
    manifest["records"].as_array_mut().unwrap().insert(
        0,
        json!({
            "source_path": "Biology/lecture.pdf",
            "source_hash": HASH_OLD,
            "digest_file": "digests/d.md",
        }),
    );
    world.write_manifest("Biology", manifest);
    let old_version = world.inbox_file("lecture.pdf", b"%PDF-old");

    let imported = world.choose(&old_version, KeepBoth).unwrap();

    assert_eq!(imported, vec!["lecture-2.pdf"]);
}

#[test]
fn import_falls_back_to_the_latest_record_hash_when_the_source_has_no_entry() {
    let world = World::digested("record-hash");
    world.write_manifest(
        "Biology",
        json!({
            "version": 1,
            "records": [
                {"source_path": "Biology/lecture.pdf", "source_hash": HASH_OLD, "digest_file": "digests/d.md"},
                {"source_path": "Biology/lecture.pdf", "source_hash": HASH_V1, "digest_file": "digests/d.md"},
            ],
        }),
    );
    let same = world.inbox_file("lecture.pdf", b"%PDF-v1");

    let imported = world.choose(&same, Update).unwrap();

    assert!(imported.is_empty());
}

#[test]
fn import_refuses_update_rebuild_and_replace_while_a_job_runs_in_the_class() {
    let world = World::digested("busy");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-new");

    for choice in [Update, Rebuild, Replace] {
        let err = world
            .import(&[&fresh, &pick])
            .choice(&pick, choice)
            .busy()
            .run()
            .unwrap_err();
        assert_eq!(
            (err.kind, err.message.as_str()),
            (ErrorKind::Busy, JOB_RUNNING),
            "{choice:?}"
        );
        // Refused before anything is copied: not even the other file.
        assert_eq!(
            fs::read(world.course().join("lecture.pdf")).unwrap(),
            b"%PDF-v1"
        );
        assert!(!world.course().join("fresh.pdf").exists(), "{choice:?}");
        assert_eq!(
            world.flags_of("Biology/lecture.pdf"),
            no_flags(),
            "{choice:?}"
        );
    }

    // Keep both and skip stay available.
    let kept = world
        .import(&[&pick])
        .choice(&pick, KeepBoth)
        .busy()
        .run()
        .unwrap();
    assert_eq!(kept, vec!["lecture-2.pdf"]);
    let skipped = world
        .import(&[&pick])
        .choice(&pick, Skip)
        .busy()
        .run()
        .unwrap();
    assert!(skipped.is_empty());
}

#[test]
fn import_rebuild_and_replace_act_as_update_for_a_file_with_no_lecture() {
    // On disk, never digested: no manifest at all.
    let world = World::with_class("not-digested");
    fs::write(world.course().join("lecture.pdf"), b"%PDF-v1").unwrap();
    for (choice, word) in [
        (Rebuild, "rebuild"),
        (Replace, "replace"),
        (Update, "update"),
    ] {
        let pick = world.inbox_file("lecture.pdf", format!("%PDF-{word}").as_bytes());
        let imported = world.choose(&pick, choice).unwrap();
        assert_eq!(imported, vec!["lecture.pdf"], "{word}");
        assert_eq!(
            fs::read(world.course().join("lecture.pdf")).unwrap(),
            format!("%PDF-{word}").into_bytes()
        );
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags(), "{word}");
    }
    assert!(!world.course().join("lecture-2.pdf").exists());

    // In the manifest, but its digest file is gone: no lecture left to rebuild or replace.
    let world = World::digested("lecture-gone");
    fs::remove_file(world.course().join("digests/d.md")).unwrap();
    for (choice, word) in [(Rebuild, "rebuild"), (Replace, "replace")] {
        let pick = world.inbox_file("lecture.pdf", format!("%PDF-{word}").as_bytes());
        world.choose(&pick, choice).unwrap();
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags(), "{word}");
    }
}

/// An unknown choice can't reach an import: the choices are a closed set of five words, so the
/// check v0.6.3 made on a word is made by the type, where the words are read. A choice for a path
/// that was not picked is ignored whatever it is.
#[test]
fn import_choices_are_five_words_and_one_for_a_path_not_picked_is_ignored() {
    for word in ["update", "rebuild", "keep_both", "replace", "skip"] {
        let choice: ImportChoice = serde_json::from_value(json!(word)).unwrap();
        assert_eq!(serde_json::to_value(choice).unwrap(), json!(word));
    }
    for word in ["overwrite", "", "Update", "keep-both", "skip "] {
        assert!(
            serde_json::from_value::<ImportChoice>(json!(word)).is_err(),
            "{word:?} was read as a choice"
        );
    }
    assert!(serde_json::from_value::<ImportChoice>(json!(1)).is_err());
    assert!(serde_json::from_value::<ImportChoice>(json!(null)).is_err());

    let world = World::digested("bad-choice");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-new");
    let imported = world
        .import(&[&fresh])
        .choice("a-path-nobody-picked.pdf", Replace)
        .run()
        .unwrap();
    assert_eq!(imported, vec!["fresh.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
}

#[test]
fn import_ignores_a_choice_for_a_file_that_does_not_clash() {
    let world = World::digested("choice-no-clash");
    for (choice, word) in [
        (Replace, "replace"),
        (Rebuild, "rebuild"),
        (Update, "update"),
        (KeepBoth, "keep_both"),
    ] {
        let fresh = world.inbox_file(&format!("fresh-{word}.pdf"), b"%PDF-new");
        let imported = world.choose(&fresh, choice).unwrap();
        assert_eq!(imported, vec![format!("fresh-{word}.pdf")]);
        assert_eq!(
            world.flags_of(&format!("Biology/fresh-{word}.pdf")),
            no_flags(),
            "{word}"
        );
    }
    let skipped = world.inbox_file("skipped.pdf", b"%PDF-new");
    // `skip` is a choice about a clash too: nothing to skip when nothing clashes.
    assert_eq!(world.choose(&skipped, Skip).unwrap(), vec!["skipped.pdf"]);
}

#[test]
fn import_clash_is_per_folder_and_names_are_compared_lowercased() {
    let world = World::digested("folders");
    // The manifest holds `Biology/lecture.pdf`; a file named LECTURE.PDF clashes.
    let upper = world.inbox_file("LECTURE.PDF", b"%PDF-v2");
    assert_eq!(
        world.import(&[&upper]).run().unwrap(),
        vec!["LECTURE-2.PDF"]
    );
    // The same name in a folder the manifest has no such source in is no clash.
    let plain = world.inbox_file("lecture.pdf", b"%PDF-v2");
    assert_eq!(
        world.import(&[&plain]).sub("Unit 2").run().unwrap(),
        vec!["lecture.pdf"]
    );
    assert_eq!(world.flags_of("Biology/Unit 2/lecture.pdf"), no_flags());
    // A source in a subfolder clashes only with an import into that subfolder.
    let mut manifest = world.read_manifest("Biology");
    manifest["sources"]["Biology/Unit 3/slides.pdf"] = json!({"source_hash": "h"});
    world.write_manifest("Biology", manifest);
    let slides = world.inbox_file("slides.pdf", b"%PDF-s");
    assert_eq!(world.import(&[&slides]).run().unwrap(), vec!["slides.pdf"]);
    assert_eq!(
        world.import(&[&slides]).sub("Unit 3").run().unwrap(),
        vec!["slides-2.pdf"]
    );
    assert_eq!(
        world.flags_of("Biology/Unit 3/slides-2.pdf"),
        only(|f| f.auto_name = true)
    );
}

#[test]
fn import_a_picked_file_already_inside_the_import_folder_is_never_a_clash() {
    let world = World::digested("inside-clash");
    let inside = world
        .course()
        .join("lecture.pdf")
        .to_string_lossy()
        .into_owned();

    for choice in [Replace, Rebuild, Update, KeepBoth] {
        let imported = world.choose(&inside, choice).unwrap();
        assert_eq!(imported, vec!["lecture.pdf"], "{choice:?}");
    }

    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    assert!(!world.course().join("lecture-2.pdf").exists());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    // Even while a job runs: nothing is written.
    let busy = world
        .import(&[&inside])
        .choice(&inside, Replace)
        .busy()
        .run()
        .unwrap();
    assert_eq!(busy, vec!["lecture.pdf"]);
}

#[test]
fn import_update_writes_to_the_stored_path_keeping_its_spelling() {
    let world = World::with_class("spelling");
    fs::write(world.course().join("Lecture Notes.pdf"), b"%PDF-v1").unwrap();
    world.write_manifest(
        "Biology",
        json!({
            "version": 2,
            "records": [],
            "sources": {"Biology/Lecture Notes.pdf": {"source_hash": HASH_V1}},
        }),
    );
    let pick = world.inbox_file("lecture notes.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Update).unwrap();

    assert_eq!(imported, vec!["Lecture Notes.pdf"]);
    assert_eq!(
        fs::read(world.course().join("Lecture Notes.pdf")).unwrap(),
        b"%PDF-v2"
    );
    // Spelled as stored: a file system that ignores case finds the stored file by the pick's
    // spelling too, so the folder's own list says which names it holds.
    assert_eq!(
        world.names_in(&world.course()),
        vec!["Lecture Notes.pdf", "arbor-course.json"]
    );
}

#[test]
fn import_update_writes_the_file_back_when_the_source_was_deleted_after_its_digest() {
    let world = World::digested("recreate");
    fs::remove_file(world.course().join("lecture.pdf")).unwrap();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Rebuild).unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v2"
    );
    assert_eq!(
        world.flags_of("Biology/lecture.pdf"),
        only(|f| f.rebuild = true)
    );
}

/// What the import reads of a manifest that holds the added `lectures` map: its sources and the
/// hash of each, as it did before the map was added. (`list_digests`, the other reader the test of
/// this name covered, is not part of an import.)
#[test]
fn import_gives_each_clashing_file_of_one_batch_its_own_name() {
    let world = World::digested("batch-clash");
    let a = world.file_in("a", "lecture.pdf", b"%PDF-a");
    let b = world.file_in("b", "lecture.pdf", b"%PDF-b");

    let imported = world
        .import(&[&a, &b])
        .choice(&a, KeepBoth)
        .choice(&b, KeepBoth)
        .run()
        .unwrap();

    assert_eq!(imported, vec!["lecture-2.pdf", "lecture-3.pdf"]);
    assert_eq!(
        world.flags_of("Biology/lecture-2.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(
        world.flags_of("Biology/lecture-3.pdf"),
        only(|f| f.auto_name = true)
    );
}

#[test]
fn import_never_writes_two_picked_files_onto_one_stored_file() {
    let world = World::digested("two-on-one");
    let a = world.file_in("a", "lecture.pdf", b"%PDF-a");
    let b = world.file_in("b", "lecture.pdf", b"%PDF-b");

    let imported = world
        .import(&[&a, &b])
        .choice(&a, Update)
        .choice(&b, Update)
        .run()
        .unwrap();

    // The first takes the stored file; the second is kept beside it.
    assert_eq!(imported, vec!["lecture.pdf", "lecture-2.pdf"]);
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-a"
    );
    assert_eq!(
        fs::read(world.course().join("lecture-2.pdf")).unwrap(),
        b"%PDF-b"
    );
}

#[test]
fn import_update_works_on_a_stored_source_with_a_name_near_the_file_name_limit() {
    let world = World::digested("update-long-name");
    let name = format!("{}.pdf", "a".repeat(225));
    fs::write(world.course().join(&name), b"%PDF-old").unwrap();
    let pick = world.inbox_file(&name, b"%PDF-v2");

    let imported = world.choose(&pick, Update).unwrap();

    assert_eq!(imported, vec![name.clone()]);
    assert_eq!(fs::read(world.course().join(&name)).unwrap(), b"%PDF-v2");
    assert_eq!(temp_leftovers(&world.course()), Vec::<String>::new());
}

/// What the import reads of a manifest that holds the added `lectures` map: its sources and the
/// hash of each. (`list_digests`, the other reader the v0.6.3 test of this name covered, is read
/// by the digests api and is no part of an import.)
#[test]
fn a_manifest_with_the_lectures_map_loads() {
    let world = World::digested("lectures-map");
    assert_eq!(
        world.read_manifest("Biology")["lectures"]["digests/d.md"]["digest_sha"],
        "x"
    );

    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    assert_eq!(world.choose(&pick, Update).unwrap(), vec!["lecture.pdf"]);
    // The stored hash is read from the same manifest.
    world.write_manifest("Biology", digested_manifest(HASH_V2));
    let again = world.inbox_file("lecture.pdf", b"%PDF-v2");
    assert!(world.choose(&again, Update).unwrap().is_empty());
}

#[test]
fn import_of_a_new_file_clears_the_flags_a_deleted_kept_copy_left_at_its_name() {
    let world = World::digested("clears-leftover-flags");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    // Kept beside the stored file as lecture-2.pdf, flagged auto_name.
    assert_eq!(world.import(&[&pick]).run().unwrap(), vec!["lecture-2.pdf"]);
    // The user deletes that copy before it is digested or renamed, then imports a file of their
    // own that happens to have that name: it clashes with nothing, so it keeps it.
    fs::remove_file(world.course().join("lecture-2.pdf")).unwrap();
    let mine = world.file_in("other", "lecture-2.pdf", b"%PDF-mine");

    assert_eq!(world.import(&[&mine]).run().unwrap(), vec!["lecture-2.pdf"]);
    assert_eq!(world.flags_of("Biology/lecture-2.pdf"), no_flags());
}

#[test]
fn import_of_a_new_file_replaces_leftover_rebuild_and_replace_flags_at_its_name() {
    let world = World::digested("clears-leftover-rebuild");
    // Flags a take-back couldn't remove, or a stored file deleted by hand, left behind.
    let flags = FlagsFile::open(world.root(), &world.lib.git, &world.lib.git).unwrap();
    flags
        .update(
            "Biology/notes.pdf",
            |f| {
                f.auto_name = true;
                f.rebuild = true;
                f.replace_pending = true;
            },
            Duration::from_secs(1),
        )
        .unwrap();
    let notes = world.inbox_file("notes.pdf", b"%PDF-notes");

    assert_eq!(world.import(&[&notes]).run().unwrap(), vec!["notes.pdf"]);
    assert_eq!(world.flags_of("Biology/notes.pdf"), no_flags());
}

#[test]
fn import_of_a_new_file_with_a_damaged_flags_file_still_imports_and_leaves_it_alone() {
    let world = World::digested("new-file-damaged-flags");
    fs::create_dir_all(world.lib.local_dir()).unwrap();
    fs::write(world.flags_file(), b"not json").unwrap();
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");

    assert_eq!(world.import(&[&fresh]).run().unwrap(), vec!["fresh.pdf"]);
    assert_eq!(fs::read(world.flags_file()).unwrap(), b"not json");
}

#[test]
fn import_never_overwrites_a_file_that_appears_between_the_scan_and_the_copy() {
    let world = World::digested("race-new-file");
    let course = world.course();
    let update = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-picked");
    let theirs = course.join("fresh.pdf");
    let appear = || fs::write(&theirs, b"%PDF-theirs").unwrap();

    let imported = world
        .import(&[&update, &fresh])
        .choice(&update, Update)
        .race(&appear)
        .run()
        .unwrap();

    // The other writer's bytes survive, and the picked file lands under the next free name,
    // flagged like any file kept beside another.
    assert_eq!(imported, vec!["lecture.pdf", "fresh-2.pdf"]);
    assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
    assert_eq!(
        fs::read(course.join("fresh-2.pdf")).unwrap(),
        b"%PDF-picked"
    );
    assert_eq!(
        world.flags_of("Biology/fresh-2.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/fresh.pdf"), no_flags());
}

#[test]
fn import_keeps_both_under_the_next_name_when_the_planned_name_is_taken_by_copy_time() {
    let world = World::digested("race-keep-both");
    let course = world.course();
    fs::write(course.join("notes.pdf"), b"%PDF-old-notes").unwrap();
    let dup = world.inbox_file("lecture.pdf", b"%PDF-v2"); // clashes: kept as lecture-2.pdf
    let notes = world.inbox_file("notes.pdf", b"%PDF-new-notes");
    let theirs = course.join("lecture-2.pdf");
    let appear = || fs::write(&theirs, b"%PDF-theirs").unwrap();

    let imported = world
        .import(&[&dup, &notes])
        .choice(&notes, Update)
        .race(&appear)
        .run()
        .unwrap();

    assert_eq!(imported, vec!["lecture-3.pdf", "notes.pdf"]);
    assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
    assert_eq!(fs::read(course.join("lecture-3.pdf")).unwrap(), b"%PDF-v2");
    assert_eq!(
        world.flags_of("Biology/lecture-3.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/lecture-2.pdf"), no_flags());
    assert_eq!(
        fs::read(course.join("notes.pdf")).unwrap(),
        b"%PDF-new-notes"
    );
}

/// On macOS a name in NFC and the same name in NFD are one directory entry, so the scan (which
/// compares lowercased names, with no Unicode normalisation) sees `Cafe\u{301}.pdf` and a picked
/// `Caf\u{e9}.pdf` as different names, and the copy lands on the file that is there. ext4 keeps the
/// two apart, so the fold is made after the plan: the NFC name becomes a second name for the NFD
/// file, as such a filesystem does.
#[test]
fn import_never_overwrites_a_name_the_filesystem_folds_onto_an_existing_file() {
    let world = World::digested("fold");
    let course = world.course();
    let nfd = course.join("Cafe\u{301}.pdf");
    let nfc = course.join("Caf\u{e9}.pdf");
    fs::write(&nfd, b"%PDF-already-here").unwrap();
    let update = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let cafe = world.inbox_file("Caf\u{e9}.pdf", b"%PDF-picked-cafe");
    // A file system that keeps the two apart is made to fold them by a second name for the file;
    // one that folds them (APFS) already does.
    let fold = || {
        if !nfc.exists() {
            fs::hard_link(&nfd, &nfc).unwrap();
        }
    };

    let imported = world
        .import(&[&update, &cafe])
        .choice(&update, Update)
        .race(&fold)
        .run()
        .unwrap();

    assert_eq!(imported, vec!["lecture.pdf", "Caf\u{e9}-2.pdf"]);
    assert_eq!(fs::read(&nfd).unwrap(), b"%PDF-already-here");
    assert_eq!(fs::read(&nfc).unwrap(), b"%PDF-already-here");
    assert_eq!(
        fs::read(course.join("Caf\u{e9}-2.pdf")).unwrap(),
        b"%PDF-picked-cafe"
    );
}

/// The worker's `classify-import` on this very library says: `notes.PDF` clashes (a source whose
/// file is gone), `sub.pdf` doesn't (another folder's), `DISK.pdf` clashes (a file on disk with no
/// manifest entry, case apart), `folder.pdf` doesn't (a directory has the name), `readme.pdf`
/// doesn't, `disk.pdf` picked from inside the class doesn't. The import has to agree, or the dialog
/// and the import differ.
#[test]
fn import_counts_only_supported_regular_files_as_clashes_like_the_worker() {
    let world = World::new("parity");
    let course = world.course();
    fs::create_dir_all(course.join("digests")).unwrap();
    fs::create_dir_all(course.join("Unit 2")).unwrap();
    fs::create_dir_all(course.join("folder.pdf")).unwrap();
    fs::write(course.join("digests/d.md"), "# Notes\n").unwrap();
    fs::write(course.join("disk.pdf"), b"%PDF-disk").unwrap();
    fs::write(course.join("Unit 2/sub.pdf"), b"%PDF-sub").unwrap();
    fs::write(course.join("readme.txt"), b"x").unwrap();
    let source = |hash: &str| {
        json!({
            "source_hash": hash, "page_count": 1, "fingerprint_kind": "pdf_image",
            "page_fingerprints": ["fp"], "updated_at": "2026-01-01T00:00:00Z",
        })
    };
    world.write_manifest(
        "Biology",
        json!({
            "version": 2,
            "records": [
                {"source_path": "Biology/Notes.pdf", "source_hash": "h1", "digest_file": "digests/d.md", "start_page": 1, "end_page": 1, "page_count": 1},
                {"source_path": "Biology/Unit 2/sub.pdf", "source_hash": "h2", "digest_file": "digests/e.md", "start_page": 1, "end_page": 1, "page_count": 1},
            ],
            "sources": {"Biology/Notes.pdf": source("h1"), "Biology/Unit 2/sub.pdf": source("h2")},
        }),
    );
    let picks = [
        world.inbox_file("notes.PDF", b"%PDF-n"),
        world.inbox_file("sub.pdf", b"%PDF-s"),
        world.inbox_file("DISK.pdf", b"%PDF-d"),
        world.inbox_file("folder.pdf", b"%PDF-f"),
        world.inbox_file("readme.pdf", b"%PDF-r"),
        course.join("disk.pdf").to_string_lossy().into_owned(),
    ];
    let picks: Vec<&str> = picks.iter().map(String::as_str).collect();

    let imported = world.import(&picks).run().unwrap();

    // A name a directory has can't be written, so that file gets `-2` too, but it isn't a clash:
    // no flag, which is what the clash rows (and `auto_name`) are for.
    assert_eq!(
        imported,
        vec![
            "notes-2.PDF",
            "sub.pdf",
            "DISK-2.pdf",
            "folder-2.pdf",
            "readme.pdf",
            "disk.pdf"
        ]
    );
    let flagged = |name: &str| world.flags_of(&format!("Biology/{name}"));
    assert_eq!(flagged("notes-2.PDF"), only(|f| f.auto_name = true));
    assert_eq!(flagged("DISK-2.pdf"), only(|f| f.auto_name = true));
    for name in ["sub.pdf", "folder-2.pdf", "readme.pdf"] {
        assert_eq!(flagged(name), no_flags(), "{name}");
    }
    assert!(course.join("folder.pdf").is_dir());
}

/// The worker's `_on_disk` asks `is_file()`, which follows links: a link to a file is a source, a
/// link to a folder (or to nothing) is not.
#[test]
fn import_follows_a_symlink_to_decide_whether_a_name_on_disk_is_a_file() {
    let world = World::with_class("symlinks");
    let course = world.course();
    fs::create_dir_all(course.join("Unit 2")).unwrap();
    fs::write(course.join("data.bin"), b"bytes").unwrap();
    std::os::unix::fs::symlink("data.bin", course.join("linked.pdf")).unwrap();
    std::os::unix::fs::symlink("Unit 2", course.join("dirlink.pdf")).unwrap();
    std::os::unix::fs::symlink("nowhere", course.join("dangling.pdf")).unwrap();
    let picks = [
        world.inbox_file("linked.pdf", b"%PDF-l"),
        world.inbox_file("dirlink.pdf", b"%PDF-d"),
        world.inbox_file("dangling.pdf", b"%PDF-g"),
    ];
    let picks: Vec<&str> = picks.iter().map(String::as_str).collect();

    let imported = world.import(&picks).run().unwrap();

    assert_eq!(
        imported,
        vec!["linked-2.pdf", "dirlink-2.pdf", "dangling-2.pdf"]
    );
    assert_eq!(
        world.flags_of("Biology/linked-2.pdf"),
        only(|f| f.auto_name = true)
    );
    assert_eq!(world.flags_of("Biology/dirlink-2.pdf"), no_flags());
    assert_eq!(world.flags_of("Biology/dangling-2.pdf"), no_flags());
    assert_eq!(fs::read(course.join("data.bin")).unwrap(), b"bytes");
}

#[test]
fn import_update_writes_a_new_file_and_renames_it_over_the_stored_one() {
    let world = World::digested("update-rename");
    let course = world.course();
    // A second name for the stored file's inode: an in-place write would change it too.
    fs::hard_link(course.join("lecture.pdf"), course.join("lecture.keep")).unwrap();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    world.choose(&pick, Update).unwrap();

    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v2");
    assert_eq!(fs::read(course.join("lecture.keep")).unwrap(), b"%PDF-v1");
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
}

#[test]
fn import_update_with_a_source_that_cannot_be_read_leaves_the_stored_file_and_no_temp() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::digested("update-unreadable");
    let course = world.course();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    fs::set_permissions(&pick, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&pick).is_ok() {
        return; // running as root: every file can be read, so nothing fails here
    }

    let err = world.choose(&pick, Update).unwrap_err();

    assert_eq!(err.kind, ErrorKind::Io);
    assert!(err.message.contains("lecture.pdf"), "{}", err.message);
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    fs::set_permissions(&pick, fs::Permissions::from_mode(0o644)).unwrap();
}

/// Every library of these tests is made by `library_in`, in the test's own scratch folder.
#[test]
fn the_library_of_a_world_lies_in_its_scratch_folder() {
    let world = World::with_class("scratch");
    common::assert_library_is_scratch(&world.lib.scratch, world.root());
}
