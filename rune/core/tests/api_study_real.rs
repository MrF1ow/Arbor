//! The study and courses groups of the api against the real Python worker, under a scratch `HOME`
//! with stand-ins for the provider CLIs, on a library of the scratch folder (a git repository
//! whose own config names the user). None of these commands starts a provider CLI, which the
//! stand-ins would show (but for the sign-in check Core itself makes when it starts).

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::api::study::*;
use arbor_core::python::PythonBridge;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{Core, ErrorKind, MemorySecretStore};
use common::real::{Home, Library, COURSE};
use common::{assert_library_is_scratch, test_config};
use core_support::{Events, FakeWatch};

const ME: &str = "me@x.org";

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

fn core_of(home: &Home) -> Arc<Core> {
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home.home).without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts")
}

fn world() -> (Home, Library, Arc<Core>) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    git(&library.root, &["config", "user.email", ME]);
    git(&library.root, &["config", "user.name", "T"]);
    // A deck the worker can add to: the scratch library's own cards carry no text.
    fs::write(
        library.root.join("course/study/flashcards.json"),
        r#"{"schema_version":1,"course":"course","cards":[{"id":"c1","front":"f","back":"b","tags":[],"source":{"digest":"digests/x.md","heading":"H"}}]}"#,
    )
    .unwrap();
    let core = core_of(&home);
    (home, library, core)
}

fn card(library: &Library, front: &str) -> AppendCardArgs {
    card_at(&library.root, front)
}

fn card_at(root: &Path, front: &str) -> AppendCardArgs {
    AppendCardArgs {
        root: root.display().to_string(),
        course: COURSE.into(),
        front: front.into(),
        back: "the back".into(),
        digest: "digests/x.md".into(),
        heading: Some("H".into()),
        page: None,
    }
}

#[test]
fn a_card_is_added_and_the_plan_and_today_follow_through_the_real_worker() {
    let (home, library, core) = world();
    let added = append_card(&core, card(&library, "the front")).unwrap();
    assert_eq!(added.front, "the front");
    assert_eq!(added.source.digest, "digests/x.md");
    assert_eq!(added.source.heading.as_deref(), Some("H"));
    let deck = fs::read_to_string(library.root.join("course/study/flashcards.json")).unwrap();
    assert!(deck.contains(&added.id) && deck.contains("the front"));
    // The same card again is refused with the worker's text.
    let error = append_card(&core, card(&library, "the front")).unwrap_err();
    assert!(
        error.message.ends_with("flashcard already exists"),
        "{error}"
    );

    fs::write(
        library.root.join("course/study/plan.md"),
        "# Plan\n\n- [ ] Read the lecture\n- [ ] Make cards\n",
    )
    .unwrap();
    let status = study_plan_status(
        &core,
        StudyPlanStatusArgs {
            root: library.root(),
            course: COURSE.into(),
        },
    )
    .unwrap();
    assert_eq!((status.done, status.total), (0, 2));
    let toggled = study_plan_toggle(
        &core,
        StudyPlanToggleArgs {
            root: library.root(),
            course: COURSE.into(),
            task: status.tasks[0].id.clone(),
            done: true,
        },
    )
    .unwrap();
    assert_eq!((toggled.done, toggled.total), (1, 2));
    assert!(toggled.tasks[0].done && !toggled.tasks[1].done);
    let state = library
        .root
        .join(format!(".arbor/users/{ME}/{COURSE}/plan_state"));
    assert_eq!(fs::read_dir(state).unwrap().count(), 1);

    let today = study_today(
        &core,
        StudyTodayArgs {
            root: library.root(),
            now: Some("2030-01-02T03:04:05Z".into()),
        },
    )
    .unwrap();
    assert_eq!(today.courses.len(), 1);
    let row = &today.courses[0];
    assert_eq!((row.course.as_str(), row.deck_count), (COURSE, 2));
    assert_eq!(row.plan, Some(PlanProgress { done: 1, total: 2 }));
    // Without `now`, Core's clock (fixed in the test) is the one the worker works at.
    let again = study_today(
        &core,
        StudyTodayArgs {
            root: library.root(),
            now: None,
        },
    )
    .unwrap();
    assert_eq!(again.courses[0].deck_count, 2);
    // Core's own sign-in check asks the stand-in `codex` at its start; nothing else is asked.
    assert!(
        home.cli_calls()
            .iter()
            .all(|call| call.starts_with("codex login status")),
        "{:?}",
        home.cli_calls()
    );
}

