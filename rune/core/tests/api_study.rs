//! The study group of the api on a scratch library, through a started Core: the progress files,
//! `append_card`, `study_today` and the plan's tasks. The worker is a stand-in that writes down
//! the arguments it was given and answers what the test left for it; `api_study_real.rs` runs
//! the same calls against the real one.
//!
//! The libraries are git repositories whose own config names the user, so that a library's user
//! and role are the ones the test says.

mod common;
mod core_support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use arbor_core::api::courses::{set_course_meta, SetCourseMetaArgs};
use arbor_core::api::study::*;
use arbor_core::progress_files::{Counts, ProgressEntry, ProgressFile};
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, ErrorKind};
use common::library_in;
use common::standin::Fifo;
use core_support::{job_ended, make_repository, submit_update, Running, Setup, WAIT};
use serde_json::{json, Value};

const ME: &str = "me@x.org";

/// A worker that writes each call's arguments to `argv` (one line, a unit separator between
/// them) and answers the file `answer-<command>` when the test made one, or a plain answer;
/// `fail-<command>` makes it print that text and fail.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
if [ -e "$here/fail-$1" ]; then cat "$here/fail-$1" >&2; exit 1; fi
if [ -e "$here/answer-$1" ]; then cat "$here/answer-$1"; exit 0; fi
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  update)
    echo '{"type":"run_started"}'
    if [ -p "$here/job-enter" ]; then printf x > "$here/job-enter"; read x < "$here/job-gate"; fi
    echo '{"type":"run_done"}' ;;
  sync) echo '{"ok":true,"action":"pushed"}' ;;
  study-today) echo '{"courses":[],"weak_topics":[],"quiz_accuracy":{"this_week":{"correct":0,"total":0},"last_week":{"correct":0,"total":0}},"next_exam":null}' ;;
  study-plan) echo '{"done":0,"total":0,"tasks":[]}' ;;
  course-meta) echo '{}' ;;
  append-card) echo '{"id":"c1","front":"f","back":"b","tags":[],"source":{"digest":"digests/a.md","heading":null}}' ;;
esac
"#;

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

/// A shared library with the user as `role` in it (`None`: no library file), one class with a
/// digest and a deck.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some(ME));
    put(&root, "Bio/digests/a.md", "# A\n");
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{"schema_version":1,"course":"Bio","cards":[]}"#,
    );
    if let Some(role) = role {
        let members = if role == "stranger" {
            json!([{"email": "o@x.org", "role": "owner"}])
        } else {
            json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}])
        };
        put(
            &root,
            ".arbor/library.json",
            &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        );
    }
    root
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// Every call the worker got, as its arguments, but for Core's own sign-in check at its start,
/// which comes when it comes.
fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .filter(|call| call.first().map(String::as_str) != Some("check-auth"))
        .collect()
}

fn calls_to(run: &Running, command: &str) -> Vec<Vec<String>> {
    argv(run)
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some(command))
        .collect()
}

fn progress_path(root: &Path, kind: &str) -> PathBuf {
    root.join(format!(".arbor/users/{ME}/local/Bio.{kind}.json"))
}

fn flash_args(root: &Path, data: ProgressFile) -> WriteFlashcardProgressArgs {
    WriteFlashcardProgressArgs {
        root: text(root),
        course: "Bio".into(),
        data,
    }
}

fn read_flash(run: &Running, root: &Path) -> Result<ProgressFile, ApiError> {
    read_flashcard_progress(
        &run.core,
        ReadFlashcardProgressArgs {
            root: text(root),
            course: "Bio".into(),
        },
    )
}

// --- progress files ----------------------------------------------------------------------------

/// A progress file as the Tauri app, the worker and a newer Arbor might have left it: a key at
/// the top that is not a card, entries with fields this code does not know, an entry of a
/// shape it does not know and counts that are not whole numbers.
const FILE: &str = r#"{
  "c1": {"seen": 3, "correct": 2, "wrong": 1, "due_at": "2026-01-02T00:00:00Z", "ease": 2.5, "future": {"a": [1, null]}},
  "c2": {"seen": 1, "correct": 1, "wrong": 0},
  "c3": "not an object",
  "c4": {"seen": 1.5, "correct": 0, "wrong": 0, "x": true},
  "c5": null,
  "c6": {"seen": null},
  "version": 7
}"#;

#[test]
fn what_a_progress_file_holds_that_this_code_does_not_know_survives_a_read_and_a_write() {
    let run = start();
    let root = library(&run, None);
    for kind in ["flashcards", "quiz"] {
        put(
            &root,
            &format!(".arbor/users/{ME}/local/Bio.{kind}.json"),
            FILE,
        );
    }
    let data = read_flash(&run, &root).unwrap();
    // The known fields are typed, the rest is kept.
    let ProgressEntry::Counts(c1) = &data.entries["c1"] else {
        panic!("c1 is counts: {:?}", data.entries["c1"])
    };
    assert_eq!((c1.seen, c1.correct, c1.wrong), (3, 2, 1));
    assert_eq!(c1.extra["due_at"], "2026-01-02T00:00:00Z");
    assert_eq!(c1.extra["future"], json!({"a": [1, null]}));
    assert_eq!(
        data.entries["c3"],
        ProgressEntry::Other(json!("not an object"))
    );
    write_flashcard_progress(&run.core, flash_args(&root, data)).unwrap();
    // Written back: every field of every entry is there, in v0.6.3's order (alphabetical) and
    // layout (two spaces, a line break at the end).
    let expected = serde_json::to_string_pretty(&arbor_core::json_keys::sorted_keys(
        &serde_json::from_str::<Value>(FILE).unwrap(),
    ))
    .unwrap()
        + "\n";
    let written = fs::read_to_string(progress_path(&root, "flashcards")).unwrap();
    assert_eq!(written, expected);
    assert!(written.find("\"correct\"").unwrap() < written.find("\"seen\"").unwrap());
    assert_eq!(
        serde_json::from_str::<Value>(&written).unwrap(),
        serde_json::from_str::<Value>(FILE).unwrap()
    );
    // The quiz file goes the same way.
    let quiz = read_quiz_progress(
        &run.core,
        ReadQuizProgressArgs {
            root: text(&root),
            course: "Bio".into(),
        },
    )
    .unwrap();
    write_quiz_progress(
        &run.core,
        WriteQuizProgressArgs {
            root: text(&root),
            course: "Bio".into(),
            data: quiz,
        },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(progress_path(&root, "quiz")).unwrap())
            .unwrap(),
        serde_json::from_str::<Value>(FILE).unwrap()
    );
}

#[test]
fn a_write_has_v063s_bytes_and_a_read_of_nothing_is_empty() {
    let run = start();
    let root = library(&run, None);
    assert_eq!(read_flash(&run, &root).unwrap(), ProgressFile::default());
    let mut entries = BTreeMap::new();
    entries.insert(
        "b".to_string(),
        ProgressEntry::Counts(Counts {
            seen: 2,
            correct: 1,
            wrong: 1,
            extra: Default::default(),
        }),
    );
    entries.insert(
        "a".to_string(),
        ProgressEntry::Other(json!({"z": 1, "y": [true]})),
    );
    write_flashcard_progress(&run.core, flash_args(&root, ProgressFile { entries })).unwrap();
    assert_eq!(
        fs::read_to_string(progress_path(&root, "flashcards")).unwrap(),
        "{\n  \"a\": {\n    \"y\": [\n      true\n    ],\n    \"z\": 1\n  },\n  \"b\": {\n    \"correct\": 1,\n    \"seen\": 2,\n    \"wrong\": 1\n  }\n}\n"
    );
    // An empty file is `{}` and a line break.
    write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default())).unwrap();
    assert_eq!(
        fs::read_to_string(progress_path(&root, "flashcards")).unwrap(),
        "{}\n"
    );
}

