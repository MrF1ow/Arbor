//! The function table against lists written out here as data, and not read from the table: every
//! function the api has, by group; the lookups and stops that answer while Arbor quits; and which
//! thread each function runs on, with the reason for it.
//!
//! Then the table in use: each function called after the quit began is refused or answers as the
//! list says, a grade is queued while the quit goes on, and with the pool full the calls that must
//! never wait for it still answer.

mod api_support;
mod common;
mod core_support;

use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api_support::{every_function, put, text};
use arbor_core::api;
use arbor_core::api::dictation::*;
use arbor_core::api::jobs::*;
use arbor_core::api::study::*;
use arbor_core::calls::Thread;
use arbor_core::process::StartStage;
use arbor_core::{ErrorKind, How};
use common::dictation::{parts, FakeMain, ManualTimers, Standin};
use common::source::{code_only, workspace_sources};
use common::{assert_library_is_scratch, Scratch};
use core_support::{make_repository, Setup, NOTHING, WAIT};

const QUITTING: &str = "Arbor is quitting.";

/// The functions that stay, by group, as the list of the api names them.
const BY_GROUP: [(&str, &[&str]); 12] = [
    (
        "library",
        &[
            "open_folder",
            "init_knowledge_repo",
            "init_arbor_db",
            "start_folder_watch",
            "list_courses",
            "create_course",
            "library_show",
            "get_knowledge_settings",
            "save_knowledge_settings",
        ],
    ),
    (
        "courses",
        &[
            "import_sources",
            "classify_import",
            "replace_lecture",
            "split_source",
            "keep_progress",
            "apply_auto_names",
            "rename_lecture",
            "read_course_meta",
            "set_course_meta",
        ],
    ),
    (
        "digests",
        &[
            "list_digests",
            "read_markdown",
            "read_study_json",
            "study_artifact_stale",
            "read_reading_state",
            "write_reading_state",
        ],
    ),
    (
        "study",
        &[
            "read_flashcard_progress",
            "write_flashcard_progress",
            "read_quiz_progress",
            "write_quiz_progress",
            "append_card",
            "study_progress",
            "study_today",
            "study_plan",
            "study_plan_toggle",
            "study_plan_status",
            "flush_grades",
        ],
    ),
    (
        "jobs",
        &[
            "plan_update",
            "start_update",
            "start_study_job",
            "cancel_job",
            "cancel_all_jobs",
            "list_jobs",
            "get_job_events",
        ],
    ),
    (
        "chat",
        &[
            "start_chat",
            "list_chat_threads",
            "create_chat_thread",
            "read_chat_thread",
            "append_chat_thread_lines",
            "rename_chat_thread",
            "set_chat_thread_mode",
            "delete_chat_thread",
            "delete_all_chat_threads",
        ],
    ),
    (
        "sync",
        &[
            "sync_show",
            "sync_set_remote",
            "sync_set_shared",
            "sync_now",
            "sync_states",
            "sync_resolve",
            "sync_continue",
            "sync_abort",
            "read_sync_conflict",
            "create_shared_library",
            "join_library",
            "library_set_members",
            "library_set_provider",
        ],
    ),
    (
        "settings",
        &[
            "get_settings",
            "save_settings",
            "set_provider_secret",
            "clear_provider_secret",
            "provider_secret_status",
        ],
    ),
    ("search", &["search_knowledge", "reindex_knowledge"]),
    (
        "providers",
        &[
            "check_auth",
            "read_provider_usage",
            "list_models",
            "list_providers",
            "usage_summary",
        ],
    ),
    (
        "dictation",
        &[
            "start_dictation",
            "stop_dictation",
            "cancel_dictation",
            "open_privacy_settings",
        ],
    ),
    ("export", &["anki"]),
];

/// The lookups that answer while Arbor quits.
const LOOKUPS: [&str; 28] = [
    "list_courses",
    "library_show",
    "get_knowledge_settings",
    "read_course_meta",
    "list_digests",
    "read_markdown",
    "read_study_json",
    "study_artifact_stale",
    "read_reading_state",
    "read_flashcard_progress",
    "read_quiz_progress",
    "study_today",
    "study_plan_status",
    "study_progress",
    "list_jobs",
    "get_job_events",
    "list_chat_threads",
    "read_chat_thread",
    "sync_show",
    "sync_states",
    "read_sync_conflict",
    "get_settings",
    "provider_secret_status",
    "search_knowledge",
    "read_provider_usage",
    "list_providers",
    "usage_summary",
    "check_auth",
];

