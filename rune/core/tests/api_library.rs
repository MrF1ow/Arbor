//! The library group of `arbor_core::api`, on a scratch library through a started Core: opening a
//! folder, making a library, listing and making classes, the worker's `library-show`, and the
//! library's own settings.
//!
//! No test here starts the system's file manager: a Core made for a test refuses to, and the tests
//! of `open_folder` give it a recorder.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use api_support::{library, link, outside, put, text};
use arbor_core::api::library::*;
use arbor_core::process::{Fleet, StartStage};
use arbor_core::ErrorKind;
use common::api_values::{commit_subjects, ABSOLUTE_PATHS, GIT, HOME, UP, UP_X};
use common::library_in;
use common::standin::write_exec;
use core_support::{Running, Setup, WAIT};

fn start() -> Running {
    Setup::new().start()
}

/// A library of the scratch folder, with the classes and digests the tests share.
fn lib(run: &Running, name: &str) -> PathBuf {
    library_in(&run.scratch, name)
}

// --- list_courses ------------------------------------------------------------------------------

fn courses(run: &Running, root: &std::path::Path) -> Result<Vec<String>, arbor_core::ApiError> {
    list_courses(&run.core, ListCoursesArgs { root: text(root) })
}

#[test]
fn list_courses_skips_cache_and_dot_dirs() {
    let run = start();
    let root = lib(&run, "lib");
    fs::create_dir(root.join("Biology")).unwrap();
    fs::create_dir(root.join("Organic Chem")).unwrap();
    fs::create_dir(root.join("_arbor_cache")).unwrap();
    // A volume that folds case has this one already.
    if !root.join("_ARBOR_CACHE").exists() {
        fs::create_dir(root.join("_ARBOR_CACHE")).unwrap();
    }
    for name in [".arbor", ".git", "study", "digests"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("notes.md"), "# not a course\n").unwrap();
    assert_eq!(courses(&run, &root).unwrap(), ["Biology", "Organic Chem"]);
}

#[test]
fn list_courses_skips_symlinked_directories() {
    let run = start();
    let root = lib(&run, "lib");
    let outside = outside(&run);
    fs::create_dir(root.join("Biology")).unwrap();
    symlink(root.join("Biology"), root.join("LinkInside")).unwrap();
    symlink(&outside, root.join("LinkOutside")).unwrap();
    symlink(root.join("missing"), root.join("Broken")).unwrap();
    assert_eq!(courses(&run, &root).unwrap(), ["Biology"]);
}