#[test]
fn a_progress_file_that_is_not_an_object_or_not_json_fails_the_read_with_v063s_text() {
    let run = start();
    let root = library(&run, None);
    let flash = progress_path(&root, "flashcards");
    put(
        &root,
        &format!(".arbor/users/{ME}/local/Bio.flashcards.json"),
        "[1]",
    );
    let error = read_flash(&run, &root).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Io, "Flashcard progress must be a JSON object")
    );
    put(
        &root,
        &format!(".arbor/users/{ME}/local/Bio.quiz.json"),
        "\"x\"",
    );
    let error = read_quiz_progress(
        &run.core,
        ReadQuizProgressArgs {
            root: text(&root),
            course: "Bio".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.message, "Quiz progress must be a JSON object");
    fs::write(&flash, "{not json").unwrap();
    let error = read_flash(&run, &root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("key must be a string"), "{error}");
    // A write replaces it, as v0.6.3's did.
    write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default())).unwrap();
    assert_eq!(fs::read_to_string(&flash).unwrap(), "{}\n");
}

#[test]
fn a_write_that_fails_leaves_the_old_file_and_no_temporary_file() {
    let run = start();
    let root = library(&run, None);
    let local = root.join(format!(".arbor/users/{ME}/local"));
    // The file's place is a folder with something in it: it can't be replaced.
    fs::create_dir_all(local.join("Bio.flashcards.json/inner")).unwrap();
    let error = write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default()))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    let names: Vec<_> = fs::read_dir(&local)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["Bio.flashcards.json"]);
    // The folder for it can't be made: nothing is left.
    let run = start();
    let root = library(&run, None);
    put(&root, &format!(".arbor/users/{ME}/local"), "a file");
    let error = write_quiz_progress(
        &run.core,
        WriteQuizProgressArgs {
            root: text(&root),
            course: "Bio".into(),
            data: ProgressFile::default(),
        },
    )
    .unwrap_err();
    // A path whose folder is a file can't be resolved, which the library's paths refuse.
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert_eq!(
        fs::read_to_string(root.join(format!(".arbor/users/{ME}/local"))).unwrap(),
        "a file"
    );
}

#[test]
fn two_writes_at_once_never_leave_a_half_written_file() {
    let run = start();
    let root = library(&run, None);
    let mut threads = Vec::new();
    for n in 0..4u64 {
        let (core, root) = (run.core.clone(), root.clone());
        threads.push(std::thread::spawn(move || {
            for i in 0..25u64 {
                let mut entries = BTreeMap::new();
                for k in 0..50 {
                    entries.insert(
                        format!("card-{n}-{k}"),
                        ProgressEntry::Counts(Counts {
                            seen: i,
                            correct: i,
                            wrong: 0,
                            extra: Default::default(),
                        }),
                    );
                }
                write_flashcard_progress(&core, flash_args(&root, ProgressFile { entries }))
                    .unwrap();
                // Whatever is read in between is a whole file of one of the writers.
                let data = read_flashcard_progress(
                    &core,
                    ReadFlashcardProgressArgs {
                        root: text(&root),
                        course: "Bio".into(),
                    },
                )
                .unwrap();
                assert_eq!(data.entries.len(), 50);
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let local = root.join(format!(".arbor/users/{ME}/local"));
    let names: Vec<_> = fs::read_dir(local)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["Bio.flashcards.json"], "a temporary file stayed");
}

#[test]
fn the_progress_of_an_older_arbor_moves_to_the_users_folder_once_and_loses_nothing() {
    let run = start();
    let root = library(&run, None);
    let old = ".arbor/progress/Bio.flashcards.json";
    put(&root, old, r#"{"c1":{"seen":1,"correct":1,"wrong":0}}"#);
    let first = read_flash(&run, &root).unwrap();
    assert_eq!(first.entries.len(), 1);
    assert!(!root.join(old).exists());
    assert!(root
        .join(".arbor/progress/Bio.flashcards.json.bak")
        .is_file());
    assert!(progress_path(&root, "flashcards").is_file());
    // Asked again, nothing moves and nothing changes.
    assert_eq!(read_flash(&run, &root).unwrap(), first);
    // A new file at the old place: the new file is there, so the old one stays where it is.
    put(&root, old, r#"{"zz":{"seen":9,"correct":9,"wrong":0}}"#);
    assert_eq!(read_flash(&run, &root).unwrap(), first);
    assert!(root.join(old).is_file());
}

#[test]
fn an_older_copy_next_to_its_bak_is_removed_after_the_copy_and_a_folder_in_its_place_is_left() {
    let run = start();
    let root = library(&run, None);
    put(
        &root,
        ".arbor/progress/Bio.flashcards.json",
        r#"{"c1":{"seen":1,"correct":1,"wrong":0}}"#,
    );
    put(&root, ".arbor/progress/Bio.flashcards.json.bak", "kept");
    assert_eq!(read_flash(&run, &root).unwrap().entries.len(), 1);
    assert!(!root.join(".arbor/progress/Bio.flashcards.json").exists());
    assert_eq!(
        fs::read_to_string(root.join(".arbor/progress/Bio.flashcards.json.bak")).unwrap(),
        "kept"
    );
    // The old copy is a folder: it is not a file, and there is nothing to move.
    let run = start();
    let root = library(&run, None);
    fs::create_dir_all(root.join(".arbor/progress/Bio.flashcards.json")).unwrap();
    assert_eq!(read_flash(&run, &root).unwrap(), ProgressFile::default());
    assert!(!progress_path(&root, "flashcards").exists());
}

#[test]
fn a_link_that_leaves_the_library_at_any_step_is_invalid_path_and_nothing_is_made_outside() {
    for at in [
        ".arbor",
        ".arbor/progress",
        ".arbor/users",
        &format!(".arbor/users/{ME}"),
        &format!(".arbor/users/{ME}/local"),
        &format!(".arbor/users/{ME}/local/Bio.flashcards.json"),
        ".arbor/progress/Bio.flashcards.json",
    ] {
        for (older, write) in [(false, false), (false, true), (true, false), (true, true)] {
            let run = start();
            let root = library(&run, None);
            let outside = run.scratch.dir.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(
                outside.join("victim"),
                r#"{"x":{"seen":1,"correct":1,"wrong":0}}"#,
            )
            .unwrap();
            // The older copy is made in the library first, where a link above it or at it
            // then takes its place.
            if older {
                put(&root, ".arbor/progress/Bio.flashcards.json", "{}");
            }
            let place = root.join(at);
            match fs::symlink_metadata(&place) {
                Ok(found) if found.is_dir() => fs::remove_dir_all(&place).unwrap(),
                Ok(_) => fs::remove_file(&place).unwrap(),
                Err(_) => {}
            }
            fs::create_dir_all(place.parent().unwrap()).unwrap();
            let target = if at.ends_with(".json") {
                outside.join("victim")
            } else {
                outside.clone()
            };
            symlink(&target, &place).unwrap();
            let before = common::tree_of(&outside);
            let answer = if write {
                write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default()))
                    .map(|()| String::new())
            } else {
                read_flash(&run, &root).map(|d| format!("{d:?}"))
            };
            let error = answer.expect_err(&format!("{at} (older: {older}, write: {write})"));
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Invalid, "Invalid path"),
                "{at} (older: {older}, write: {write})"
            );
            assert_eq!(
                common::tree_of(&outside),
                before,
                "{at} (older: {older}, write: {write})"
            );
        }
    }
}

#[test]
fn a_class_that_is_not_one_plain_name_is_refused_before_any_file_work() {
    let run = start();
    let root = library(&run, None);
    let awkward = common::api_values::IDS.iter().chain(&["study", "Local"]);
    for &course in awkward {
        let error = read_flashcard_progress(
            &run.core,
            ReadFlashcardProgressArgs {
                root: text(&root),
                course: course.into(),
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{course:?}");
    }
    assert!(!root.join(".arbor").exists());
}

#[test]
fn a_library_with_no_email_keeps_progress_under_arbor_at_localhost() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, None);
    write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default())).unwrap();
    assert!(root
        .join(".arbor/users/arbor@localhost/local/Bio.flashcards.json")
        .is_file());
}