/// The stops that answer while Arbor quits.
const STOPS: [&str; 5] = [
    "cancel_job",
    "cancel_all_jobs",
    "stop_dictation",
    "cancel_dictation",
    "flush_grades",
];

fn answers_while_quitting(name: &str) -> bool {
    LOOKUPS.contains(&name) || STOPS.contains(&name)
}

/// Why a function is on a thread of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// A call that must never wait for the pool: the two cancels, the flush and the dictation calls.
    Always,
    /// It runs `git` over the network.
    Network,
    /// It starts a child process (the worker, `git`, the file manager), or has a deadline of 20 s
    /// or more.
    Child,
    /// It waits for the person at the Keychain, which no deadline bounds.
    Keychain,
}

/// The functions on a thread of their own, with the reason; every other function is on the pool.
const OWN: [(&str, Why); 62] = [
    ("open_folder", Why::Child),
    ("init_knowledge_repo", Why::Child),
    ("library_show", Why::Child),
    ("import_sources", Why::Child),
    ("classify_import", Why::Child),
    ("replace_lecture", Why::Child),
    ("split_source", Why::Child),
    ("keep_progress", Why::Child),
    ("apply_auto_names", Why::Child),
    ("rename_lecture", Why::Child),
    ("set_course_meta", Why::Child),
    ("read_reading_state", Why::Child),
    ("write_reading_state", Why::Child),
    ("read_flashcard_progress", Why::Child),
    ("write_flashcard_progress", Why::Child),
    ("read_quiz_progress", Why::Child),
    ("write_quiz_progress", Why::Child),
    ("append_card", Why::Child),
    ("study_progress", Why::Child),
    ("study_today", Why::Child),
    ("study_plan", Why::Child),
    ("study_plan_toggle", Why::Child),
    ("study_plan_status", Why::Child),
    ("flush_grades", Why::Always),
    ("plan_update", Why::Child),
    ("start_update", Why::Child),
    ("start_study_job", Why::Child),
    ("cancel_job", Why::Always),
    ("cancel_all_jobs", Why::Always),
    ("start_chat", Why::Child),
    ("list_chat_threads", Why::Child),
    ("create_chat_thread", Why::Child),
    ("read_chat_thread", Why::Child),
    ("append_chat_thread_lines", Why::Child),
    ("rename_chat_thread", Why::Child),
    ("set_chat_thread_mode", Why::Child),
    ("delete_chat_thread", Why::Child),
    ("delete_all_chat_threads", Why::Child),
    ("sync_show", Why::Child),
    ("sync_set_remote", Why::Child),
    ("sync_set_shared", Why::Child),
    ("sync_now", Why::Network),
    ("sync_resolve", Why::Child),
    ("sync_continue", Why::Child),
    ("sync_abort", Why::Child),
    ("create_shared_library", Why::Network),
    ("join_library", Why::Network),
    ("library_set_members", Why::Child),
    ("library_set_provider", Why::Child),
    ("set_provider_secret", Why::Keychain),
    ("clear_provider_secret", Why::Keychain),
    ("provider_secret_status", Why::Keychain),
    ("reindex_knowledge", Why::Child),
    ("check_auth", Why::Child),
    ("read_provider_usage", Why::Child),
    ("list_models", Why::Child),
    ("list_providers", Why::Child),
    ("usage_summary", Why::Child),
    ("start_dictation", Why::Always),
    ("stop_dictation", Why::Always),
    ("cancel_dictation", Why::Always),
    ("open_privacy_settings", Why::Always),
];

/// The functions that run a child by their rule, or are always on their own, are on a thread of
/// their own. The rest are short: they read or write a file or a database, and share the pool.
fn own_thread(name: &str) -> Option<Why> {
    OWN.iter()
        .find(|(own, _)| *own == name)
        .map(|(_, why)| *why)
}