#[test]
fn a_text_that_starts_with_a_dash_gets_the_answer_v063_gave_from_the_workers_parser() {
    let (_home, library, core) = world();
    // Python's `argparse` takes `-1 is ...` (it holds a space) as a value, and `-x` as an option.
    let ok = append_card(&core, card(&library, "- a dash and words")).unwrap();
    assert_eq!(ok.front, "- a dash and words");
    let error = append_card(&core, card(&library, "-x")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error
            .message
            .contains("argument --front: expected one argument"),
        "{error}"
    );
}

#[test]
fn a_viewer_is_refused_before_the_worker_and_the_deck_stays_as_it_was() {
    let (_home, library, core) = world();
    fs::create_dir_all(library.root.join(".arbor")).unwrap();
    fs::write(
        library.root.join(".arbor/library.json"),
        r#"{"name":"S","created_by":"o@x.org","members":[{"email":"o@x.org","role":"owner"},{"email":"me@x.org","role":"viewer"}]}"#,
    )
    .unwrap();
    let before = fs::read_to_string(library.root.join("course/study/flashcards.json")).unwrap();
    let error = append_card(&core, card(&library, "the front")).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, VIEWER_WRITE_DENIED)
    );
    assert_eq!(
        fs::read_to_string(library.root.join("course/study/flashcards.json")).unwrap(),
        before
    );
    assert!(!library.root.join("course/study/origins.json").exists());
    let error = set_course_meta(
        &core,
        SetCourseMetaArgs {
            root: library.root(),
            course: COURSE.into(),
            icon: Some("leaf".into()),
            color: None,
            exam_date: None,
            units: None,
        },
    )
    .unwrap_err();
    assert_eq!(error.message, VIEWER_WRITE_DENIED);
    assert!(!library.root.join(".arbor/courses.json").exists());
}

#[test]
fn a_class_is_set_through_the_real_worker_and_read_back() {
    let (_home, library, core) = world();
    let set = set_course_meta(
        &core,
        SetCourseMetaArgs {
            root: library.root(),
            course: COURSE.into(),
            icon: Some("leaf".into()),
            color: Some("green".into()),
            exam_date: Some("2027-01-15".into()),
            units: None,
        },
    )
    .unwrap();
    assert_eq!(set[COURSE].icon.as_deref(), Some("leaf"));
    let read = read_course_meta(
        &core,
        ReadCourseMetaArgs {
            root: library.root(),
        },
    )
    .unwrap();
    assert_eq!(read, set);
    assert_eq!(read[COURSE].exam_date.as_deref(), Some("2027-01-15"));
    // A value the worker refuses gives its text.
    let error = set_course_meta(
        &core,
        SetCourseMetaArgs {
            root: library.root(),
            course: COURSE.into(),
            icon: Some("Not A Token".into()),
            color: None,
            exam_date: Some("2027-01-15".into()),
            units: None,
        },
    )
    .unwrap_err();
    assert!(error.message.ends_with("Invalid icon"), "{error}");
}

#[test]
fn a_linked_worktree_is_worked_in_through_the_real_worker() {
    let home = Home::new();
    let main = home.scratch.dir.path().join("main-repository");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["config", "user.email", ME]);
    git(&main, &["config", "user.name", "T"]);
    git(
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
    let root = home.scratch.dir.path().join("linked");
    git(
        &main,
        &["worktree", "add", "-q", "--detach", root.to_str().unwrap()],
    );
    assert!(root.join(".git").is_file());
    assert_library_is_scratch(&home.scratch, &root);
    fs::create_dir_all(root.join("course/digests")).unwrap();
    fs::create_dir_all(root.join("course/study")).unwrap();
    fs::write(root.join("course/digests/x.md"), "# Lecture\n").unwrap();
    fs::write(
        root.join("course/study/plan.md"),
        "# Plan\n\n- [ ] Read the lecture\n",
    )
    .unwrap();
    let core = core_of(&home);
    let at = root.display().to_string();
    let added = append_card(&core, card_at(&root, "the front")).unwrap();
    assert_eq!(added.front, "the front");
    let status = study_plan_status(
        &core,
        StudyPlanStatusArgs {
            root: at.clone(),
            course: COURSE.into(),
        },
    )
    .unwrap();
    assert_eq!((status.done, status.total), (0, 1));
    let toggled = study_plan_toggle(
        &core,
        StudyPlanToggleArgs {
            root: at.clone(),
            course: COURSE.into(),
            task: status.tasks[0].id.clone(),
            done: true,
        },
    )
    .unwrap();
    assert_eq!((toggled.done, toggled.total), (1, 1));
    let today = study_today(
        &core,
        StudyTodayArgs {
            root: at.clone(),
            now: Some("2030-01-02T03:04:05Z".into()),
        },
    )
    .unwrap();
    assert_eq!(today.courses[0].deck_count, 1);
    // The locks went where the worker puts them when `.git` is no folder.
    assert!(root.join(".arbor/locks").is_dir());
    assert!(!root.join(".git").is_dir());
}