#[test]
fn flashcard_and_quiz_progress_default_empty_and_round_trip_for_a_library_with_no_email() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, None);
    for (kind, id) in [("flashcards", "fc_12345678"), ("quiz", "q_12345678")] {
        let progress: ProgressFile =
            serde_json::from_value(json!({ id: {"seen": 2, "correct": 1, "wrong": 0} })).unwrap();
        let args = |data| (text(&root), "Biology".to_string(), data);
        if kind == "flashcards" {
            let (root_text, course, _) = args(ProgressFile::default());
            let read = |run: &Running| {
                read_flashcard_progress(
                    &run.core,
                    ReadFlashcardProgressArgs {
                        root: root_text.clone(),
                        course: course.clone(),
                    },
                )
                .unwrap()
            };
            assert_eq!(read(&run), ProgressFile::default());
            write_flashcard_progress(
                &run.core,
                WriteFlashcardProgressArgs {
                    root: root_text.clone(),
                    course: course.clone(),
                    data: progress.clone(),
                },
            )
            .unwrap();
            assert_eq!(read(&run), progress);
        } else {
            let (root_text, course, _) = args(ProgressFile::default());
            let read = |run: &Running| {
                read_quiz_progress(
                    &run.core,
                    ReadQuizProgressArgs {
                        root: root_text.clone(),
                        course: course.clone(),
                    },
                )
                .unwrap()
            };
            assert_eq!(read(&run), ProgressFile::default());
            write_quiz_progress(
                &run.core,
                WriteQuizProgressArgs {
                    root: root_text.clone(),
                    course: course.clone(),
                    data: progress.clone(),
                },
            )
            .unwrap();
            assert_eq!(read(&run), progress);
        }
        assert!(root
            .join(format!(
                ".arbor/users/arbor@localhost/local/Biology.{kind}.json"
            ))
            .is_file());
    }
}

// --- who may write -----------------------------------------------------------------------------

fn card(root: &Path) -> AppendCardArgs {
    card_at(&text(root))
}

fn card_at(root: &str) -> AppendCardArgs {
    AppendCardArgs {
        root: root.to_string(),
        course: "Bio".into(),
        front: "Q".into(),
        back: "A".into(),
        digest: "digests/a.md".into(),
        heading: None,
        page: None,
    }
}

fn toggle(root: &Path) -> StudyPlanToggleArgs {
    toggle_at(&text(root))
}

fn toggle_at(root: &str) -> StudyPlanToggleArgs {
    StudyPlanToggleArgs {
        root: root.to_string(),
        course: "Bio".into(),
        task: "0123456789".into(),
        done: true,
    }
}

#[test]
fn a_viewer_and_a_stranger_get_v063s_refusal_from_append_card_before_the_worker_and_still_save_their_own_progress(
) {
    for role in ["viewer", "stranger"] {
        let run = start();
        let root = library(&run, Some(role));
        let before = common::tree_of(&root);
        let error = append_card(&run.core, card(&root)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{role}");
        assert_eq!(error.message, VIEWER_WRITE_DENIED, "{role}");
        assert!(argv(&run).is_empty(), "{role}: the worker was asked");
        assert_eq!(common::tree_of(&root), before, "{role}: a file was made");
        // Their own progress, and the plan's tasks, are theirs to write.
        write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default())).unwrap();
        write_quiz_progress(
            &run.core,
            WriteQuizProgressArgs {
                root: text(&root),
                course: "Bio".into(),
                data: ProgressFile::default(),
            },
        )
        .unwrap();
        study_plan_toggle(&run.core, toggle(&root)).unwrap();
        assert_eq!(calls_to(&run, "study-plan").len(), 1, "{role}");
        assert!(progress_path(&root, "flashcards").is_file());
        assert!(progress_path(&root, "quiz").is_file());
    }
}

#[test]
fn an_editor_an_owner_and_a_library_with_no_file_may_add_a_card() {
    for role in [Some("editor"), Some("owner"), None] {
        let run = start();
        let root = library(&run, role);
        let card = append_card(&run.core, card(&root)).unwrap();
        assert_eq!(card.id, "c1");
        assert_eq!(calls_to(&run, "append-card").len(), 1, "{role:?}");
    }
}

#[test]
fn a_library_file_that_is_broken_refuses_a_card_and_never_lets_it_through_while_progress_is_saved()
{
    let run = start();
    let root = library(&run, None);
    put(&root, ".arbor/library.json", "{ broken");
    let error = append_card(&run.core, card(&root)).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Io, "Invalid library.json")
    );
    assert!(argv(&run).is_empty());
    put(
        &root,
        ".arbor/library.json",
        r#"{"name":"S","created_by":"o","members":[],"password":"x"}"#,
    );
    let error = append_card(&run.core, card(&root)).unwrap_err();
    assert_eq!(error.message, "library.json must not contain credentials");
    write_flashcard_progress(&run.core, flash_args(&root, ProgressFile::default())).unwrap();
    study_plan_toggle(&run.core, toggle(&root)).unwrap();
}

#[test]
fn a_role_taken_away_holds_at_the_next_call() {
    let run = start();
    let root = library(&run, Some("editor"));
    append_card(&run.core, card(&root)).unwrap();
    put(
        &root,
        ".arbor/library.json",
        &json!({"name":"S","created_by":"o@x.org","members":[
            {"email":"o@x.org","role":"owner"},{"email":ME,"role":"viewer"}]})
        .to_string(),
    );
    assert_eq!(
        append_card(&run.core, card(&root)).unwrap_err().message,
        VIEWER_WRITE_DENIED
    );
    assert_eq!(calls_to(&run, "append-card").len(), 1);
}

#[test]
fn the_workers_own_viewer_refusal_is_invalid_and_a_busy_library_is_busy() {
    let run = start();
    let root = library(&run, None);
    fs::write(
        run.scratch.root.join("fail-append-card"),
        VIEWER_WRITE_DENIED,
    )
    .unwrap();
    let error = append_card(&run.core, card(&root)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error:?}");
    assert!(error.message.ends_with(VIEWER_WRITE_DENIED));
    fs::write(
        run.scratch.root.join("fail-append-card"),
        "The library is busy. Try again in a moment.",
    )
    .unwrap();
    assert_eq!(
        append_card(&run.core, card(&root)).unwrap_err().kind,
        ErrorKind::Busy
    );
    fs::write(
        run.scratch.root.join("fail-append-card"),
        "digest file does not exist",
    )
    .unwrap();
    assert_eq!(
        append_card(&run.core, card(&root)).unwrap_err().kind,
        ErrorKind::Io
    );
}