#[test]
fn list_courses_still_lists_existing_chat_and_local_folders() {
    let run = start();
    let root = lib(&run, "lib");
    for name in ["Biology", "Chat", "Local"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    assert_eq!(courses(&run, &root).unwrap(), ["Biology", "Chat", "Local"]);
    for name in ["Chat", "chat", "Local", "local"] {
        let error = create_course(
            &run.core,
            CreateCourseArgs {
                root: text(&root),
                name: name.into(),
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{name}");
        assert!(error.message.contains("reserved"), "{name}: {error}");
    }
}

#[test]
fn classes_are_sorted_by_lower_cased_name_and_equal_ones_by_name() {
    let run = start();
    let root = lib(&run, "lib");
    // Made out of order. Python's `sorted(key=str.lower)` puts them by their lower-case names; `Ä`
    // and `ä` lower-case to the same letter, which is after every ASCII one, and equal lower-case
    // names are in the order of their bytes (`B` is before `b`, `Ä` before `ä`).
    for name in ["b", "B", "a", "Ä", "Z", "ä"] {
        // A volume that folds case or normalises names makes fewer folders: what it kept stays in
        // this order.
        let _ = fs::create_dir_all(root.join(name));
    }
    let listed = courses(&run, &root).unwrap();
    let written_out = ["a", "B", "b", "Z", "Ä", "ä"];
    let on_this_volume: Vec<&str> = written_out
        .into_iter()
        .filter(|name| listed.iter().any(|l| l == name))
        .collect();
    assert_eq!(listed, on_this_volume);
    assert!(listed.len() >= 4, "{listed:?}");
}

#[test]
fn a_library_that_is_not_there_is_not_found_with_v063s_text_and_a_relative_one_is_invalid() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error = courses(&run, &missing).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(
        error.message,
        format!("Not a folder: {}", missing.display())
    );
    let error = list_courses(
        &run.core,
        ListCoursesArgs {
            root: "libraries/lib".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let error = create_course(
        &run.core,
        CreateCourseArgs {
            root: text(&missing),
            name: "Bio".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(
        error.message,
        format!("Library folder not found: {}", missing.display())
    );
}

// --- create_course -----------------------------------------------------------------------------

#[test]
fn create_course_makes_a_folder_and_rejects_invalid_names() {
    let run = start();
    let root = lib(&run, "lib");
    let make = |name: &str| {
        create_course(
            &run.core,
            CreateCourseArgs {
                root: text(&root),
                name: name.into(),
            },
        )
    };
    assert_eq!(make(" Organic Chem ").unwrap(), "Organic Chem");
    assert!(root.join("Organic Chem").is_dir());
    let taken = make("Organic Chem").unwrap_err();
    assert_eq!(
        (taken.kind, taken.message.as_str()),
        (
            ErrorKind::Invalid,
            "A class named Organic Chem already exists"
        )
    );
    for (name, message) in [
        (UP_X, "Invalid course name"),
        (" ", "Class name cannot be empty"),
        ("", "Class name cannot be empty"),
        ("a/b", "Invalid course name"),
        ("a\\b", "Invalid course name"),
        (UP, "Invalid course name"),
        ("a\0b", "Invalid course name"),
    ] {
        let error = make(name).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, message),
            "{name:?}"
        );
    }
    for reserved in [
        "study",
        "digests",
        "Digests",
        "_arbor_cache",
        "_ARBOR_CACHE",
        ".private",
        ".hidden",
        "local",
        "Local",
        "chat",
        "CHAT",
    ] {
        let error = make(reserved).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{reserved}");
        assert_eq!(
            error.message,
            format!("\"{reserved}\" is reserved. Choose a different class name.")
        );
    }
    assert_eq!(courses(&run, &root).unwrap(), ["Organic Chem"]);
}

// --- library_show ------------------------------------------------------------------------------

fn show(run: &Running, root: &std::path::Path) -> Result<LibraryShow, arbor_core::ApiError> {
    library_show(&run.core, LibraryShowArgs { root: text(root) })
}

fn worker_answering(answer: &str) -> Setup {
    Setup::new().with_worker(&format!(
        "echo \"$*\" >> \"$here/calls\"\ncase \"$1\" in library-show) echo '{answer}' ;; esac"
    ))
}

#[test]
fn library_show_gives_the_worker_s_answer_typed() {
    let run = worker_answering(
        r#"{"present":true,"name":"Bio","created_by":"a@x","members":[{"email":"a@x","role":"owner"},{"email":"b@x","role":"viewer","extra":1}],"provider":{"id":"claude","model":"m"},"role":"owner","future":true}"#,
    )
    .start();
    let root = lib(&run, "lib");
    let LibraryShow::Present(info) = show(&run, &root).unwrap() else {
        panic!("a library file was there");
    };
    assert_eq!(info.name, "Bio");
    assert_eq!(info.created_by, "a@x");
    assert_eq!(info.members.len(), 2);
    assert_eq!(info.members[1].role, "viewer");
    assert_eq!(info.provider.unwrap().id, "claude");
    assert_eq!(info.role, "owner");
    assert_eq!(
        run.calls_to("library-show"),
        [format!("library-show --root {}", root.display())]
    );
}

#[test]
fn a_folder_with_no_library_file_shows_none_and_a_library_with_no_provider_has_none() {
    let run = worker_answering(r#"{"present":false}"#).start();
    assert_eq!(show(&run, &lib(&run, "lib")).unwrap(), LibraryShow::Absent);
    let run = worker_answering(
        r#"{"present":true,"name":"B","created_by":"a","members":[],"role":"editor"}"#,
    )
    .start();
    let LibraryShow::Present(info) = show(&run, &lib(&run, "lib")).unwrap() else {
        panic!("present");
    };
    assert_eq!(info.provider, None);
}

#[test]
fn library_show_fails_as_invalid_worker_json_when_a_field_the_worker_always_prints_is_missing() {
    for answer in [
        r#"{"name":"B"}"#,
        r#"{"present":"yes"}"#,
        r#"{"present":true,"name":"B","created_by":"a","members":[]}"#,
        r#"{"present":true,"name":7,"created_by":"a","members":[],"role":"owner"}"#,
        r#"{"present":true,"name":"B","created_by":"a","members":[{"email":"a"}],"role":"owner"}"#,
    ] {
        let run = worker_answering(answer).start();
        let error = show(&run, &lib(&run, "lib")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{answer}: {}",
            error.message
        );
    }
}

#[test]
fn a_worker_that_fails_gives_io_with_its_line() {
    let run = Setup::new()
        .with_worker("echo 'Not a shared library' >&2; exit 1")
        .start();
    let error = show(&run, &lib(&run, "lib")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("Not a shared library"), "{error}");
}

// --- the library's own settings ----------------------------------------------------------------

fn get(run: &Running, root: &std::path::Path) -> Result<KnowledgeSettings, arbor_core::ApiError> {
    get_knowledge_settings(&run.core, GetKnowledgeSettingsArgs { root: text(root) })
}

fn save(
    run: &Running,
    root: &std::path::Path,
    settings: KnowledgeSettings,
) -> Result<(), arbor_core::ApiError> {
    save_knowledge_settings(
        &run.core,
        SaveKnowledgeSettingsArgs {
            root: text(root),
            settings,
        },
    )
}

#[test]
fn knowledge_settings_enable_watch_by_default() {
    let settings = KnowledgeSettings::default();
    assert!(settings.watch_enabled);
    assert!(!settings.auto_update && !settings.auto_embed && !settings.sync_after_commit);
    assert!(!settings.delete_sources_after_digest);
    assert_eq!(settings.auto_generate, AutoGenerate::default());
    assert!(!settings.auto_generate.flashcards);
    assert!(!settings.auto_generate.quiz);
}

#[test]
fn missing_settings_file_enables_watch() {
    let run = start();
    let root = lib(&run, "lib");
    assert_eq!(get(&run, &root).unwrap(), KnowledgeSettings::default());
    assert!(get(&run, &root).unwrap().watch_enabled);
}

#[test]
fn empty_json_matches_struct_default() {
    let run = start();
    let root = lib(&run, "lib");
    put(&root, ".arbor/settings.json", "{}");
    assert_eq!(get(&run, &root).unwrap(), KnowledgeSettings::default());
}

#[test]
fn partial_settings_keep_watch_enabled() {
    let run = start();
    let root = lib(&run, "lib");
    put(&root, ".arbor/settings.json", r#"{"auto_update":true}"#);
    let settings = get(&run, &root).unwrap();
    assert!(settings.auto_update);
    assert!(settings.watch_enabled);
}

#[test]
fn explicit_watch_disabled_is_honored() {
    let run = start();
    let root = lib(&run, "lib");
    put(&root, ".arbor/settings.json", r#"{"watch_enabled":false}"#);
    assert!(!get(&run, &root).unwrap().watch_enabled);
}

#[test]
fn nested_auto_generate_flashcards_is_loaded() {
    let run = start();
    let root = lib(&run, "lib");
    put(
        &root,
        ".arbor/settings.json",
        r#"{"auto_generate":{"flashcards":true}}"#,
    );
    let generate = get(&run, &root).unwrap().auto_generate;
    assert_eq!(
        generate,
        AutoGenerate {
            flashcards: true,
            quiz: false
        }
    );
}

#[test]
fn nested_auto_generate_quiz_is_loaded() {
    let run = start();
    let root = lib(&run, "lib");
    put(
        &root,
        ".arbor/settings.json",
        r#"{"auto_generate":{"quiz":true}}"#,
    );
    let generate = get(&run, &root).unwrap().auto_generate;
    assert_eq!(
        generate,
        AutoGenerate {
            flashcards: false,
            quiz: true
        }
    );
}

#[test]
fn sync_after_commit_round_trips() {
    let run = start();
    let root = lib(&run, "lib");
    let settings = KnowledgeSettings {
        sync_after_commit: true,
        ..KnowledgeSettings::default()
    };
    save(&run, &root, settings.clone()).unwrap();
    assert_eq!(get(&run, &root).unwrap(), settings);
}

#[test]
fn old_settings_with_auto_embed_still_load_and_drop_the_key() {
    let run = start();
    let root = lib(&run, "lib");
    put(
        &root,
        ".arbor/settings.json",
        r#"{"auto_embed":true,"auto_update":true,"unknown":{"a":1}}"#,
    );
    let settings = get(&run, &root).unwrap();
    assert!(settings.auto_embed);
    assert!(settings.auto_update);
    // Written whole, with the fields v0.6.3 writes and no others: `auto_embed` and the key it
    // did not know are gone.
    save(&run, &root, settings).unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join(".arbor/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        written,
        serde_json::json!({
            "delete_sources_after_digest": false,
            "auto_update": true,
            "watch_enabled": true,
            "auto_generate": {"flashcards": false, "quiz": false},
            "sync_after_commit": false
        })
    );
    let keys: Vec<_> = written.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "delete_sources_after_digest",
            "auto_update",
            "watch_enabled",
            "auto_generate",
            "sync_after_commit"
        ]
    );
}

#[test]
fn a_settings_file_that_is_not_json_of_the_right_shape_fails_with_the_parsers_text() {
    let run = start();
    let root = lib(&run, "lib");
    for body in ["not json", r#"{"auto_update":"yes"}"#, "7"] {
        put(&root, ".arbor/settings.json", body);
        let error = get(&run, &root).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{body}");
        assert!(!error.message.is_empty());
    }
    // A folder where the file would be reads as no settings, as `is_file` said in v0.6.3.
    fs::remove_file(root.join(".arbor/settings.json")).unwrap();
    fs::create_dir(root.join(".arbor/settings.json")).unwrap();
    assert_eq!(get(&run, &root).unwrap(), KnowledgeSettings::default());
}

// --- init_arbor_db -----------------------------------------------------------------------------

#[test]
fn init_arbor_db_makes_the_database_and_removes_the_retired_index() {
    let run = start();
    let root = lib(&run, "lib");
    put(&root, ".arbor/vectors.sqlite", "old");
    put(&root, ".arbor/vectors.sqlite-wal", "old");
    put(&root, ".arbor/keep.txt", "mine");
    init_arbor_db(&run.core, InitArborDbArgs { root: text(&root) }).unwrap();
    assert!(root.join(".arbor/arbor.db").is_file());
    assert!(!root.join(".arbor/vectors.sqlite").exists());
    assert!(!root.join(".arbor/vectors.sqlite-wal").exists());
    assert!(root.join(".arbor/keep.txt").is_file());
    // Again: nothing changes.
    init_arbor_db(&run.core, InitArborDbArgs { root: text(&root) }).unwrap();
}

#[test]
fn init_arbor_db_on_a_library_that_is_not_there_makes_nothing() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error = init_arbor_db(
        &run.core,
        InitArborDbArgs {
            root: text(&missing),
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert!(!missing.exists());
}

// --- start_folder_watch ------------------------------------------------------------------------

#[test]
fn start_folder_watch_watches_the_library_and_a_second_one_ends_the_first() {
    let run = start();
    let (a, b) = (library(&run, "a"), library(&run, "b"));
    start_folder_watch(&run.core, StartFolderWatchArgs { root: text(&a) }).unwrap();
    core_support::until(WAIT, || run.watch.is_set_up(&a));
    assert!(run.watch.is_set_up(&a));
    start_folder_watch(&run.core, StartFolderWatchArgs { root: text(&b) }).unwrap();
    assert!(core_support::until(WAIT, || run.watch.is_set_up(&b) && !run.watch.is_set_up(&a)));
    // The watch counts as set up for a moment before Core says which library it watches.
    assert!(core_support::until(WAIT, || run
        .core
        .watched_root()
        .as_deref()
        == Some(b.as_path())));
    assert_eq!(run.core.watched_root().as_deref(), Some(b.as_path()));
}

#[test]
fn start_folder_watch_refuses_a_relative_path_and_a_missing_folder_and_watches_nothing() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error =
        start_folder_watch(&run.core, StartFolderWatchArgs { root: "lib".into() }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let error = start_folder_watch(
        &run.core,
        StartFolderWatchArgs {
            root: text(&missing),
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(run.watch.setups(), 0);
}

// --- init_knowledge_repo -----------------------------------------------------------------------

/// A `git` in the test's tool folder that gives the commit an identity and then is git, since the
/// scratch home has none. Core's runner finds it first.
fn identified_git(run: &Running) {
    write_exec(
        &run.scratch.decoy_home.join(".local/bin"),
        "git",
        &format!("#!/bin/sh\nexport GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com\nexport GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com\nexec {GIT} \"$@\"\n"),
    );
}

fn init_repo(run: &Running, root: &std::path::Path) -> Result<bool, arbor_core::ApiError> {
    init_knowledge_repo(&run.core, InitKnowledgeRepoArgs { path: text(root) })
}

#[test]
fn init_knowledge_repo_makes_the_database_and_a_repository_with_one_commit_once() {
    let run = start();
    identified_git(&run);
    let root = lib(&run, "lib");
    assert!(init_repo(&run, &root).unwrap());
    assert!(root.join(".git").exists());
    assert!(root.join(".arbor/arbor.db").is_file());
    assert_eq!(commit_subjects(&root), "Initialize Arbor knowledge library");
    // A folder that is a repository already is left as it is.
    assert!(!init_repo(&run, &root).unwrap());
    assert_eq!(commit_subjects(&root), "Initialize Arbor knowledge library");
}

#[test]
fn init_knowledge_repo_on_a_file_or_a_missing_folder_says_not_a_folder_and_makes_nothing() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error = init_repo(&run, &missing).unwrap_err();
    assert_eq!(
        (error.kind, error.message),
        (
            ErrorKind::NotFound,
            format!("Not a folder: {}", missing.display())
        )
    );
    assert!(!missing.exists());
    let error =
        init_knowledge_repo(&run.core, InitKnowledgeRepoArgs { path: "lib".into() }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn library_show_asks_the_worker_nothing_when_the_library_file_leaves_the_library() {
    for at in [".arbor", ".arbor/library.json"] {
        let run = started_with_worker("library-show", r#"{"present":false}"#);
        let root = lib(&run, "lib");
        let outside = outside(&run);
        put(&outside, "library.json", "{}");
        let target = if at == ".arbor" {
            outside
        } else {
            outside.join("library.json")
        };
        link(&root, at, &target);
        let error = library_show(&run.core, LibraryShowArgs { root: text(&root) }).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{at}"
        );
        assert!(run.calls_to("library-show").is_empty(), "{at}");
    }
}

fn started_with_worker(command: &str, answer: &str) -> Running {
    Setup::new()
        .with_worker(&format!(
            "echo \"$*\" >> \"$here/calls\"\ncase \"$1\" in {command}) echo '{answer}' ;; esac"
        ))
        .start()
}

#[test]
fn a_dot_git_that_is_a_link_to_nothing_is_refused_and_no_repository_is_made_where_it_leads() {
    let run = start();
    identified_git(&run);
    let root = lib(&run, "lib");
    let elsewhere = run.scratch.dir.path().join("elsewhere");
    symlink(&elsewhere, root.join(".git")).unwrap();
    // `git init` follows the link and makes the repository, commit included, at its other end.
    let error = init_repo(&run, &root).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert!(!elsewhere.exists(), "a repository outside the library");
}

#[test]
fn a_commit_git_refuses_gives_gits_own_words_as_io() {
    let run = start();
    // A `git` that makes the repository and then refuses the commit, as one with no identity does.
    write_exec(
        &run.scratch.decoy_home.join(".local/bin"),
        "git",
        &format!("#!/bin/sh\ncase \"$3\" in commit) echo 'Author identity unknown' >&2; exit 128;; esac\nexec {GIT} \"$@\"\n"),
    );
    let root = lib(&run, "lib");
    let error = init_repo(&run, &root).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Io, "Author identity unknown")
    );
}

/// What a quit does to the fleet between the two calls.
fn close_between_init_and_commit(run: &Running, root: &Path) -> Result<bool, arbor_core::ApiError> {
    let fleet: &Fleet = run.core.fleet();
    let starts = Arc::new(Mutex::new(0usize));
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (reached_tx, go_rx) = (Mutex::new(reached_tx), Mutex::new(go_rx));
    {
        let starts = starts.clone();
        fleet.on_start(move |stage| {
            if stage != StartStage::Before {
                return;
            }
            let mut n = starts.lock().unwrap();
            *n += 1;
            // The second start is the commit's: the first call has ended.
            if *n == 2 {
                drop(n);
                let _ = reached_tx.lock().unwrap().send(());
                let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
            }
        });
    }
    let result = std::thread::scope(|scope| {
        let call = scope.spawn(|| init_repo(run, root));
        reached_rx
            .recv_timeout(WAIT)
            .expect("the commit was never started");
        // A quit past its grace: the fleet closes and kills what is not spared.
        assert!(fleet.close(Duration::from_secs(5)));
        // Then it waits for the spared before the last kill, which would refuse the commit: no
        // `git` runs at this moment, and the wait must not be over.
        let over = fleet.wait_spared_gone(Instant::now());
        let _ = go_tx.send(());
        let result = call.join().unwrap();
        assert!(!over, "the quit did not wait for the commit still to come");
        result
    });
    result
}

#[test]
fn a_quit_between_git_init_and_the_commit_lets_the_commit_run() {
    let run = start();
    identified_git(&run);
    let root = lib(&run, "lib");
    let result = close_between_init_and_commit(&run, &root);
    assert_eq!(result, Ok(true));
    assert_eq!(commit_subjects(&root), "Initialize Arbor knowledge library");
}

/// Two callers on one folder, the first held at its `git init` until the second is at the same
/// step (when it can be) or has waited long enough to be waiting for the first.
fn two_calls_on_one_folder(run: &Running, root: &Path) -> Vec<Result<bool, arbor_core::ApiError>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    let starts = Arc::new(AtomicUsize::new(0));
    let (first_tx, first_rx) = mpsc::channel::<()>();
    let (second_tx, second_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (first_tx, second_tx, go_rx) = (
        Mutex::new(first_tx),
        Mutex::new(second_tx),
        Mutex::new(go_rx),
    );
    {
        let starts = starts.clone();
        run.core.fleet().on_start(move |stage| {
            if stage != StartStage::Before {
                return;
            }
            match starts.fetch_add(1, Ordering::SeqCst) {
                // The first git of the first caller: held until the other has had its turn.
                0 => {
                    let _ = first_tx.lock().unwrap().send(());
                    let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
                }
                // A second one before the first has ended is a second caller at the same step.
                1 => {
                    let _ = second_tx.lock().unwrap().send(());
                }
                _ => {}
            }
        });
    }
    std::thread::scope(|scope| {
        let first = scope.spawn(|| init_repo(run, root));
        first_rx
            .recv_timeout(WAIT)
            .expect("the first git was never started");
        let second = scope.spawn(|| init_repo(run, root));
        // Either the second is at its own `git init` (and so is not made to wait for the first),
        // or it is waiting for the first and nothing more happens: both end the wait.
        let _ = second_rx.recv_timeout(core_support::NOTHING);
        let _ = go_tx.send(());
        vec![first.join().unwrap(), second.join().unwrap()]
    })
}

#[test]
fn two_calls_at_once_on_one_folder_make_one_repository_with_one_commit_and_each_gets_an_answer() {
    let run = start();
    identified_git(&run);
    let root = lib(&run, "lib");
    let mut answers: Vec<_> = two_calls_on_one_folder(&run, &root)
        .into_iter()
        .map(|answer| answer.unwrap())
        .collect();
    // The caller that made it says so, and the other finds it made.
    answers.sort();
    assert_eq!(answers, [false, true]);
    assert!(root.join(".git").exists());
    assert_eq!(commit_subjects(&root), "Initialize Arbor knowledge library");
}

/// Lets a stand-in that waits on `fifo` go when the test ends, however it ends.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let path = self.0.clone();
        std::thread::spawn(move || {
            use std::io::Write;
            if let Ok(mut pipe) = fs::OpenOptions::new().write(true).open(path) {
                let _ = pipe.write_all(b"x");
            }
        });
    }
}

/// How long the hung `git` of a test may take on its own: far longer than any test may run, so
/// that only the quit can end it. (The deadline of a call is a timing of Core.)
const GIT_DEADLINE: Duration = Duration::from_secs(3600);

#[test]
fn a_quit_while_the_git_of_the_call_hangs_ends_that_git_and_the_call_returns() {
    use common::standin::{pid_in, wait_until_dead, Fifo};
    let run = Setup::new()
        .with_timings(arbor_core::Timings {
            git_deadline: GIT_DEADLINE,
            ..arbor_core::Timings::fast()
        })
        .start();
    let pid_file = run.scratch.root.join("hung-git-pid");
    let pipe = Fifo::new(&run.scratch.root, "hung-git");
    let _release = ReleaseOnDrop(pipe.path().to_path_buf());
    // A `git` that says which process it is and then waits for a byte nobody sends.
    write_exec(
        &run.scratch.decoy_home.join(".local/bin"),
        "git",
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nread line < '{}'\n",
            pid_file.display(),
            pipe.path().display()
        ),
    );
    let root = lib(&run, "lib");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let core = run.core.clone();
    let path = text(&root);
    std::thread::spawn(move || {
        let _ = done_tx.send(init_knowledge_repo(&core, InitKnowledgeRepoArgs { path }));
    });
    assert!(core_support::until(WAIT, || pid_in(&pid_file).is_some()));
    let git = pid_in(&pid_file).unwrap();
    assert!(common::standin::is_own_child(git));
    // Nothing but the quit can end it: its own deadline is an hour off.
    assert!(
        done_rx.recv_timeout(core_support::NOTHING).is_err(),
        "the call returned before any quit"
    );
    // The quit: new work is refused, and at the ceiling the child of the call is ended too.
    let quitting = std::time::Instant::now();
    run.core.shutdown();
    assert!(
        quitting.elapsed() < GIT_DEADLINE / 100,
        "the quit took {:?}",
        quitting.elapsed()
    );
    let answer = done_rx
        .recv_timeout(WAIT)
        .expect("the call did not return after the quit");
    assert!(answer.is_err(), "{answer:?}");
    assert!(wait_until_dead(git, WAIT), "the git is still there");
    assert!(
        core_support::until(WAIT, || run.core.fleet().counts().0 == 0),
        "a child is still entered"
    );
}

#[test]
fn a_quit_that_has_come_before_the_first_call_starts_no_git_at_all() {
    let run = start();
    identified_git(&run);
    let root = lib(&run, "lib");
    assert!(run.core.fleet().close(Duration::from_secs(5)));
    let error = init_repo(&run, &root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert!(!root.join(".git").exists());
}

// --- open_folder -------------------------------------------------------------------------------

#[derive(Default)]
struct Recorder(Mutex<Vec<OpenCommand>>);

impl FolderOpener for Recorder {
    fn open(&self, command: &OpenCommand, _fleet: &Fleet) -> Result<(), arbor_core::ApiError> {
        self.0.lock().unwrap().push(command.clone());
        Ok(())
    }
}

#[test]
fn open_folder_hands_the_opener_the_system_program_and_the_one_absolute_path() {
    let run = start();
    let recorder = Arc::new(Recorder::default());
    run.core.set_folder_opener(recorder.clone());
    let root = library(&run, "lib");
    open_folder(&run.core, OpenFolderArgs { path: text(&root) }).unwrap();
    let seen = recorder.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].args, [std::ffi::OsString::from(text(&root))]);
    assert!(seen[0].program.is_absolute());
    let name = seen[0].program.file_name().unwrap().to_str().unwrap();
    assert!(["open", "xdg-open"].contains(&name), "{name}");
}

#[test]
fn open_folder_takes_an_absolute_path_only_so_no_name_can_read_as_an_option() {
    // The command that opens a folder is Core's own and private: what a test sees of it is what its
    // opener is handed, which for a path that is not absolute is nothing at all.
    let run = start();
    let recorder = Arc::new(Recorder::default());
    run.core.set_folder_opener(recorder.clone());
    for path in [
        "",
        " ",
        "-rf",
        "--help",
        HOME,
        "./x",
        UP_X,
        "x/",
        ".hidden",
        "a b",
        "a\nb",
        "a\0b",
        "名前.txt",
        "relative/path",
    ] {
        let error = open_folder(&run.core, OpenFolderArgs { path: path.into() }).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{path:?}");
    }
    assert!(recorder.0.lock().unwrap().is_empty());
    for path in ABSOLUTE_PATHS {
        open_folder(&run.core, OpenFolderArgs { path: path.into() }).unwrap();
        let seen = recorder.0.lock().unwrap().pop().unwrap();
        assert_eq!(seen.args, [std::ffi::OsString::from(path)]);
        assert!(seen.args[0].to_str().unwrap().starts_with('/'));
    }
}

#[test]
fn a_core_made_for_a_test_cannot_start_the_system_file_manager() {
    // Nothing in a test has put an opener in place: the one Core made for itself is the refusing
    // one, so the call fails before any program is named, and no program is started.
    let run = start();
    let root = library(&run, "lib");
    let error = open_folder(&run.core, OpenFolderArgs { path: text(&root) }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "A Core made for a test does not open the system's file manager."
    );
}

#[test]
fn open_folder_refuses_a_relative_path_before_anything_is_asked() {
    let run = start();
    let recorder = Arc::new(Recorder::default());
    run.core.set_folder_opener(recorder.clone());
    let error = open_folder(&run.core, OpenFolderArgs { path: "-rf".into() }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(recorder.0.lock().unwrap().is_empty());
}

#[test]
fn a_link_that_leaves_the_library_is_not_followed_by_a_listing() {
    let run = start();
    let root = library(&run, "lib");
    link(&root, "Escape", &outside(&run));
    assert_eq!(courses(&run, &root).unwrap(), ["Bio", "Chem"]);
}