#[test]
fn a_class_the_worker_cannot_read_is_a_row_with_its_error_next_to_a_good_one() {
    let (_home, library, core) = world();
    // One class whose progress file is broken, one whose plan is not text and whose deck is not
    // JSON: the worker reads neither, and still answers for all three.
    fs::create_dir_all(library.root.join("Bad/digests")).unwrap();
    fs::write(library.root.join("Bad/digests/a.md"), "# A\n").unwrap();
    fs::create_dir_all(library.root.join(format!(".arbor/users/{ME}/Bad"))).unwrap();
    fs::write(
        library
            .root
            .join(format!(".arbor/users/{ME}/Bad/progress.json")),
        "{",
    )
    .unwrap();
    fs::create_dir_all(library.root.join("Odd/study")).unwrap();
    fs::write(library.root.join("Odd/study/plan.md"), [0xff, 0xfe, 0x00]).unwrap();
    fs::write(library.root.join("Odd/study/flashcards.json"), "{not json").unwrap();
    let today = study_today(
        &core,
        StudyTodayArgs {
            root: library.root(),
            now: Some("2030-01-02T03:04:05Z".into()),
        },
    )
    .unwrap();
    let rows: Vec<(&str, bool, u64)> = today
        .courses
        .iter()
        .map(|row| (row.course.as_str(), row.error.is_some(), row.deck_count))
        .collect();
    assert_eq!(
        rows,
        [("Bad", true, 0), (COURSE, false, 1), ("Odd", false, 0)]
    );
    let bad = &today.courses[0];
    assert_eq!((bad.digest_count, bad.mastered), (1, 0));
    assert!(bad.due_ids.is_empty() && bad.mastery.is_none() && bad.plan.is_none());
    assert!(bad.error.as_deref().unwrap().contains("progress file"));
    assert!(today.courses[2].plan.is_none());
}

#[test]
fn a_class_whose_name_is_too_long_for_a_lock_is_a_row_with_its_error_next_to_a_good_one() {
    let (_home, library, core) = world();
    // A folder may have this name, but not the lock file named after it.
    let long = "a".repeat(245);
    fs::create_dir_all(library.root.join(&long).join("digests")).unwrap();
    fs::write(library.root.join(&long).join("digests/a.md"), "# A\n").unwrap();
    // The first call makes the folder of the locks: only then is the lock's name looked up.
    for _ in 0..2 {
        let today = study_today(
            &core,
            StudyTodayArgs {
                root: library.root(),
                now: Some("2030-01-02T03:04:05Z".into()),
            },
        )
        .unwrap();
        let rows: Vec<(&str, bool)> = today
            .courses
            .iter()
            .map(|row| (row.course.as_str(), row.error.is_some()))
            .collect();
        assert_eq!(rows, [(long.as_str(), true), (COURSE, false)]);
    }
}

#[test]
fn a_class_is_set_next_to_one_with_an_odd_entry_and_both_read_as_they_can() {
    let (_home, library, core) = world();
    fs::create_dir_all(library.root.join(".arbor")).unwrap();
    fs::write(
        library.root.join(".arbor/courses.json"),
        r#"{"version":1,"courses":{"Chem":{"icon":5,"color":"red"}}}"#,
    )
    .unwrap();
    let set = set_course_meta(
        &core,
        SetCourseMetaArgs {
            root: library.root(),
            course: COURSE.into(),
            icon: Some("leaf".into()),
            color: None,
            exam_date: None,
            units: None,
        },
    )
    .unwrap();
    assert_eq!(set[COURSE].icon.as_deref(), Some("leaf"));
    assert_eq!(
        (set["Chem"].icon.as_deref(), set["Chem"].color.as_deref()),
        (None, Some("red"))
    );
    // The odd entry is still in the file as it was.
    let file = fs::read_to_string(library.root.join(".arbor/courses.json")).unwrap();
    let file: serde_json::Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["courses"]["Chem"]["icon"], 5);
}