#[test]
fn only_the_start_of_the_workers_own_text_makes_an_error_busy_or_invalid() {
    let run = start();
    let root = library(&run, None);
    let fail = run.scratch.root.join("fail-append-card");
    for text in [
        "a digest says: The library is busy. Try again in a moment.".to_string(),
        "digests/a (1): The library is busy. Try again in a moment.".to_string(),
        format!("a digest says: {VIEWER_WRITE_DENIED}"),
        format!("digests/a (1): {VIEWER_WRITE_DENIED}"),
    ] {
        fs::write(&fail, &text).unwrap();
        let error = append_card(&run.core, card(&root)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{text}");
        assert!(error.message.ends_with(&text), "{error}");
    }
    fs::remove_file(&fail).unwrap();
    // A last line that is no JSON is quoted in the error, and is no text of the worker's own.
    for text in ["The library is busy.", VIEWER_WRITE_DENIED] {
        fs::write(
            run.scratch.root.join("answer-append-card"),
            format!("digests/a (1): {text}"),
        )
        .unwrap();
        let error = append_card(&run.core, card(&root)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{text}");
        assert!(error.message.ends_with(text), "{error}");
    }
}

// --- append_card -------------------------------------------------------------------------------

#[test]
fn append_card_passes_the_arguments_as_v063_built_them() {
    let run = start();
    let root = library(&run, None);
    let mut args = card(&root);
    args.heading = Some("  Mitosis ".into());
    args.page = Some(" 4-5 ".into());
    append_card(&run.core, args).unwrap();
    let mut args = card(&root);
    args.heading = Some("   ".into());
    args.page = Some("".into());
    args.front = "  padded front ".into();
    append_card(&run.core, args).unwrap();
    let calls = calls_to(&run, "append-card");
    assert_eq!(
        calls[0],
        [
            "append-card",
            "--root",
            &text(&root),
            "--course",
            "Bio",
            "--front",
            "Q",
            "--back",
            "A",
            "--digest",
            "digests/a.md",
            "--heading",
            "Mitosis",
            "--page",
            "4-5"
        ]
    );
    // A blank heading or page is left out; the front is given as it was typed.
    assert_eq!(
        calls[1],
        [
            "append-card",
            "--root",
            &text(&root),
            "--course",
            "Bio",
            "--front",
            "  padded front ",
            "--back",
            "A",
            "--digest",
            "digests/a.md"
        ]
    );
}

#[test]
fn a_card_is_added_while_a_job_runs_in_the_library() {
    let run = start();
    let root = library(&run, None);
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    // The job is in its worker and stays there until the gate is signalled.
    enter.wait(WAIT);
    assert!(!job_ended(&run.events.all(), &job));

    let added = append_card(&run.core, card(&root)).expect("a running job does not stop a card");

    assert_eq!(added.id, "c1");
    let cards: Vec<_> = argv(&run)
        .into_iter()
        .filter(|call| call[0] == "append-card")
        .collect();
    assert_eq!(cards.len(), 1);
    assert!(
        !job_ended(&run.events.all(), &job),
        "the card was added beside the job, not after it"
    );
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

#[test]
fn append_card_refuses_a_blank_text_with_v063s_words_before_anything_else() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries/none");
    for (which, expect) in [
        ("front", "front is required"),
        ("back", "back is required"),
        ("digest", "digest is required"),
    ] {
        let mut args = card(&missing);
        match which {
            "front" => args.front = " \n".into(),
            "back" => args.back = "".into(),
            _ => args.digest = "  ".into(),
        }
        let error = append_card(&run.core, args).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, expect)
        );
    }
    assert!(argv(&run).is_empty());
}

#[test]
fn a_card_whose_text_starts_with_a_dash_goes_to_the_worker_as_v063_sent_it() {
    let run = start();
    let root = library(&run, None);
    let mut args = card(&root);
    args.front = "-1 is the answer".into();
    args.heading = Some("--not-a-flag".into());
    append_card(&run.core, args).unwrap();
    let call = &calls_to(&run, "append-card")[0];
    // Each text is its own argument after its option, never joined with `=`.
    let front = call.iter().position(|a| a == "--front").unwrap();
    assert_eq!(call[front + 1], "-1 is the answer");
    let heading = call.iter().position(|a| a == "--heading").unwrap();
    assert_eq!(call[heading + 1], "--not-a-flag");
}

#[test]
fn append_card_log_and_errors_never_hold_the_text_of_a_card() {
    let run = start();
    let root = library(&run, None);
    fs::write(
        run.scratch.root.join("fail-append-card"),
        "digest file does not exist",
    )
    .unwrap();
    let mut args = card(&root);
    args.front = "SECRET-FRONT".into();
    args.back = "SECRET-BACK".into();
    let error = append_card(&run.core, args).unwrap_err();
    assert!(!error.message.contains("SECRET"), "{error}");
    assert!(!run.log().contains("SECRET"), "{}", run.log());
}

#[test]
fn a_digest_outside_the_form_the_worker_reads_is_left_to_the_worker_to_refuse() {
    let run = start();
    let root = library(&run, None);
    use common::api_values::{ABS_HOSTS, UP_DIGEST, UP_FILE};
    for digest in [UP_FILE, UP_DIGEST, ABS_HOSTS, "a\\b.md", "digests/a/b.md"] {
        let mut args = card(&root);
        args.digest = digest.into();
        append_card(&run.core, args).unwrap();
    }
    assert_eq!(calls_to(&run, "append-card").len(), 5);
}

// --- study_today and the plan ------------------------------------------------------------------

#[test]
fn study_today_gives_the_worker_cores_clock_unless_it_is_given_one() {
    let run = start();
    let root = library(&run, None);
    for now in [None, Some(""), Some("  \n")] {
        study_today(
            &run.core,
            StudyTodayArgs {
                root: text(&root),
                now: now.map(str::to_string),
            },
        )
        .unwrap();
    }
    study_today(
        &run.core,
        StudyTodayArgs {
            root: text(&root),
            now: Some(" 2030-01-02T03:04:05Z ".into()),
        },
    )
    .unwrap();
    let calls = calls_to(&run, "study-today");
    // The fixed clock of the test is 2026-12-23 10:11:12 (and 345 ms, which RFC 3339 drops).
    for call in &calls[..3] {
        assert_eq!(call[3..], ["--now", "2026-12-23T10:11:12Z"], "{call:?}");
    }
    assert_eq!(calls[3][3..], ["--now", "2030-01-02T03:04:05Z"]);
    assert_eq!(calls[3].len(), 5);
}