fn names() -> Vec<(&'static str, &'static str)> {
    BY_GROUP
        .iter()
        .flat_map(|(group, names)| names.iter().map(move |name| (*group, *name)))
        .collect()
}

// --- the table as data --------------------------------------------------------------------------

#[test]
fn every_function_of_the_list_by_group_is_in_the_table_once_in_its_group_and_no_other_is() {
    let listed = names();
    assert_eq!(listed.len(), 81);
    let unique: BTreeSet<_> = listed.iter().map(|(_, name)| name).collect();
    assert_eq!(unique.len(), listed.len(), "a function is listed twice");
    for (group, name) in &listed {
        let rows: Vec<_> = api::FUNCTIONS
            .iter()
            .filter(|row| row.name == *name)
            .collect();
        assert_eq!(rows.len(), 1, "{name} is in the table {} times", rows.len());
        assert_eq!(rows[0].group, *group, "{name}");
    }
    assert_eq!(
        api::FUNCTIONS.len(),
        listed.len(),
        "a row for a function not listed"
    );
    // Every function the list names has a call in the tables that run over the api.
    let calls: BTreeSet<_> = every_function().iter().map(|call| call.name).collect();
    for (_, name) in &listed {
        assert!(calls.contains(name), "no call to {name} in the tables");
    }
}

#[test]
fn the_quit_list_is_the_lookups_and_stops_written_out_and_nothing_else() {
    let mut expected: Vec<&str> = LOOKUPS.iter().chain(&STOPS).copied().collect();
    assert_eq!(expected.len(), 33);
    expected.sort_unstable();
    let mut listed = api::ANSWERS_WHILE_QUITTING.to_vec();
    listed.sort_unstable();
    assert_eq!(listed, expected);
    for (_, name) in names() {
        let row = api::function(name).unwrap();
        assert_eq!(
            (
                row.answers_while_quitting,
                api::ANSWERS_WHILE_QUITTING.contains(&name)
            ),
            (answers_while_quitting(name), answers_while_quitting(name)),
            "{name}"
        );
    }
}

#[test]
fn a_function_is_on_its_own_thread_for_a_reason_of_the_rule_and_on_the_pool_for_none() {
    assert_eq!(OWN.len(), 62);
    let known: BTreeSet<_> = names().into_iter().map(|(_, name)| name).collect();
    for (name, _) in OWN {
        assert!(known.contains(name), "{name} is not a function");
    }
    let mut on_the_pool = Vec::new();
    for (_, name) in names() {
        let row = api::function(name).unwrap();
        let expected = if own_thread(name).is_some() {
            Thread::Own
        } else {
            on_the_pool.push(name);
            Thread::Pool
        };
        assert_eq!(row.thread, expected, "{name}");
        assert_eq!(row.how().thread, expected, "{name}");
    }
    // The calls that must never wait for the pool.
    for name in [
        "cancel_job",
        "cancel_all_jobs",
        "flush_grades",
        "start_dictation",
        "stop_dictation",
        "cancel_dictation",
        "open_privacy_settings",
    ] {
        assert_eq!(own_thread(name), Some(Why::Always), "{name}");
    }
    // `git` over the network.
    for name in ["sync_now", "join_library", "create_shared_library"] {
        assert_eq!(own_thread(name), Some(Why::Network), "{name}");
    }
    assert_eq!(on_the_pool.len(), 19, "{on_the_pool:?}");
}