#[test]
fn study_today_is_typed_and_a_missing_required_field_is_invalid_worker_json() {
    let run = start();
    let root = library(&run, None);
    fs::write(
        run.scratch.root.join("answer-study-today"),
        json!({
            "courses": [
                {"course": "Bio", "digest_count": 2, "due_ids": ["a"], "deck_count": 3, "mastered": 1,
                 "mastery": 0.5, "exam_date": "2027-01-01", "days_to_exam": 9,
                 "plan": {"done": 1, "total": 4}, "future_field": 1},
                {"course": "Chem", "digest_count": 0, "deck_count": 0, "mastered": 0, "error": "bad"}
            ],
            "weak_topics": [{"course": "Bio", "label": "L", "digest": "digests/a.md", "heading": null,
                             "wrong_rate": 0.5, "wrong": 1, "correct": 1}],
            "quiz_accuracy": {"this_week": {"correct": 1, "total": 2}, "last_week": {"correct": 0, "total": 0}},
            "next_exam": {"course": "Bio", "exam_date": "2027-01-01", "days_to_exam": 9}
        })
        .to_string(),
    )
    .unwrap();
    let today = study_today(
        &run.core,
        StudyTodayArgs {
            root: text(&root),
            now: None,
        },
    )
    .unwrap();
    assert_eq!(today.courses.len(), 2);
    assert_eq!(
        today.courses[0].plan,
        Some(PlanProgress { done: 1, total: 4 })
    );
    // What the worker leaves out of a failing class is empty.
    assert_eq!(today.courses[1].error.as_deref(), Some("bad"));
    assert!(today.courses[1].due_ids.is_empty() && today.courses[1].mastery.is_none());
    assert_eq!(today.next_exam.unwrap().days_to_exam, 9);
    // A required field gone.
    fs::write(
        run.scratch.root.join("answer-study-today"),
        r#"{"courses":[]}"#,
    )
    .unwrap();
    let error = study_today(
        &run.core,
        StudyTodayArgs {
            root: text(&root),
            now: None,
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error
            .message
            .starts_with("invalid worker json: missing field"),
        "{error}"
    );
}

#[test]
fn the_plan_commands_pass_v063s_arguments_and_no_now() {
    let run = start();
    let root = library(&run, None);
    fs::write(
        run.scratch.root.join("answer-study-plan"),
        r#"{"done":1,"total":2,"tasks":[{"id":"0123456789","text":"t","done":true},{"id":"abcdef0123","text":"u","done":false}]}"#,
    )
    .unwrap();
    let status = study_plan_toggle(&run.core, toggle(&root)).unwrap();
    assert_eq!((status.done, status.total, status.tasks.len()), (1, 2, 2));
    study_plan_toggle(
        &run.core,
        StudyPlanToggleArgs {
            done: false,
            ..toggle(&root)
        },
    )
    .unwrap();
    study_plan_status(
        &run.core,
        StudyPlanStatusArgs {
            root: text(&root),
            course: "Bio".into(),
        },
    )
    .unwrap();
    let calls = calls_to(&run, "study-plan");
    assert_eq!(
        calls[0],
        [
            "study-plan",
            "--root",
            &text(&root),
            "--course",
            "Bio",
            "toggle",
            "--task",
            "0123456789",
            "--done",
            "true"
        ]
    );
    assert_eq!(calls[1][9], "false");
    assert_eq!(
        calls[2],
        [
            "study-plan",
            "--root",
            &text(&root),
            "--course",
            "Bio",
            "status"
        ]
    );
    assert!(calls
        .iter()
        .all(|call| !call.contains(&"--now".to_string())));
}

#[test]
fn a_task_id_that_is_not_ten_lower_case_hex_characters_and_a_reserved_class_are_refused_with_v063s_words(
) {
    let run = start();
    let root = library(&run, None);
    for task in [
        "",
        "012345678",
        "01234567890",
        "0123456ABC",
        "0123456xyz",
        "ｆｆｆｆｆｆｆｆｆｆ",
    ] {
        let error = study_plan_toggle(
            &run.core,
            StudyPlanToggleArgs {
                task: task.into(),
                ..toggle(&root)
            },
        )
        .unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "task must be a 10-character hex id"),
            "{task:?}"
        );
    }
    for course in ["study", "Local", "CHAT", ".arbor"] {
        let error = study_plan_status(
            &run.core,
            StudyPlanStatusArgs {
                root: text(&root),
                course: course.into(),
            },
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            format!("{course} is a reserved name and cannot be used as a class")
        );
    }
    let error = study_plan_status(
        &run.core,
        StudyPlanStatusArgs {
            root: text(&root),
            course: "a/b".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.message, "Invalid course");
    assert!(argv(&run).is_empty());
}

#[test]
fn the_worker_is_not_asked_when_a_file_it_would_read_leads_out_of_the_library() {
    let run = start();
    let root = library(&run, None);
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("plan.md"), "- [ ] outside task\n").unwrap();
    fs::create_dir_all(root.join("Bio/study")).unwrap();
    symlink(outside.join("plan.md"), root.join("Bio/study/plan.md")).unwrap();
    let error = study_plan_status(
        &run.core,
        StudyPlanStatusArgs {
            root: text(&root),
            course: "Bio".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert!(study_plan_toggle(&run.core, toggle(&root)).is_err());
    // `study_today` looks at every class of the library.
    assert!(study_today(
        &run.core,
        StudyTodayArgs {
            root: text(&root),
            now: None
        }
    )
    .is_err());
    assert!(argv(&run).is_empty());
}

// --- the files v0.6.3 wrote ------------------------------------------------------------------------

#[test]
fn the_progress_files_are_byte_for_byte_those_v063_wrote_of_the_same_data() {
    let run = start();
    let root = library(&run, None);
    for (kind, input, theirs) in [
        (
            "flashcards",
            "progress/flashcards-input.json",
            "progress/flashcards-v063.json",
        ),
        (
            "quiz",
            "progress/quiz-input.json",
            "progress/quiz-v063.json",
        ),
    ] {
        let data: ProgressFile =
            serde_json::from_str(&fs::read_to_string(common::files::tauri_fixture(input)).unwrap())
                .unwrap();
        if kind == "flashcards" {
            write_flashcard_progress(&run.core, flash_args(&root, data)).unwrap();
        } else {
            write_quiz_progress(
                &run.core,
                WriteQuizProgressArgs {
                    root: text(&root),
                    course: "Bio".into(),
                    data,
                },
            )
            .unwrap();
        }
        assert_eq!(
            fs::read_to_string(progress_path(&root, kind)).unwrap(),
            fs::read_to_string(common::files::tauri_fixture(theirs)).unwrap(),
            "{kind}"
        );
    }
    // And v0.6.3's own file reads and writes back unchanged.
    let read = read_flash(&run, &root).unwrap();
    write_flashcard_progress(&run.core, flash_args(&root, read)).unwrap();
    assert_eq!(
        fs::read_to_string(progress_path(&root, "flashcards")).unwrap(),
        fs::read_to_string(common::files::tauri_fixture(
            "progress/flashcards-v063.json"
        ))
        .unwrap()
    );
}

// --- libraries whose `.git` is not a folder ----------------------------------------------------

fn run_git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A library that is a linked worktree of a repository next to it: its `.git` is a file.
fn linked_worktree(run: &Running) -> PathBuf {
    let main = run.scratch.dir.path().join("main-repository");
    fs::create_dir_all(&main).unwrap();
    run_git(&main, &["init", "-q"]);
    run_git(&main, &["config", "user.email", ME]);
    run_git(&main, &["config", "user.name", "T"]);
    run_git(
        &main,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "start",
        ],
    );
    let root = library_in(&run.scratch, "linked");
    run_git(
        &main,
        &["worktree", "add", "-q", "--detach", root.to_str().unwrap()],
    );
    assert!(root.join(".git").is_file());
    put(&root, "Bio/digests/a.md", "# A\n");
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{"schema_version":1,"course":"Bio","cards":[]}"#,
    );
    root
}

/// The four calls that start the worker on a class, each answered by the stand-in.
fn the_four_calls(run: &Running, root: &Path) -> Vec<Result<(), ApiError>> {
    vec![
        append_card(&run.core, card(root)).map(drop),
        study_plan_toggle(&run.core, toggle(root)).map(drop),
        study_plan_status(
            &run.core,
            StudyPlanStatusArgs {
                root: text(root),
                course: "Bio".into(),
            },
        )
        .map(drop),
        study_today(
            &run.core,
            StudyTodayArgs {
                root: text(root),
                now: None,
            },
        )
        .map(drop),
    ]
}

#[test]
fn the_worker_works_in_a_library_whose_git_is_a_file_is_missing_or_is_a_folder() {
    for shape in ["linked worktree", "no .git", "plain"] {
        let run = start();
        let root = match shape {
            "linked worktree" => linked_worktree(&run),
            "no .git" => {
                let root = library(&run, None);
                fs::remove_dir_all(root.join(".git")).unwrap();
                root
            }
            _ => library(&run, None),
        };
        for (answer, call) in the_four_calls(&run, &root).iter().zip([
            "append_card",
            "study_plan_toggle",
            "study_plan_status",
            "study_today",
        ]) {
            assert!(answer.is_ok(), "{shape}: {call}: {answer:?}");
        }
        assert_eq!(argv(&run).len(), 4, "{shape}: {:?}", argv(&run));
    }
}

#[test]
fn a_git_folder_that_is_a_link_out_of_the_library_is_invalid_path_for_each_call() {
    let run = start();
    let root = library(&run, None);
    let outside = run.scratch.dir.path().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    make_repository(&outside, Some(ME));
    fs::remove_dir_all(root.join(".git")).unwrap();
    symlink(&outside, root.join(".git")).unwrap();
    let before = common::tree_of(&outside);
    // The plan's status writes nothing and touches no git file, so it has no cause to refuse.
    for (answer, call) in the_four_calls(&run, &root).into_iter().zip([
        "append_card",
        "study_plan_toggle",
        "study_plan_status",
        "study_today",
    ]) {
        if call == "study_plan_status" {
            assert!(answer.is_ok(), "{answer:?}");
            continue;
        }
        let error = answer.unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str(), call),
            (ErrorKind::Invalid, "Invalid path", call)
        );
    }
    assert_eq!(argv(&run).len(), 1, "{:?}", argv(&run));
    assert_eq!(common::tree_of(&outside), before);
}

// --- what the worker prints ---------------------------------------------------------------------

#[test]
fn a_field_the_worker_leaves_out_or_prints_as_null_or_of_another_type_is_not_a_bad_answer() {
    let run = start();
    let root = library(&run, None);
    let answer = |command: &str, value: Value| {
        fs::write(
            run.scratch.root.join(format!("answer-{command}")),
            value.to_string(),
        )
        .unwrap();
    };
    // A class row the worker could not read leaves out what it could not work out; a topic's
    // heading comes from the class's own concept file, whatever that holds.
    answer(
        "study-today",
        json!({
            "courses": [
                {"course": "Bio", "digest_count": null, "due_ids": null, "deck_count": "3",
                 "mastered": 1.5, "mastery": "high", "exam_date": 5, "days_to_exam": "soon",
                 "plan": "none", "error": 7},
                {"course": "Chem"}
            ],
            "weak_topics": [
                {"course": "Bio", "label": 3, "digest": 4, "heading": 5, "wrong_rate": 0.5,
                 "wrong": 1, "correct": 1}
            ],
            "quiz_accuracy": {"this_week": {"correct": 1, "total": 2}, "last_week": {"correct": 0, "total": 0}},
            "next_exam": null
        }),
    );
    let today = study_today(
        &run.core,
        StudyTodayArgs {
            root: text(&root),
            now: None,
        },
    )
    .unwrap();
    assert_eq!(today.courses.len(), 2);
    let bio = &today.courses[0];
    assert_eq!(
        (
            bio.digest_count,
            bio.deck_count,
            bio.mastered,
            bio.due_ids.len()
        ),
        (0, 0, 0, 0)
    );
    assert!(bio.mastery.is_none() && bio.exam_date.is_none());
    assert!(bio.days_to_exam.is_none() && bio.plan.is_none() && bio.error.is_none());
    assert_eq!(today.courses[1].course, "Chem");
    assert_eq!(today.weak_topics.len(), 1);
    let weak = &today.weak_topics[0];
    assert!(weak.heading.is_none() && weak.label.is_none() && weak.digest.is_none());
    assert_eq!((weak.wrong, weak.correct), (1, 1));
    assert_eq!(today.quiz_accuracy.this_week.total, 2);
    assert_eq!(today.quiz_accuracy.last_week.total, 0);
    // A card: no page, no heading, no tags, or each of them of another type.
    for source in [
        json!({"digest": "digests/a.md"}),
        json!({"digest": "digests/a.md", "heading": null, "page": null}),
        json!({"digest": "digests/a.md", "heading": 4, "page": 7}),
    ] {
        answer(
            "append-card",
            json!({"id": "c1", "front": "f", "back": "b", "tags": null, "source": source}),
        );
        let added = append_card(&run.core, card(&root)).unwrap();
        assert_eq!(added.source.digest, "digests/a.md");
        assert!(added.source.heading.is_none() && added.source.page.is_none());
        assert!(added.tags.is_empty());
    }
    answer(
        "append-card",
        json!({"id": "c1", "front": "f", "back": "b", "source": {"digest": "digests/a.md", "page": "3-4"}}),
    );
    assert_eq!(
        append_card(&run.core, card(&root))
            .unwrap()
            .source
            .page
            .as_deref(),
        Some("3-4")
    );
}

// --- the folders that are the worker's classes -------------------------------------------------

#[test]
fn study_today_looks_only_at_the_folders_the_worker_lists_as_classes() {
    let run = start();
    let root = library(&run, None);
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("plan.md"), "- [ ] outside\n").unwrap();
    // Folders the worker passes over: hidden ones, the reserved names in any case, a name it
    // refuses, and a link to a folder. Each holds links that leave the library.
    for name in [
        ".hidden",
        "chat",
        "LOCAL",
        "Study",
        "Digests",
        "_arbor_cache",
        "back\\slash",
    ] {
        fs::create_dir_all(root.join(name).join("study")).unwrap();
        symlink(&outside, root.join(name).join("digests")).unwrap();
        symlink(
            outside.join("plan.md"),
            root.join(name).join("study/plan.md"),
        )
        .unwrap();
    }
    symlink(&outside, root.join("Linked")).unwrap();
    let today = StudyTodayArgs {
        root: text(&root),
        now: None,
    };
    assert!(
        study_today(&run.core, today.clone()).is_ok(),
        "{:?}",
        study_today(&run.core, today.clone())
    );
    // A class the worker lists is still looked at.
    fs::create_dir_all(root.join("Bio/study")).unwrap();
    symlink(outside.join("plan.md"), root.join("Bio/study/plan.md")).unwrap();
    let error = study_today(&run.core, today).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
}

// --- every file the worker touches ------------------------------------------------------------

const MACHINE: &str = "0b8b0f0a-1111-4222-8333-444455556666";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Call {
    Append,
    Toggle,
    Status,
    Today,
    Meta,
}

fn call_one(run: &Running, root: &Path, call: Call) -> Result<(), ApiError> {
    call_at(run, &text(root), call)
}

/// [`call_one`] with the library's path as the screen would send it.
fn call_at(run: &Running, root: &str, call: Call) -> Result<(), ApiError> {
    match call {
        Call::Append => append_card(&run.core, card_at(root)).map(drop),
        Call::Toggle => study_plan_toggle(&run.core, toggle_at(root)).map(drop),
        Call::Status => study_plan_status(
            &run.core,
            StudyPlanStatusArgs {
                root: root.to_string(),
                course: "Bio".into(),
            },
        )
        .map(drop),
        Call::Today => study_today(
            &run.core,
            StudyTodayArgs {
                root: root.to_string(),
                now: None,
            },
        )
        .map(drop),
        Call::Meta => set_course_meta(
            &run.core,
            SetCourseMetaArgs {
                root: root.to_string(),
                course: "Bio".into(),
                icon: Some("leaf".into()),
                color: None,
                exam_date: None,
                units: None,
            },
        )
        .map(drop),
    }
}

fn mine(rest: &str) -> String {
    format!(".arbor/users/{ME}/{rest}")
}

/// The locks the worker takes, where it keeps them, as (path, is a folder) pairs.
fn lock_paths(locks: &[&str], git_folder: bool, exclude: bool) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    let folder = if git_folder {
        ".git/arbor-locks"
    } else {
        ".arbor/locks"
    };
    if git_folder && exclude {
        found.push((".git/info/exclude".to_string(), false));
    }
    found.push((folder.to_string(), true));
    for lock in locks {
        found.push((format!("{folder}/{lock}"), false));
    }
    if !git_folder {
        found.push((".gitignore".to_string(), false));
    }
    found
}

/// The member list the worker reads for a commit, the commit's lock, and the settings it reads
/// after it when a sync may follow.
fn commit_paths(git_folder: bool, syncs: bool) -> Vec<(String, bool)> {
    let mut found = vec![(".arbor/library.json".to_string(), false)];
    if git_folder {
        found.push((".git/arbor-locks".to_string(), true));
        found.push((".git/arbor-locks/git.lock".to_string(), false));
    }
    if syncs {
        found.push((".arbor/settings.json".to_string(), false));
    }
    found
}

/// What `study-plan status` reads.
fn plan_reads() -> Vec<(String, bool)> {
    vec![
        ("Bio/study".into(), true),
        ("Bio/study/plan.md".into(), false),
        (mine("Bio/plan_state"), true),
        (mine("Bio/plan_state/old.jsonl"), false),
    ]
}