/// The functions of the api's sources that take a Core, with the text of each body: the public ones
/// are the api, the others are helpers that a public one may go through.
fn api_bodies() -> Vec<(String, bool, String)> {
    let mut found = Vec::new();
    for (file, source) in workspace_sources() {
        if !file.starts_with("core/src/api/") {
            continue;
        }
        let code = code_only(&source);
        for (at, _) in code.match_indices("fn ") {
            let before = &code[..at];
            if before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            let rest = &code[at + 3..];
            let name = rest.split('(').next().unwrap().trim();
            let Some(open) = rest.find('{') else { continue };
            if !rest[..open].contains("core: &Core")
                || name.contains(|c: char| !c.is_alphanumeric() && c != '_')
            {
                continue;
            }
            let mut depth = 0_usize;
            let mut end = rest.len();
            for (i, c) in rest[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let public = before.trim_end().ends_with("pub");
            found.push((name.to_string(), public, rest[open..end].to_string()));
        }
    }
    found
}

/// The rows a body calls through, each as the name of its constant (`call(core, &NAME,`).
fn rows_called(body: &str) -> BTreeSet<String> {
    body.match_indices("call(core, &")
        .filter(|(at, _)| {
            !body[..*at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
        .map(|(at, found)| {
            body[at + found.len()..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

#[test]
fn each_function_calls_through_its_own_row_and_no_other() {
    let bodies = api_bodies();
    let mut checked = BTreeSet::new();
    for (name, public, body) in &bodies {
        if !public {
            continue;
        }
        // What the function calls through itself, and through the helpers of the api it names (the
        // three that go through one are `start_update`, `start_study_job` and `apply_auto_names`).
        let mut rows = rows_called(body);
        for (helper, helper_public, helper_body) in &bodies {
            if !helper_public && body.contains(&format!("{helper}(")) {
                rows.extend(rows_called(helper_body));
            }
        }
        let own: BTreeSet<String> = [name.to_uppercase()].into();
        assert_eq!(rows, own, "{name} calls through the rows {rows:?}");
        checked.insert(name.clone());
    }
    let every: BTreeSet<String> = names()
        .into_iter()
        .map(|(_, name)| name.to_string())
        .collect();
    assert_eq!(checked, every);
}

/// Where a Core keeps its grade queue, which is a file in the folders of its scratch.
fn queue_file_of(scratch: &Scratch, core: &arbor_core::Core) -> std::path::PathBuf {
    let path = core.pending_writes().path().to_path_buf();
    assert!(
        path.starts_with(&scratch.root),
        "the queue file is outside the scratch folder: {}",
        path.display()
    );
    path
}

/// A Core that has asked nothing yet, with a library that has a user, a sync conflict and a
/// worker that answers.
fn cold() -> core_support::Running {
    let (setup, root) = Setup::new().with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/2026-01-01.md", "# A lecture");
    put(&root, "Bio/study/flashcards.json", "{}");
    put(
        &root,
        ".arbor/sync-conflict.json",
        r#"{"strategy":"merge","upstream":"arbor/main","branch":"main","files":[]}"#,
    );
    setup
        .with_worker(
            r#"echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  *) echo '{}' ;;
esac"#,
        )
        .start()
}

#[test]
fn a_function_on_the_pool_starts_no_child_when_nothing_is_kept_yet() {
    let mut on_the_pool = 0;
    for (_, name) in names() {
        if own_thread(name).is_some() {
            continue;
        }
        on_the_pool += 1;
        let run = cold();
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        run.core.fleet().on_start(move |stage| {
            if stage == StartStage::Before {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        let lib_dir = run.library("lib");
        if name == "anki" {
            let study = lib_dir.join("Bio/study");
            std::fs::create_dir_all(&study).unwrap();
            std::fs::write(
                study.join("flashcards.json"),
                r#"{"cards":[{"id":"1","front":"Q","back":"A","tags":["t"]}]}"#,
            )
            .unwrap();
        }
        let root = text(&lib_dir);
        let every = every_function();
        let call = every.iter().find(|call| call.name == name).unwrap();
        let answer = (call.call)(&run.core, &root);
        assert_eq!(
            starts.load(Ordering::SeqCst),
            0,
            "{name} started a child ({answer:?}): it belongs on a thread of its own"
        );
        // Each one is seen to work, not only to refuse before it does anything.
        assert!(answer.is_ok(), "{name} did not answer: {answer:?}");
    }
    assert_eq!(on_the_pool, 19);
}

// --- the table in use ------------------------------------------------------------------------

/// A Core whose quit is held in its grace by a call that is at work, so the quit is going on and
/// no child has been ended yet.
struct Held {
    run: core_support::Running,
    root: String,
    release: Sender<()>,
    call: arbor_core::calls::Call<()>,
}

fn held_quit() -> Held {
    let (setup, root) = Setup::new().with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/2026-01-01.md", "# A lecture");
    put(&root, "Bio/study/flashcards.json", "{}");
    put(
        &root,
        ".arbor/sync-conflict.json",
        r#"{"strategy":"merge","upstream":"arbor/main","branch":"main","files":[]}"#,
    );
    let mut setup = setup.with_worker(
        r#"echo "$*" >> "$here/calls"
case "$1" in
  library-show) echo '{"present":false}' ;;
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  usage) cat > /dev/null; echo '{"checked_at":"t","windows":[]}' ;;
  list-models) echo '{"models":[]}' ;;
  list-providers) echo '[]' ;;
  study-progress) echo '{"due_ids":[],"count":0,"deck_count":0}' ;;
  study-today) echo '{"courses":[],"weak_topics":[],"quiz_accuracy":{"this_week":{"correct":0,"total":0},"last_week":{"correct":0,"total":0}},"next_exam":null}' ;;
  study-plan) echo '{"done":0,"total":0,"tasks":[]}' ;;
  sync) echo '{"remote":null,"shared":false,"sync_remote":null,"remote_note":null,"last_synced_at":null}' ;;
  course-meta) echo '{}' ;;
esac"#,
    );
    setup.quit_grace = Some(Duration::from_secs(3600));
    let run = setup.start();
    let root = text(&root);
    // What a sign-in answer and a usage answer are given from is kept before the quit.
    for call in every_function() {
        if ["check_auth", "read_provider_usage"].contains(&call.name) {
            (call.call)(&run.core, &root).unwrap();
        }
    }
    let (began, began_rx) = channel();
    let (release, released) = channel::<()>();
    let call = run.core.call("held", How::own(), move || {
        began.send(()).unwrap();
        let _ = released.recv();
        Ok(())
    });
    began_rx.recv_timeout(WAIT).unwrap();
    run.core.begin_quit();
    Held {
        run,
        root,
        release,
        call,
    }
}

impl Held {
    fn end(self) {
        self.release.send(()).unwrap();
        assert_eq!(self.call.wait(), Ok(()));
    }
}

#[test]
fn called_after_the_quit_began_a_function_answers_when_the_list_says_so_and_is_busy_arbor_is_quitting_when_not(
) {
    let held = held_quit();
    let every = every_function();
    for (_, name) in names() {
        let call = every
            .iter()
            .find(|call| call.name == name)
            .unwrap_or_else(|| panic!("no call to {name}"));
        let answer = (call.call)(&held.run.core, &held.root);
        if answers_while_quitting(name) {
            assert!(answer.is_ok(), "{name} did not answer: {answer:?}");
        } else {
            let refused = answer.expect_err(name);
            assert_eq!(
                (refused.kind, refused.message.as_str()),
                (ErrorKind::Busy, QUITTING),
                "{name}"
            );
        }
    }
    held.end();
}

#[test]
fn study_progress_answers_a_read_and_queues_a_grade_that_is_in_the_file_while_arbor_quits() {
    let held = held_quit();
    let args = |action: &str, id: Option<&str>| StudyProgressArgs {
        root: held.root.clone(),
        course: "Bio".into(),
        action: action.into(),
        id: id.map(str::to_string),
        result: id.map(|_| "mastered".to_string()),
        digest: None,
        heading: None,
        write_id: None,
    };
    let read = study_progress(&held.run.core, args("due", None)).unwrap();
    assert_ne!(read, StudyProgress::Queued);
    assert_eq!(
        study_progress(&held.run.core, args("grade", Some("card-1"))).unwrap(),
        StudyProgress::Queued
    );
    let file = fs::read_to_string(queue_file_of(&held.run.scratch, &held.run.core)).unwrap();
    assert!(file.contains("card-1"), "{file}");
    // A grade made now is not sent: the quit began.
    assert_eq!(held.run.core.pending_writes().snapshot().lanes.len(), 1);
    held.end();
}

/// How long a call that has a thread of its own may take to answer when the pool is full.
const ANSWER_IN: Duration = Duration::from_secs(10);

/// Runs `call` on a thread of its own and gives its answer, or fails the test when there is none
/// in [`ANSWER_IN`]: a call that waits for the pool has not answered.
fn answers_in_time<T: Send + 'static>(name: &str, call: impl FnOnce() -> T + Send + 'static) -> T {
    let (answer, answered) = channel();
    std::thread::spawn(move || {
        let _ = answer.send(call());
    });
    answered
        .recv_timeout(ANSWER_IN)
        .unwrap_or_else(|_| panic!("{name} waited for the pool"))
}

#[test]
fn with_the_pool_full_the_calls_that_are_always_on_their_own_answer_and_a_fifth_short_call_waits() {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let main = FakeMain::new();
    let (setup, root) = Setup::new().with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    make_repository(&root, Some("me@x.org"));
    let run = setup
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start();
    // Four calls on the pool, each held until the test lets it go, in the order they were made.
    let (began, began_rx) = channel::<usize>();
    let mut releases = Vec::new();
    let mut holders = Vec::new();
    for n in 0..4 {
        let (release, released) = channel::<()>();
        let began = began.clone();
        holders.push(run.core.call(&format!("holder {n}"), How::pool(), move || {
            began.send(n).unwrap();
            let _ = released.recv();
            Ok(n)
        }));
        releases.push(release);
    }
    let mut at_work: Vec<usize> = (0..4)
        .map(|_| began_rx.recv_timeout(WAIT).expect("a holder began"))
        .collect();
    at_work.sort_unstable();
    assert_eq!(at_work, [0, 1, 2, 3]);
    // Two more are made: neither begins while the four are held.
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut queued_releases = Vec::new();
    let queued: Vec<_> = (4..6)
        .map(|n| {
            let (order, began) = (order.clone(), began.clone());
            let (release, released) = channel::<()>();
            queued_releases.push(release);
            run.core.call(&format!("queued {n}"), How::pool(), move || {
                order.lock().unwrap().push(n);
                began.send(n).unwrap();
                let _ = released.recv();
                Ok(n)
            })
        })
        .collect();
    assert!(
        began_rx.recv_timeout(NOTHING).is_err(),
        "a fifth call began"
    );
    assert!(queued[0].wait_timeout(Duration::ZERO).is_none());
    // The calls that always have a thread of their own answer with the pool full. Each is made on
    // a thread of the test's, so that one that waits for the pool is a failure and not a hang.
    let core = run.core.clone();
    answers_in_time("cancel_all_jobs", move || cancel_all_jobs(&core)).unwrap();
    let core = run.core.clone();
    answers_in_time("cancel_job", move || {
        cancel_job(
            &core,
            CancelJobArgs {
                job_id: "job-1".into(),
            },
        )
    })
    .unwrap();
    let core = run.core.clone();
    let flushed = answers_in_time("flush_grades", move || flush_grades(&core, Duration::ZERO));
    assert_eq!(flushed, 0);
    let core = run.core.clone();
    answers_in_time("start_dictation", move || start_dictation(&core)).unwrap();
    let core = run.core.clone();
    answers_in_time("stop_dictation", move || stop_dictation(&core)).unwrap();
    let core = run.core.clone();
    answers_in_time("cancel_dictation", move || cancel_dictation(&core)).unwrap();
    let core = run.core.clone();
    let pane = answers_in_time("open_privacy_settings", move || {
        open_privacy_settings(
            &core,
            OpenPrivacySettingsArgs {
                pane: "no such pane".into(),
            },
        )
    })
    .unwrap_err();
    // Off macOS the answer comes before the pane is looked at.
    let refused = if cfg!(target_os = "macos") {
        ErrorKind::Invalid
    } else {
        ErrorKind::Io
    };
    assert_eq!(pane.kind, refused);
    // Still none of the queued two has begun.
    assert!(
        began_rx.recv_timeout(NOTHING).is_err(),
        "a fifth call began"
    );
    // One thread is free, and the call made first goes first.
    releases[0].send(()).unwrap();
    assert_eq!(began_rx.recv_timeout(WAIT).unwrap(), 4);
    assert!(
        began_rx.recv_timeout(NOTHING).is_err(),
        "a sixth call began"
    );
    releases[1].send(()).unwrap();
    assert_eq!(began_rx.recv_timeout(WAIT).unwrap(), 5);
    assert_eq!(*order.lock().unwrap(), [4, 5]);
    for release in releases[2..].iter().chain(&queued_releases) {
        release.send(()).unwrap();
    }
    for call in holders.into_iter().chain(queued) {
        call.wait().unwrap();
    }
}