/// What the commit of a class's progress looks at.
fn commit_reads() -> Vec<(String, bool)> {
    vec![
        (mine("Bio/progress.json"), false),
        ("Bio/study/progress.json".into(), false),
        (mine("Bio/history"), true),
        (mine("Bio/history/old.jsonl"), false),
    ]
}

fn machine_files() -> Vec<(String, bool)> {
    vec![
        (mine("local/machine.json"), false),
        (mine("local/.machine.json.lock"), false),
    ]
}

/// Every file `call` has the worker read or write in a library, each with whether it is a folder.
fn touched(call: Call, git_folder: bool) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    match call {
        Call::Status => found.extend(plan_reads()),
        Call::Append => {
            found.extend([
                ("Bio/digests/a.md".to_string(), false),
                ("Bio/study".to_string(), true),
                ("Bio/study/flashcards.json".to_string(), false),
                ("Bio/study/origins.json".to_string(), false),
            ]);
            found.extend(lock_paths(&["study-Bio.lock"], git_folder, false));
            found.extend(commit_paths(git_folder, true));
        }
        Call::Toggle => {
            found.extend(plan_reads());
            found.extend(machine_files());
            found.push((mine(&format!("Bio/plan_state/{MACHINE}.jsonl")), false));
            found.extend(commit_reads());
            found.extend(lock_paths(&["progress-Bio.lock"], git_folder, true));
            found.extend(commit_paths(git_folder, true));
        }
        Call::Meta => {
            found.push((".arbor/courses.json".to_string(), false));
            found.push((".arbor/.courses.json.tmp".to_string(), false));
            found.extend(commit_paths(git_folder, false));
        }
        Call::Today => {
            found.extend(commit_paths(git_folder, true));
            found.extend(plan_reads());
            found.extend(machine_files());
            found.extend(commit_reads());
            found.extend(lock_paths(
                &["progress-Bio.lock", "applied-Bio.json"],
                git_folder,
                true,
            ));
            found.extend([
                ("Bio/digests".to_string(), true),
                ("Bio/study/flashcards.json".to_string(), false),
                ("Bio/study/quiz.json".to_string(), false),
                ("Bio/study/concepts.json".to_string(), false),
                (".arbor/progress/Bio.flashcards.json".to_string(), false),
                (".arbor/progress/Bio.flashcards.json.bak".to_string(), false),
                (".arbor/progress/Bio.quiz.json".to_string(), false),
                (".arbor/progress/Bio.quiz.json.bak".to_string(), false),
                (".arbor/courses.json".to_string(), false),
                (".arbor/users".to_string(), true),
                (".arbor/users/other@x.org/Bio/history".to_string(), true),
                (
                    ".arbor/users/other@x.org/Bio/history/old.jsonl".to_string(),
                    false,
                ),
                (mine(&format!("Bio/history/{MACHINE}.jsonl")), false),
            ]);
        }
    }
    found
}

/// A library with everything `touched` names made as a real file or folder.
fn library_with_everything(run: &Running) -> PathBuf {
    let root = library(run, None);
    // Without a repository there is no address to find, which counts as `arbor@localhost`.
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": [
            {"email": "o@x.org", "role": "owner"},
            {"email": ME, "role": "editor"},
            {"email": "arbor@localhost", "role": "editor"},
        ]})
        .to_string(),
    );
    put(
        &root,
        &mine("local/machine.json"),
        &format!(r#"{{"machine_id":"{MACHINE}"}}"#),
    );
    for call in [Call::Append, Call::Toggle, Call::Today, Call::Meta] {
        for (path, folder) in touched(call, true) {
            if root.join(&path).exists() {
                continue;
            }
            if folder {
                fs::create_dir_all(root.join(&path)).unwrap();
            } else {
                put(&root, &path, "");
            }
        }
    }
    root
}

#[test]
fn a_machine_id_the_worker_would_not_take_is_no_path_and_the_worker_is_asked() {
    for id in [
        "a/b",
        "",
        "0B8B0F0A-1111-4222-8333-444455556666",
        "0b8b0f0a111142228333444455556666",
    ] {
        let run = start();
        let root = library(&run, None);
        put(
            &root,
            &mine("local/machine.json"),
            &json!({ "machine_id": id }).to_string(),
        );
        // Files that would have such an id for a name are not the worker's: a link there that leads
        // nowhere is nobody's business.
        if !id.is_empty() && !id.contains('/') {
            for folder in ["Bio/plan_state", "Bio/history"] {
                let at = root.join(mine(folder));
                fs::create_dir_all(&at).unwrap();
                symlink(
                    run.scratch.dir.path().join("missing"),
                    at.join(format!("{id}.jsonl")),
                )
                .unwrap();
            }
        }
        for (call, command) in [(Call::Toggle, "study-plan"), (Call::Today, "study-today")] {
            let answer = call_one(&run, &root, call);
            assert!(answer.is_ok(), "{id:?} {call:?}: {answer:?}");
            assert_eq!(calls_to(&run, command).len(), 1, "{id:?} {call:?}");
        }
    }
}

#[test]
fn the_worker_is_not_asked_when_any_file_it_touches_leads_out_of_the_library() {
    for call in [
        Call::Append,
        Call::Toggle,
        Call::Status,
        Call::Today,
        Call::Meta,
    ] {
        for git_folder in [true, false] {
            // Where there is no user's folder to name, what is named is the folders and files
            // of the library itself.
            let paths: Vec<(String, bool)> = touched(call, git_folder)
                .into_iter()
                .filter(|(path, _)| git_folder || !path.starts_with(".arbor/users"))
                .collect();
            {
                let run = start();
                let root = library_with_everything(&run);
                if !git_folder {
                    fs::remove_dir_all(root.join(".git")).unwrap();
                }
                if git_folder || call != Call::Status {
                    let answer = call_one(&run, &root, call);
                    assert!(answer.is_ok(), "{call:?} (git: {git_folder}): {answer:?}");
                }
            }
            for (path, folder) in paths {
                let run = start();
                let root = library_with_everything(&run);
                if !git_folder {
                    fs::remove_dir_all(root.join(".git")).unwrap();
                }
                let outside = run.scratch.dir.path().join("outside");
                fs::create_dir_all(&outside).unwrap();
                fs::write(outside.join("victim"), "x\n").unwrap();
                let place = root.join(&path);
                match fs::symlink_metadata(&place) {
                    Ok(found) if found.is_dir() => fs::remove_dir_all(&place).unwrap(),
                    Ok(_) => fs::remove_file(&place).unwrap(),
                    Err(_) => fs::create_dir_all(place.parent().unwrap()).unwrap(),
                }
                symlink(
                    if folder {
                        outside.clone()
                    } else {
                        outside.join("victim")
                    },
                    &place,
                )
                .unwrap();
                let before = common::tree_of(&outside);
                let which = format!("{call:?} (git: {git_folder}) with a link at {path}");
                let error = call_one(&run, &root, call).expect_err(&which);
                assert_eq!(
                    (error.kind, error.message.as_str()),
                    (ErrorKind::Invalid, "Invalid path"),
                    "{which}"
                );
                assert!(argv(&run).is_empty(), "{which}");
                assert_eq!(common::tree_of(&outside), before, "{which}");
            }
        }
    }
}

/// The files of [`touched`] that the worker writes, which it makes where it finds nothing.
fn written(call: Call, git_folder: bool) -> Vec<String> {
    let mut explicit = vec![
        mine("local/machine.json"),
        mine("local/.machine.json.lock"),
        ".gitignore".to_string(),
        ".git/info/exclude".to_string(),
    ];
    match call {
        Call::Append => explicit.extend([
            "Bio/study/flashcards.json".to_string(),
            "Bio/study/origins.json".to_string(),
        ]),
        Call::Toggle => explicit.push(mine(&format!("Bio/plan_state/{MACHINE}.jsonl"))),
        Call::Today => explicit.extend([
            mine("Bio/progress.json"),
            mine(&format!("Bio/history/{MACHINE}.jsonl")),
            ".arbor/progress/Bio.flashcards.json.bak".to_string(),
            ".arbor/progress/Bio.quiz.json.bak".to_string(),
        ]),
        Call::Meta => explicit.extend([
            ".arbor/courses.json".to_string(),
            ".arbor/.courses.json.tmp".to_string(),
        ]),
        Call::Status => {}
    }
    touched(call, git_folder)
        .into_iter()
        .filter(|(path, folder)| {
            !folder
                && (explicit.contains(path)
                    || path.starts_with(".git/arbor-locks/")
                    || path.starts_with(".arbor/locks/"))
        })
        .map(|(path, _)| path)
        .collect()
}

#[test]
fn a_library_that_syncs_after_a_commit_has_the_files_of_the_sync_checked_too() {
    let reads = [".arbor/sync.json", ".git/arbor-locks/jobs-running"];
    let writes = [
        ".arbor/sync-conflict.json".to_string(),
        mine("local/sync.json"),
        ".gitignore".to_string(),
        ".git/info/exclude".to_string(),
        ".git/arbor-locks/sync-owed".to_string(),
    ];
    let paths = reads
        .iter()
        .map(|path| (path.to_string(), "victim"))
        .chain(writes.into_iter().map(|path| (path, "missing")));
    for (path, target) in paths {
        for syncs in [true, false] {
            for call in [Call::Append, Call::Toggle, Call::Today, Call::Meta] {
                // The exclude file is also where the machine id's folder is written down.
                if path == ".git/info/exclude" && matches!(call, Call::Toggle | Call::Today) {
                    continue;
                }
                let run = start();
                let root = library(&run, None);
                put(
                    &root,
                    ".arbor/settings.json",
                    &json!({ "sync_after_commit": syncs }).to_string(),
                );
                let outside = run.scratch.dir.path().join("outside");
                fs::create_dir_all(&outside).unwrap();
                fs::write(outside.join("victim"), "x\n").unwrap();
                let place = root.join(&path);
                fs::create_dir_all(place.parent().unwrap()).unwrap();
                let _ = fs::remove_file(&place);
                symlink(outside.join(target), &place).unwrap();
                let answer = call_one(&run, &root, call);
                let which = format!("{call:?} (syncs: {syncs}) with a link at {path}");
                if syncs && call != Call::Meta {
                    let error = answer.expect_err(&which);
                    assert_eq!(
                        (error.kind, error.message.as_str()),
                        (ErrorKind::Invalid, "Invalid path"),
                        "{which}"
                    );
                    assert!(argv(&run).is_empty(), "{which}");
                } else {
                    // The worker doesn't look there, so the library is not refused.
                    assert!(answer.is_ok(), "{which}: {answer:?}");
                }
            }
        }
    }
}

#[test]
fn settings_only_python_reads_as_json_count_as_asking_for_a_sync() {
    let run = start();
    let root = library(&run, None);
    put(
        &root,
        ".arbor/settings.json",
        r#"{"sync_after_commit": true, "note": NaN}"#,
    );
    let outside = run.scratch.dir.path().join("outside.json");
    fs::write(&outside, "{}").unwrap();
    symlink(&outside, root.join(".arbor/sync.json")).unwrap();
    let error = append_card(&run.core, card(&root)).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert!(argv(&run).is_empty());
}

/// The path of `root` with `extra` more slashes and a lone dot in it: the same folder.
fn padded(root: &Path, extra: usize) -> String {
    format!("{}/./{}", "/".repeat(extra), text(root))
}

#[test]
fn a_library_path_with_extra_slashes_is_checked_and_passed_on_without_them() {
    for call in [
        Call::Append,
        Call::Toggle,
        Call::Status,
        Call::Today,
        Call::Meta,
    ] {
        let run = start();
        let root = library(&run, None);
        call_at(&run, &padded(&root, 3), call).unwrap();
        let sent = argv(&run);
        assert_eq!(sent.len(), 1, "{call:?}");
        let at = sent[0].iter().position(|arg| arg == "--root").unwrap();
        assert_eq!(sent[0][at + 1], text(&root), "{call:?}");
    }
}

#[test]
fn a_library_path_too_long_for_the_system_only_by_its_slashes_hides_no_link() {
    for call in [Call::Append, Call::Toggle, Call::Today, Call::Meta] {
        let run = start();
        let root = library(&run, None);
        let outside = run.scratch.dir.path().join("outside-git");
        fs::rename(root.join(".git"), &outside).unwrap();
        symlink(&outside, root.join(".git")).unwrap();
        let before = common::tree_of(&outside);
        // The folder itself can still be looked up at 1000 bytes; a file in it no longer can.
        let wide = padded(&root, 1000 - text(&root).len() - 3);
        assert_eq!(wide.len(), 1000);
        let error = call_at(&run, &wide, call).expect_err(&format!("{call:?}"));
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{call:?}"
        );
        assert!(argv(&run).is_empty(), "{call:?}");
        assert_eq!(common::tree_of(&outside), before, "{call:?}");
    }
}

#[test]
fn a_link_to_nothing_where_the_worker_writes_is_invalid_path_too() {
    for call in [Call::Append, Call::Toggle, Call::Today, Call::Meta] {
        for git_folder in [true, false] {
            for path in written(call, git_folder)
                .into_iter()
                .filter(|path| git_folder || !path.starts_with(".arbor/users"))
            {
                let run = start();
                let root = library_with_everything(&run);
                if !git_folder {
                    fs::remove_dir_all(root.join(".git")).unwrap();
                }
                let outside = run.scratch.dir.path().join("outside");
                fs::create_dir_all(&outside).unwrap();
                let place = root.join(&path);
                if place.symlink_metadata().is_ok() {
                    fs::remove_file(&place).unwrap();
                } else {
                    fs::create_dir_all(place.parent().unwrap()).unwrap();
                }
                symlink(outside.join("missing"), &place).unwrap();
                let which = format!("{call:?} (git: {git_folder}) with a dangling link at {path}");
                let error = call_one(&run, &root, call).expect_err(&which);
                assert_eq!(
                    (error.kind, error.message.as_str()),
                    (ErrorKind::Invalid, "Invalid path"),
                    "{which}"
                );
                assert!(argv(&run).is_empty(), "{which}");
                assert!(!outside.join("missing").exists(), "{which}");
            }
        }
    }
}

#[test]
fn study_today_in_a_library_with_no_class_still_checks_what_it_writes_for_the_whole_library() {
    let run = start();
    let root = library(&run, None);
    fs::remove_dir_all(root.join("Bio")).unwrap();
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("victim"), "x\n").unwrap();
    fs::create_dir_all(root.join(".git/info")).unwrap();
    symlink(outside.join("victim"), root.join(".git/info/exclude")).unwrap();
    let error = call_one(&run, &root, Call::Today).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert!(argv(&run).is_empty());
}

#[test]
fn a_write_replaces_the_file_and_does_not_change_one_that_is_linked_to_it() {
    let run = start();
    let root = library(&run, None);
    let mut data = ProgressFile::default();
    data.entries.insert(
        "c1".into(),
        ProgressEntry::Counts(Counts {
            seen: 1,
            correct: 1,
            wrong: 0,
            extra: Default::default(),
        }),
    );
    write_flashcard_progress(&run.core, flash_args(&root, data.clone())).unwrap();
    let file = progress_path(&root, "flashcards");
    let linked = root.join("hard-link.json");
    fs::hard_link(&file, &linked).unwrap();
    data.entries.clear();
    write_flashcard_progress(&run.core, flash_args(&root, data)).unwrap();
    // The write made a new file and moved it into place: the other name still has the old bytes.
    assert!(fs::read_to_string(&linked).unwrap().contains("c1"));
    assert!(!fs::read_to_string(&file).unwrap().contains("c1"));
}
