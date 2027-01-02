//! Tables over the whole api: one line for each function in the function table, one list of
//! awkward values for each kind (paths, numbers, dates, ids, text) run over every function that
//! takes one, and one list of links, run over every function that reads or writes below a library.
//!
//! A function of a later group is added by one line in `api_support` and, if it has a row in the
//! function table, in `EXPECTED` below; the test of the table fails for one that has neither.

mod api_support;
mod common;
mod core_support;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use api_support::*;
use arbor_core::api::{self, digests::*, library::*, providers::*, search::*, settings::*};
use arbor_core::calls::Thread;
use arbor_core::{ApiError, ErrorKind};
use common::api_values::{ABS, ABS_NUL, IDS, UP, UP_TO_OUTSIDE};
use common::awkward;
use common::library_in;
use common::source::{code_only, workspace_sources};
use common::standin::Fifo;
use core_support::{Running, Setup, WAIT};

/// A tree of files as text: each path with what it holds, or the target of a link.
fn tree(path: &Path) -> Vec<String> {
    fn walk(path: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let at = entry.path();
            let relative = at.strip_prefix(base).unwrap().display().to_string();
            let meta = fs::symlink_metadata(&at).unwrap();
            if meta.file_type().is_symlink() {
                out.push(format!(
                    "{relative} -> {}",
                    fs::read_link(&at).unwrap().display()
                ));
            } else if meta.is_dir() {
                out.push(format!("{relative}/"));
                walk(&at, base, out);
            } else {
                out.push(format!("{relative} = {:?}", fs::read(&at).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(path, path, &mut out);
    out.sort();
    out
}

/// Where the libraries of the test are, and the folder a missing one would be made in: what the
/// api writes. (Core's own log and folders change by themselves.)
fn libraries(run: &Running) -> std::path::PathBuf {
    run.scratch.dir.path().join("libraries")
}

fn start() -> Running {
    started(Setup::new())
}

fn started(setup: Setup) -> Running {
    setup
        .with_worker(
            r#"echo "$*" >> "$here/calls"
case "$1" in
  reindex) echo '{"indexed_courses":{},"documents":0}' ;;
  library-show) echo '{"present":false}' ;;
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  usage) cat > /dev/null; echo '{"checked_at":"t","windows":[]}' ;;
  list-models) echo '{"models":[]}' ;;
  list-providers) echo '[]' ;;
  study-progress) echo '{"due_ids":[],"count":0,"deck_count":0}' ;;
  study-today) echo '{"courses":[],"weak_topics":[],"quiz_accuracy":{"this_week":{"correct":0,"total":0},"last_week":{"correct":0,"total":0}},"next_exam":null}' ;;
  study-plan) case "$*" in *--provider*) echo '{"path":"Bio/study/plan.md","bytes":1}' ;; *) echo '{"done":0,"total":0,"tasks":[]}' ;; esac ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
  append-card) echo '{"id":"x","front":"f","back":"b","tags":[],"source":{"digest":"digests/a.md","heading":null}}' ;;
  course-meta) echo '{}' ;;
  classify-import) echo '[]' ;;
  sync) case "$*" in *--show*) echo '{"remote":null,"shared":false,"sync_remote":null,"remote_note":null,"last_synced_at":null}' ;; *--set-remote*) echo '{"remote":"https://example.org/lib.git"}' ;; *--shared*) echo '{"shared":true}' ;; *) echo '{"ok":true,"action":"up_to_date"}' ;; esac ;;
  sync-resolve) echo '{"ok":true,"path":"Bio/a.md"}' ;;
  sync-continue) echo '{"ok":true,"action":"integrated"}' ;;
  sync-abort) echo '{"ok":true,"action":"aborted","had_conflict":false}' ;;
  library-create|library-members|library-provider) echo '{"name":"S","created_by":"o","members":[{"email":"o","role":"owner"}]}' ;;
  library-join) echo '{"path":"/p","name":"S","kind":"shared","created_by":"o","members":[]}' ;;
esac"#,
        )
        .start()
}

fn invalid(error: &ApiError) -> bool {
    error.kind == ErrorKind::Invalid
}

// --- the function table ------------------------------------------------------------------------

/// Each function, the thread it runs on and whether it answers while Arbor quits.
const EXPECTED: [(&str, Thread, bool); 81] = [
    ("open_folder", Thread::Own, false),
    ("init_knowledge_repo", Thread::Own, false),
    ("init_arbor_db", Thread::Pool, false),
    ("start_folder_watch", Thread::Pool, false),
    ("list_courses", Thread::Pool, true),
    ("create_course", Thread::Pool, false),
    ("library_show", Thread::Own, true),
    ("get_knowledge_settings", Thread::Pool, true),
    ("save_knowledge_settings", Thread::Pool, false),
    ("list_digests", Thread::Pool, true),
    ("read_markdown", Thread::Pool, true),
    ("read_study_json", Thread::Pool, true),
    ("study_artifact_stale", Thread::Pool, true),
    ("read_reading_state", Thread::Own, true),
    ("write_reading_state", Thread::Own, false),
    ("get_settings", Thread::Pool, true),
    ("save_settings", Thread::Pool, false),
    ("set_provider_secret", Thread::Own, false),
    ("clear_provider_secret", Thread::Own, false),
    ("provider_secret_status", Thread::Own, true),
    ("search_knowledge", Thread::Pool, true),
    ("reindex_knowledge", Thread::Own, false),
    ("check_auth", Thread::Own, true),
    ("read_provider_usage", Thread::Own, true),
    ("list_models", Thread::Own, false),
    ("list_providers", Thread::Own, true),
    ("usage_summary", Thread::Own, true),
    ("read_course_meta", Thread::Pool, true),
    ("set_course_meta", Thread::Own, false),
    ("read_flashcard_progress", Thread::Own, true),
    ("write_flashcard_progress", Thread::Own, false),
    ("read_quiz_progress", Thread::Own, true),
    ("write_quiz_progress", Thread::Own, false),
    ("append_card", Thread::Own, false),
    ("study_today", Thread::Own, true),
    ("study_plan_toggle", Thread::Own, false),
    ("study_plan_status", Thread::Own, true),
    ("study_progress", Thread::Own, true),
    ("flush_grades", Thread::Own, true),
    ("import_sources", Thread::Own, false),
    ("classify_import", Thread::Own, false),
    ("replace_lecture", Thread::Own, false),
    ("split_source", Thread::Own, false),
    ("keep_progress", Thread::Own, false),
    ("apply_auto_names", Thread::Own, false),
    ("rename_lecture", Thread::Own, false),
    ("study_plan", Thread::Own, false),
    ("plan_update", Thread::Own, false),
    ("start_update", Thread::Own, false),
    ("start_study_job", Thread::Own, false),
    ("list_jobs", Thread::Pool, true),
    ("get_job_events", Thread::Pool, true),
    ("cancel_job", Thread::Own, true),
    ("cancel_all_jobs", Thread::Own, true),
    ("sync_show", Thread::Own, true),
    ("sync_set_remote", Thread::Own, false),
    ("sync_set_shared", Thread::Own, false),
    ("sync_now", Thread::Own, false),
    ("sync_states", Thread::Pool, true),
    ("sync_resolve", Thread::Own, false),
    ("sync_continue", Thread::Own, false),
    ("sync_abort", Thread::Own, false),
    ("read_sync_conflict", Thread::Pool, true),
    ("create_shared_library", Thread::Own, false),
    ("join_library", Thread::Own, false),
    ("library_set_members", Thread::Own, false),
    ("library_set_provider", Thread::Own, false),
    ("start_chat", Thread::Own, false),
    ("list_chat_threads", Thread::Own, true),
    ("create_chat_thread", Thread::Own, false),
    ("read_chat_thread", Thread::Own, true),
    ("append_chat_thread_lines", Thread::Own, false),
    ("rename_chat_thread", Thread::Own, false),
    ("set_chat_thread_mode", Thread::Own, false),
    ("delete_chat_thread", Thread::Own, false),
    ("delete_all_chat_threads", Thread::Own, false),
    ("start_dictation", Thread::Own, false),
    ("stop_dictation", Thread::Own, true),
    ("cancel_dictation", Thread::Own, true),
    ("open_privacy_settings", Thread::Own, false),
    ("anki", Thread::Pool, false),
];

#[test]
fn the_function_table_gives_each_function_its_thread_and_its_quit_answer() {
    assert_eq!(api::FUNCTIONS.len(), EXPECTED.len());
    for (name, thread, answers) in EXPECTED {
        let row = api::function(name).unwrap_or_else(|| panic!("no row for {name}"));
        assert_eq!(
            (row.thread, row.answers_while_quitting),
            (thread, answers),
            "{name}"
        );
        let how = row.how();
        assert_eq!(
            (how.thread, how.answers_while_quitting),
            (thread, answers),
            "{name}"
        );
    }
    let names: BTreeSet<_> = api::FUNCTIONS.iter().map(|row| row.name).collect();
    assert_eq!(
        names.len(),
        api::FUNCTIONS.len(),
        "a name is in the table twice"
    );
}

#[test]
fn the_quit_list_is_the_functions_whose_row_says_they_answer() {
    let mut listed: Vec<_> = api::ANSWERS_WHILE_QUITTING.to_vec();
    let mut rows: Vec<_> = api::FUNCTIONS
        .iter()
        .filter(|row| row.answers_while_quitting)
        .map(|row| row.name)
        .collect();
    listed.sort_unstable();
    rows.sort_unstable();
    assert_eq!(listed, rows);
}

/// The public functions that take a Core, read from the sources of the api.
fn api_functions() -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    // Every file of the folder, so that a new group's functions are found without naming it here.
    let sources: Vec<_> = workspace_sources()
        .into_iter()
        .filter(|(name, _)| name.starts_with("core/src/api/"))
        .collect();
    assert!(sources.len() >= 7, "the api's sources were not found");
    for (_, source) in sources {
        let code = code_only(&source);
        for (at, _) in code.match_indices("pub fn ") {
            let rest = &code[at + 7..];
            let name = rest.split('(').next().unwrap().trim();
            let signature = rest.split('{').next().unwrap();
            if signature.contains("core: &Core") {
                found.insert(name.to_string());
            }
        }
    }
    found
}

#[test]
fn every_function_of_the_api_has_a_row_a_call_in_the_tables_and_nothing_else_has() {
    let rows: BTreeSet<String> = api::FUNCTIONS.iter().map(|r| r.name.to_string()).collect();
    let calls: BTreeSet<String> = every_function()
        .iter()
        .map(|e| e.name.to_string())
        .collect();
    assert_eq!(
        api_functions(),
        rows,
        "a function with no row, or a row with no function"
    );
    assert_eq!(calls, rows, "a function with no call in `every_function`");
}

// --- the quit ----------------------------------------------------------------------------------

#[test]
fn while_arbor_quits_the_lookups_answer_and_every_other_function_is_refused_as_busy() {
    let (setup, root) = Setup::new().with_library("bio", true);
    // What the lookups of a file ask for is there, so that each has an answer to give.
    put(&root, "Bio/digests/2026-01-01.md", "# A lecture");
    put(&root, "Bio/study/flashcards.json", "{}");
    put(
        &root,
        ".arbor/sync-conflict.json",
        r#"{"strategy":"merge","upstream":"arbor/main","branch":"main","files":[]}"#,
    );
    // A reindex at work keeps the quit waiting: that is when the lookups still answer. Once the
    // quit has nothing to wait for it stops the worker, and one that needs it is Busy.
    let pipes = setup.scratch.dir.path().join("pipes");
    let (started, go) = (Fifo::new(&pipes, "started"), Fifo::new(&pipes, "go"));
    let run = Setup {
        quit_grace: Some(std::time::Duration::from_secs(3600)),
        ..setup.with_worker(
            &r#"echo "$*" >> "$here/calls"
case "$1" in
  reindex) printf x > 'PIPES/started'; read -r _ < 'PIPES/go'; echo '{"indexed_courses":{},"documents":0}' ;;
  library-show) echo '{"present":false}' ;;
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  usage) cat > /dev/null; echo '{"checked_at":"t","windows":[]}' ;;
  list-models) echo '{"models":[]}' ;;
  list-providers) echo '[]' ;;
  study-progress) echo '{"due_ids":[],"count":0,"deck_count":0}' ;;
  study-today) echo '{"courses":[],"weak_topics":[],"quiz_accuracy":{"this_week":{"correct":0,"total":0},"last_week":{"correct":0,"total":0}},"next_exam":null}' ;;
  study-plan) case "$*" in *--provider*) echo '{"path":"Bio/study/plan.md","bytes":1}' ;; *) echo '{"done":0,"total":0,"tasks":[]}' ;; esac ;;
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
  append-card) echo '{"id":"x","front":"f","back":"b","tags":[],"source":{"digest":"digests/a.md","heading":null}}' ;;
  course-meta) echo '{}' ;;
  classify-import) echo '[]' ;;
  sync) case "$*" in *--show*) echo '{"remote":null,"shared":false,"sync_remote":null,"remote_note":null,"last_synced_at":null}' ;; *--set-remote*) echo '{"remote":"https://example.org/lib.git"}' ;; *--shared*) echo '{"shared":true}' ;; *) echo '{"ok":true,"action":"up_to_date"}' ;; esac ;;
  sync-resolve) echo '{"ok":true,"path":"Bio/a.md"}' ;;
  sync-continue) echo '{"ok":true,"action":"integrated"}' ;;
  sync-abort) echo '{"ok":true,"action":"aborted","had_conflict":false}' ;;
  library-create|library-members|library-provider) echo '{"name":"S","created_by":"o","members":[{"email":"o","role":"owner"}]}' ;;
esac"#
                .replace("PIPES", &text(&pipes)),
        )
    }
    .start();
    let root = text(&root);
    // What a lookup answers from what is kept (the sign-in and usage it was given, the library's
    // user once git was asked) has been asked for before the quit.
    for call in every_function() {
        if api::function(call.name).unwrap().answers_while_quitting {
            let _ = (call.call)(&run.core, &root);
        }
    }
    let at_work = {
        let (core, root) = (run.core.clone(), root.clone());
        std::thread::spawn(move || reindex_knowledge(&core, ReindexKnowledgeArgs { root }))
    };
    started.wait(WAIT);
    run.core.begin_quit();
    for call in every_function() {
        let answer = (call.call)(&run.core, &root);
        let row = api::function(call.name).unwrap();
        let busy = matches!(&answer, Err(e) if e.kind == ErrorKind::Busy && e.message == "Arbor is quitting.");
        assert_eq!(
            busy, !row.answers_while_quitting,
            "{}: {answer:?}",
            call.name
        );
        // An error is no answer, whatever it says.
        assert!(
            busy || answer.is_ok(),
            "{} did not answer: {answer:?}",
            call.name
        );
    }
    go.signal(WAIT);
    at_work
        .join()
        .unwrap()
        .expect("the reindex finishes within the grace");
}

#[test]
fn while_arbor_quits_a_sign_in_or_usage_that_is_not_kept_is_busy_and_starts_nothing() {
    // A long grace keeps the fleet open, so that only the api's own look at the quit can stop the
    // worker from being asked.
    let mut setup = Setup::new();
    setup.quit_grace = Some(std::time::Duration::from_secs(3600));
    let run = setup.start();
    run.core.begin_quit();
    for call in ["check_auth", "read_provider_usage"] {
        let every = every_function();
        let call = every.iter().find(|e| e.name == call).unwrap();
        let error = (call.call)(&run.core, "").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Busy, "{}", call.name);
        assert_eq!(error.message, "Arbor is quitting.", "{}", call.name);
    }
    assert!(run.calls_to("usage").is_empty(), "{:?}", run.calls());
    assert!(
        run.calls_to("check-auth")
            .iter()
            .all(|call| !call.contains("--provider claude")),
        "{:?}",
        run.calls()
    );
}

// --- ids ---------------------------------------------------------------------------------------

#[test]
fn an_id_that_is_not_one_plain_name_is_invalid_before_any_file_work_on_a_library_that_is_or_is_not_there(
) {
    let run = start();
    let there = library(&run, "lib");
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let all: Vec<_> = with_course().into_iter().chain(with_name()).collect();
    for call in &all {
        for id in IDS {
            let before = tree(&libraries(&run));
            for root in [&there, &missing] {
                let error = (call.call)(&run.core, &text(root), id).unwrap_err();
                assert!(
                    invalid(&error),
                    "{} {id:?} on {}: {error:?}",
                    call.name,
                    root.display()
                );
            }
            assert_eq!(tree(&libraries(&run)), before, "{} {id:?}", call.name);
        }
        // The same call with a good id is told the library is not there: the id came first.
        let error = (call.call)(&run.core, &text(&missing), call.valid).unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{}: {error:?}", call.name);
    }
}

#[test]
fn a_name_the_library_keeps_for_itself_is_not_a_class_name() {
    let run = start();
    let root = library(&run, "lib");
    for name in [
        "study",
        "digests",
        "chat",
        "local",
        "_arbor_cache",
        ".arbor",
        ".git",
        ".x",
        "Study",
        "CHAT",
    ] {
        for call in with_course() {
            if call.name == "write_reading_state" {
                continue;
            }
            let error = (call.call)(&run.core, &text(&root), name).unwrap_err();
            assert!(invalid(&error), "{} {name:?}: {error:?}", call.name);
            assert!(
                error.message.contains("reserved"),
                "{} {name:?}: {error}",
                call.name
            );
        }
    }
}

// --- paths -------------------------------------------------------------------------------------

#[test]
fn an_awkward_library_path_is_refused_by_every_function_that_takes_one_and_nothing_is_made() {
    let run = start();
    let mut roots: Vec<String> = awkward::paths();
    roots.push(ABS_NUL.into());
    for call in every_function().into_iter().filter(|e| e.takes_root) {
        for root in &roots {
            let before = tree(&libraries(&run));
            let answer = (call.call)(&run.core, root);
            let relative = !root.starts_with('/');
            match &answer {
                Err(e) if relative || root.contains('\0') => {
                    assert!(invalid(e), "{} {root:?}: {e:?}", call.name)
                }
                Err(e) => assert!(
                    matches!(e.kind, ErrorKind::NotFound | ErrorKind::Io),
                    "{} {root:?}: {e:?}",
                    call.name
                ),
                // A library that is not there has made no calls.
                Ok(()) => assert!(
                    call.name == "usage_summary" && !relative && !root.contains('\0'),
                    "{} {root:?} gave Ok",
                    call.name
                ),
            }
            assert_eq!(tree(&libraries(&run)), before, "{} {root:?}", call.name);
        }
    }
    assert!(!std::fs::exists(ABS).unwrap());
}

#[test]
fn an_awkward_path_below_the_library_is_not_found_or_invalid_and_never_read_from_outside() {
    let run = start();
    let root = library(&run, "lib");
    let outside = outside(&run);
    let before = tree(&outside);
    let mut paths = awkward::paths();
    paths.push(format!("{}", outside.join("secret.md").display()));
    paths.push(UP_TO_OUTSIDE.into());
    for path in paths {
        let answer = read_markdown(
            &run.core,
            ReadMarkdownArgs {
                root: text(&root),
                relative_path: path.clone(),
            },
        );
        let error = answer.unwrap_err();
        let leaves = path.starts_with('/') || path.contains(UP) || path.len() > 200;
        assert_eq!(
            error.kind,
            if leaves {
                ErrorKind::Invalid
            } else {
                ErrorKind::NotFound
            },
            "{path:?}: {error:?}"
        );
        assert!(!error.message.contains("Secret"));
    }
    assert_eq!(tree(&outside), before);
}

// --- numbers -----------------------------------------------------------------------------------

#[test]
fn an_awkward_number_is_an_argument_only_when_it_reads_as_one_and_each_that_does_is_kept_in_range()
{
    let run = start();
    let root = library(&run, "lib");
    common::awkward::NUMBERS.iter().for_each(|raw| {
        // `limit` and `days` are whole numbers from 0.
        if let Ok(limit) = raw.parse::<u32>() {
            let hits = search_knowledge(
                &run.core,
                SearchKnowledgeArgs {
                    root: text(&root),
                    query: "x".into(),
                    limit: Some(limit),
                },
            )
            .unwrap_or_default();
            assert!(hits.len() as u64 <= u64::from(limit), "limit {raw:?}");
            let days = usage_summary(
                &run.core,
                UsageSummaryArgs {
                    root: text(&root),
                    days: Some(limit),
                },
            );
            assert!(days.is_ok(), "days {raw:?}: {days:?}");
        }
        // `fraction` is a number of any size, kept between 0 and 1.
        if let Ok(fraction) = raw.trim().parse::<f64>() {
            let wrote = write_reading_state(
                &run.core,
                WriteReadingStateArgs {
                    root: text(&root),
                    digest: "Bio/digests/a.md".into(),
                    fraction,
                },
            );
            let state = read_reading_state(&run.core, ReadReadingStateArgs { root: text(&root) });
            let state = state.unwrap_or_else(|e| panic!("{raw:?}: {e:?}"));
            if wrote.is_ok() {
                if let Some(entry) = state.get("Bio/digests/a.md") {
                    assert!(
                        (0.0..=1.0).contains(&entry.fraction),
                        "{raw:?}: {}",
                        entry.fraction
                    );
                }
            }
        }
    });
    // The values that no argument can hold are not passed: none reads as a whole number or a
    // fraction by accident.
    for raw in ["", "1,5", "NaN-", "٣", " 7 "] {
        assert!(raw.parse::<u32>().is_err(), "{raw:?}");
    }
}

// --- dates -------------------------------------------------------------------------------------

#[test]
fn an_awkward_date_in_a_file_name_or_a_log_line_is_read_as_far_as_it_goes_and_never_fails_the_call()
{
    let run = start();
    let root = library_in(&run.scratch, "lib");
    let stems = [
        "2026-13-45",
        "2026-01-01T2599",
        "2026-01-01T0930x",
        "T0930",
        "日本語",
        "2026-1-1",
        "",
        "2026-01-01T09",
        "2026-01-01T0930",
        "0000-00-00T0000",
        "9999-12-31T2359",
        "2026-01-01 0930",
    ];
    for stem in stems {
        if !stem.is_empty() {
            api_support::put(&root, &format!("Dates/digests/{stem}.md"), "# T\n");
        }
    }
    let listed = list_digests(
        &run.core,
        ListDigestsArgs {
            root: text(&root),
            course: "Dates".into(),
        },
    )
    .unwrap();
    assert_eq!(listed.len(), stems.len() - 1);
    for stem in stems.iter().filter(|s| !s.is_empty()) {
        let one = listed
            .iter()
            .find(|d| d.path.ends_with(&["/", stem, ".md"].concat()))
            .unwrap();
        let split = stem.split_once('T');
        let expected = match split {
            Some((day, clock))
                if clock.len() >= 4 && clock.as_bytes()[..4].iter().all(u8::is_ascii_digit) =>
            {
                format!("{day} · {}:{}", &clock[..2], &clock[2..4])
            }
            _ => stem.to_string(),
        };
        assert_eq!(one.date, expected, "{stem:?}");
    }
    let date_of = |stem: &str| {
        listed
            .iter()
            .find(|d| d.path.ends_with(&["/", stem, ".md"].concat()))
            .unwrap()
            .date
            .clone()
    };
    assert_eq!(date_of("2026-01-01T0930"), "2026-01-01 · 09:30");
    assert_eq!(date_of("2026-01-01T0930x"), "2026-01-01 · 09:30");
    assert_eq!(date_of("2026-01-01T09"), "2026-01-01T09");
    assert_eq!(date_of("日本語"), "日本語");
    assert_eq!(date_of("2026-01-01 0930"), "2026-01-01 0930");
    // The record of calls: a line whose time is not one is not counted; the rest are.
    let line = |ts: &str| serde_json::json!({"ts": ts, "provider": "claude"}).to_string();
    let log: Vec<String> = [
        "",
        "2026-13-45T00:00:00Z",
        "not a date",
        "2026-12-23T10:11:12+99:00",
        "0000-01-01T00:00:00Z",
        "9999-12-31T23:59:59Z",
        "2026-12-23T10:00:00Z",
        "2026-12-23T10:00:00+02:00",
        "2026-12-23",
    ]
    .iter()
    .map(|ts| line(ts))
    .collect();
    api_support::put(
        &root,
        ".arbor/users/arbor@localhost/local/provider_calls.jsonl",
        &log.join("\n"),
    );
    let week = usage_summary(
        &run.core,
        UsageSummaryArgs {
            root: text(&root),
            days: None,
        },
    )
    .unwrap();
    // The clock is 2026-12-23T10:11:12Z: only the two valid times within the week count.
    assert_eq!(week.iter().map(|s| s.requests).sum::<u64>(), 2, "{week:?}");
}

// --- text --------------------------------------------------------------------------------------

#[test]
fn awkward_text_is_searched_without_a_syntax_error_and_a_class_named_with_it_is_made_inside_the_library_or_refused(
) {
    let run = start();
    let root = library(&run, "lib");
    for query in awkward::texts() {
        let answer = search_knowledge(
            &run.core,
            SearchKnowledgeArgs {
                root: text(&root),
                query: query.clone(),
                limit: None,
            },
        );
        match answer {
            Ok(_) => {}
            // A NUL cannot be given to the search engine.
            Err(e) => assert!(
                query.contains('\0') && e.kind == ErrorKind::Io,
                "{query:?}: {e:?}"
            ),
        }
    }
    let before = tree(&libraries(&run));
    for name in awkward::texts() {
        let answer = create_course(
            &run.core,
            CreateCourseArgs {
                root: text(&root),
                name: name.clone(),
            },
        );
        match answer {
            Ok(made) => assert!(root.join(&made).is_dir(), "{name:?}"),
            Err(e) => assert!(
                matches!(e.kind, ErrorKind::Invalid | ErrorKind::Io),
                "{name:?}: {e:?}"
            ),
        }
    }
    // Whatever was made is a folder directly in the library.
    let after = tree(&libraries(&run));
    for line in after.iter().filter(|l| !before.contains(l)) {
        assert!(line.starts_with("lib/"), "{line}");
        assert_eq!(line.matches('/').count(), 2, "{line}");
    }
}

#[test]
fn awkward_text_as_a_key_is_refused_when_it_is_only_white_space_and_kept_as_given_when_it_is_not() {
    let run = start();
    for secret in awkward::texts() {
        let answer = set_provider_secret(
            &run.core,
            SetProviderSecretArgs {
                provider_id: "openai_api".into(),
                secret: secret.clone(),
            },
        );
        if secret.trim().is_empty() {
            let error = answer.unwrap_err();
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Invalid, "secret must not be empty")
            );
        } else {
            answer.unwrap();
            use arbor_core::SecretStore;
            assert_eq!(
                run.secrets.get("openai_api").unwrap().as_deref(),
                Some(secret.as_str())
            );
        }
    }
    let shown = format!("{}{:?}", run.log(), run.events.all());
    for secret in awkward::texts().iter().filter(|s| s.trim().len() > 8) {
        assert!(!shown.contains(secret.trim()), "{secret:?}");
    }
}

// --- a function that starts git is not on the pool -------------------------------------------------

/// Four calls that each start `git config --get user.email` in a library whose git waits for a
/// reader of a pipe (its config includes the pipe), while `list_courses`, which does no more than
/// read a folder, is asked for. The pool has four threads: if the four calls were on it, the fifth
/// would wait for a git to give up (here 10 s).
#[test]
fn four_calls_that_start_git_on_a_git_that_hangs_do_not_hold_up_a_function_of_the_pool() {
    use arbor_core::Timings;
    use common::standin::Fifo;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let deadline = Duration::from_secs(10);
    let run = started(Setup::new().with_timings(Timings {
        git_deadline: deadline,
        ..Timings::fast()
    }));
    let pipes = run.scratch.dir.path().join("pipes");
    let (opened_tx, opened_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let mut calls = Vec::new();
    for n in 0..4 {
        let root = library(&run, &format!("hang{n}"));
        let pipe = Fifo::new(&pipes, &format!("config{n}"));
        core_support::make_repository(&root, None);
        let config = root.join(".git").join("config");
        let mut config_text = fs::read_to_string(&config).unwrap();
        config_text.push_str(&format!("[include]\n\tpath = {}\n", pipe.path().display()));
        fs::write(&config, config_text).unwrap();
        // Opening the pipe for writing returns when a reader has it: that is the git. The
        // writer is kept open, so the git then waits for data and not for the end of the file.
        let path = pipe.path().to_path_buf();
        let opened = opened_tx.clone();
        std::thread::spawn(move || {
            let writer = fs::OpenOptions::new().write(true).open(path).unwrap();
            opened.send(writer).unwrap();
        });
        let (core, done) = (run.core.clone(), done_tx.clone());
        let call: fn(&arbor_core::Core, &str) -> Result<(), ApiError> = match n {
            0 | 1 => |core, root| {
                read_reading_state(core, ReadReadingStateArgs { root: root.into() }).map(drop)
            },
            2 => |core, root| {
                write_reading_state(
                    core,
                    WriteReadingStateArgs {
                        root: root.into(),
                        digest: "Bio/digests/2026-01-01.md".into(),
                        fraction: 0.5,
                    },
                )
            },
            _ => |core, root| {
                usage_summary(
                    core,
                    UsageSummaryArgs {
                        root: root.into(),
                        days: None,
                    },
                )
                .map(drop)
            },
        };
        let root = text(&root);
        calls.push(std::thread::spawn(move || {
            let _ = done.send(call(&core, &root));
        }));
    }
    // All four gits are running now.
    let writers: Vec<_> = (0..4)
        .map(|_| {
            opened_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("a git that reads its configuration")
        })
        .collect();

    let asked = Instant::now();
    let answer = list_courses(
        &run.core,
        ListCoursesArgs {
            root: text(&library(&run, "other")),
        },
    );
    let took = asked.elapsed();
    let still_waiting = done_rx.try_recv().is_err();
    // Let the gits go before anything fails, so no child is left.
    drop(writers);
    for call in calls {
        call.join().unwrap();
    }
    assert!(answer.is_ok(), "{answer:?}");
    assert!(
        still_waiting,
        "list_courses answered only when a git had given up"
    );
    assert!(took < deadline / 2, "list_courses took {took:?}");
}

// --- links -------------------------------------------------------------------------------------

/// What outside the library holds under each name a link can lead to, all with the same marker.
const MARKER: &str = "OUTSIDE-MARKER";

fn outside_mirror(run: &Running) -> std::path::PathBuf {
    let outside = run.scratch.dir.path().join("elsewhere");
    for (file, body) in [
        ("digests/2026-01-01.md", format!("# {MARKER}\n")),
        ("digests/2026-01-02T0930.md", format!("# {MARKER}\n")),
        (
            "study/flashcards.json",
            format!(r#"{{"course":"{MARKER}","cards":[]}}"#),
        ),
        (
            "study/manifest.json",
            r#"{"artifacts":{"flashcards":{"content_sha256":"0"}}}"#.into(),
        ),
        (
            "arbor-course.json",
            format!(
                r#"{{"records":[{{"source_path":"{MARKER}","digest_file":"digests/2026-01-01.md"}}]}}"#
            ),
        ),
        (
            "courses.json",
            format!(
                r#"{{"courses":{{"Bio":{{"units":{{"digests/2026-01-01.md":"{MARKER}"}}}}}}}}"#
            ),
        ),
        ("settings.json", r#"{"auto_update":true}"#.into()),
        // What the database's own files would hold out there.
        ("arbor.db", MARKER.into()),
        ("arbor.db-wal", MARKER.into()),
        ("arbor.db-shm", MARKER.into()),
        ("arbor.db-journal", MARKER.into()),
        // The retired index, which `init_arbor_db` removes from `.arbor`.
        ("vectors.sqlite", MARKER.into()),
    ] {
        api_support::put(&outside, file, &body);
    }
    outside
}

/// Each place below a library a link can stand: where, whether it is a folder, and the file it
/// leads to when it is not.
const LEVELS: [(&str, &str, Option<&str>); 12] = [
    ("class folder", "Bio", None),
    ("digests folder", "Bio/digests", None),
    ("study folder", "Bio/study", None),
    (
        "digest file",
        "Bio/digests/2026-01-01.md",
        Some("digests/2026-01-01.md"),
    ),
    (
        "study file",
        "Bio/study/flashcards.json",
        Some("study/flashcards.json"),
    ),
    ("settings folder", ".arbor", None),
    (
        "settings file",
        ".arbor/settings.json",
        Some("settings.json"),
    ),
    (
        "course manifest",
        "Bio/arbor-course.json",
        Some("arbor-course.json"),
    ),
    ("database file", ".arbor/arbor.db", Some("arbor.db")),
    (
        "database write-ahead log",
        ".arbor/arbor.db-wal",
        Some("arbor.db-wal"),
    ),
    (
        "database shared memory",
        ".arbor/arbor.db-shm",
        Some("arbor.db-shm"),
    ),
    (
        "database journal",
        ".arbor/arbor.db-journal",
        Some("arbor.db-journal"),
    ),
];

/// The levels that are the database file or one of the files SQLite keeps beside it, and so are
/// run again on a library that already has a database (the file itself is the link there, so it
/// has no such run).
fn database_side_file(at: &str) -> bool {
    at.starts_with(".arbor/arbor.db-")
}

fn database_level(at: &str) -> bool {
    at == ".arbor/arbor.db" || database_side_file(at)
}

/// The functions that open the library's database.
const OPENS_THE_DATABASE: [&str; 4] = [
    "init_arbor_db",
    "search_knowledge",
    "reindex_knowledge",
    "init_knowledge_repo",
];

/// The pairs (level, function) where the function looks into the place and so must refuse the
/// link as "Invalid path". Every other pair must leave the outside alone and show none of it.
const REFUSED: [(&str, &str); 151] = [
    ("class folder", "list_digests"),
    ("class folder", "read_markdown"),
    ("class folder", "read_study_json"),
    ("class folder", "study_artifact_stale"),
    ("digests folder", "list_digests"),
    ("digests folder", "read_markdown"),
    ("digests folder", "study_artifact_stale"),
    ("study folder", "read_study_json"),
    ("study folder", "study_artifact_stale"),
    ("digest file", "read_markdown"),
    ("digest file", "study_artifact_stale"),
    ("study file", "read_study_json"),
    ("settings folder", "read_reading_state"),
    ("settings folder", "write_reading_state"),
    ("settings folder", "get_knowledge_settings"),
    ("settings folder", "save_knowledge_settings"),
    ("settings folder", "init_arbor_db"),
    ("settings folder", "search_knowledge"),
    ("settings folder", "reindex_knowledge"),
    ("settings folder", "usage_summary"),
    ("settings folder", "list_digests"),
    ("settings file", "get_knowledge_settings"),
    ("settings file", "save_knowledge_settings"),
    ("course manifest", "list_digests"),
    ("settings folder", "init_knowledge_repo"),
    ("database file", "init_arbor_db"),
    ("database file", "search_knowledge"),
    ("database file", "reindex_knowledge"),
    ("database file", "init_knowledge_repo"),
    ("database write-ahead log", "init_arbor_db"),
    ("database write-ahead log", "search_knowledge"),
    ("database write-ahead log", "reindex_knowledge"),
    ("database write-ahead log", "init_knowledge_repo"),
    ("database shared memory", "init_arbor_db"),
    ("database shared memory", "search_knowledge"),
    ("database shared memory", "reindex_knowledge"),
    ("database shared memory", "init_knowledge_repo"),
    ("database journal", "init_arbor_db"),
    ("database journal", "search_knowledge"),
    ("database journal", "reindex_knowledge"),
    ("database journal", "init_knowledge_repo"),
    ("settings folder", "read_flashcard_progress"),
    ("settings folder", "write_flashcard_progress"),
    ("settings folder", "read_quiz_progress"),
    ("settings folder", "write_quiz_progress"),
    ("settings folder", "append_card"),
    ("settings folder", "study_plan_toggle"),
    ("settings folder", "read_course_meta"),
    ("settings folder", "set_course_meta"),
    ("settings folder", "study_today"),
    ("study file", "append_card"),
    ("study folder", "append_card"),
    ("class folder", "import_sources"),
    ("class folder", "classify_import"),
    ("course manifest", "import_sources"),
    ("course manifest", "classify_import"),
    ("settings folder", "classify_import"),
    ("settings file", "classify_import"),
    ("class folder", "replace_lecture"),
    ("digests folder", "replace_lecture"),
    ("study folder", "replace_lecture"),
    ("digest file", "replace_lecture"),
    ("study file", "replace_lecture"),
    ("settings folder", "replace_lecture"),
    ("settings file", "replace_lecture"),
    ("course manifest", "replace_lecture"),
    ("database file", "replace_lecture"),
    ("database write-ahead log", "replace_lecture"),
    ("database shared memory", "replace_lecture"),
    ("database journal", "replace_lecture"),
    ("class folder", "split_source"),
    ("digests folder", "split_source"),
    ("digest file", "split_source"),
    ("study file", "split_source"),
    ("settings folder", "split_source"),
    ("settings file", "split_source"),
    ("course manifest", "split_source"),
    ("database file", "split_source"),
    ("database write-ahead log", "split_source"),
    ("database shared memory", "split_source"),
    ("database journal", "split_source"),
    ("settings folder", "keep_progress"),
    ("class folder", "rename_lecture"),
    ("digests folder", "rename_lecture"),
    ("digest file", "rename_lecture"),
    ("study file", "rename_lecture"),
    ("settings folder", "rename_lecture"),
    ("settings file", "rename_lecture"),
    ("course manifest", "rename_lecture"),
    ("database file", "rename_lecture"),
    ("database write-ahead log", "rename_lecture"),
    ("database shared memory", "rename_lecture"),
    ("database journal", "rename_lecture"),
    ("class folder", "plan_update"),
    ("digests folder", "plan_update"),
    ("digest file", "plan_update"),
    ("settings folder", "plan_update"),
    ("settings file", "plan_update"),
    ("course manifest", "plan_update"),
    ("class folder", "study_plan"),
    ("digests folder", "study_plan"),
    ("study folder", "study_plan"),
    ("study file", "study_plan"),
    ("settings folder", "study_plan"),
    ("settings file", "study_plan"),
    ("settings folder", "list_jobs"),
    ("database file", "list_jobs"),
    ("database write-ahead log", "list_jobs"),
    ("database shared memory", "list_jobs"),
    ("database journal", "list_jobs"),
    ("settings folder", "get_job_events"),
    ("database file", "get_job_events"),
    ("database write-ahead log", "get_job_events"),
    ("database shared memory", "get_job_events"),
    ("database journal", "get_job_events"),
    ("settings folder", "sync_set_shared"),
    ("settings folder", "sync_resolve"),
    ("settings folder", "sync_abort"),
    ("settings folder", "read_sync_conflict"),
    ("settings folder", "create_shared_library"),
    ("settings folder", "library_set_members"),
    ("settings folder", "library_set_provider"),
    ("class folder", "sync_now"),
    ("digests folder", "sync_now"),
    ("digest file", "sync_now"),
    ("study file", "sync_now"),
    ("settings folder", "sync_now"),
    ("course manifest", "sync_now"),
    ("database file", "sync_now"),
    ("database write-ahead log", "sync_now"),
    ("database shared memory", "sync_now"),
    ("database journal", "sync_now"),
    ("class folder", "sync_continue"),
    ("digests folder", "sync_continue"),
    ("digest file", "sync_continue"),
    ("study file", "sync_continue"),
    ("settings folder", "sync_continue"),
    ("course manifest", "sync_continue"),
    ("database file", "sync_continue"),
    ("database write-ahead log", "sync_continue"),
    ("database shared memory", "sync_continue"),
    ("database journal", "sync_continue"),
    ("settings folder", "start_chat"),
    ("settings folder", "list_chat_threads"),
    ("settings folder", "create_chat_thread"),
    ("settings folder", "read_chat_thread"),
    ("settings folder", "append_chat_thread_lines"),
    ("settings folder", "rename_chat_thread"),
    ("settings folder", "set_chat_thread_mode"),
    ("settings folder", "delete_chat_thread"),
    ("settings folder", "delete_all_chat_threads"),
];

#[test]
fn a_link_that_leaves_the_library_at_any_level_is_invalid_path_where_the_function_looks_and_leaks_and_changes_nothing_elsewhere(
) {
    let mut seen_refused = BTreeSet::new();
    for (level, at, file) in LEVELS {
        // The database levels also run on a library that already has its database.
        let runs: &[bool] = if database_side_file(at) {
            &[false, true]
        } else {
            &[false]
        };
        for &has_database in runs {
            for call in every_function().into_iter().filter(|e| e.takes_root) {
                let run = start();
                let root = library(&run, "lib");
                api_support::put(
                    &root,
                    "Bio/study/manifest.json",
                    r#"{"artifacts":{"flashcards":{"content_sha256":"0"}}}"#,
                );
                api_support::put(&root, "Bio/arbor-course.json", r#"{"records":[]}"#);
                api_support::put(&root, ".arbor/courses.json", r#"{"courses":{}}"#);
                api_support::put(&root, ".arbor/settings.json", "{}");
                if has_database {
                    init_arbor_db(&run.core, InitArborDbArgs { root: text(&root) }).unwrap();
                    assert!(root.join(".arbor/arbor.db").is_file());
                }
                let elsewhere = outside_mirror(&run);
                let target = file.map_or(elsewhere.clone(), |f| elsewhere.join(f));
                link(&root, at, &target);
                let before = tree(&elsewhere);
                let answer = (call.call)(&run.core, &text(&root));
                let label = format!("{level} (database: {has_database}) / {}", call.name);
                assert_eq!(tree(&elsewhere), before, "{label}: the outside changed");
                let shown = format!("{answer:?}");
                assert!(!shown.contains(MARKER), "{label}: {shown}");
                let refused_here = REFUSED.contains(&(level, call.name));
                let refused =
                    matches!(&answer, Err(e) if invalid(e) && e.message == "Invalid path");
                if refused_here {
                    assert!(refused, "{label}: {shown}");
                    seen_refused.insert((level, call.name));
                }
                if database_level(at) && OPENS_THE_DATABASE.contains(&call.name) {
                    // Refused before anything was made, opened or removed: the link is still
                    // the link it was.
                    let kept = fs::symlink_metadata(root.join(at))
                        .map(|meta| meta.file_type().is_symlink())
                        .unwrap_or(false);
                    assert!(kept, "{label}: the link is gone");
                    assert_eq!(fs::read_link(root.join(at)).unwrap(), target, "{label}");
                }
            }
        }
    }
    assert_eq!(seen_refused.len(), REFUSED.len());
}

#[test]
fn a_write_through_a_link_that_leaves_the_library_makes_nothing_outside_and_a_link_to_nothing_is_refused_too(
) {
    for (level, at, _) in LEVELS {
        for name in [
            "save_knowledge_settings",
            "write_reading_state",
            "init_arbor_db",
            "create_course",
            "write_flashcard_progress",
            "write_quiz_progress",
            "append_card",
            "study_plan_toggle",
            "set_course_meta",
            "replace_lecture",
            "split_source",
            "keep_progress",
            "apply_auto_names",
            "rename_lecture",
            "sync_set_shared",
            "sync_now",
            "sync_resolve",
            "sync_continue",
            "sync_abort",
            "create_shared_library",
            "library_set_members",
            "library_set_provider",
            "create_chat_thread",
            "append_chat_thread_lines",
            "rename_chat_thread",
            "set_chat_thread_mode",
            "delete_chat_thread",
            "delete_all_chat_threads",
        ] {
            let run = start();
            let root = library(&run, "lib");
            let elsewhere = run.scratch.dir.path().join("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            // Nothing stands at the end of the link: whatever is made would be made out there.
            link(&root, at, &elsewhere.join("missing"));
            let before = tree(&elsewhere);
            let call = every_function()
                .into_iter()
                .find(|e| e.name == name)
                .unwrap();
            let _ = (call.call)(&run.core, &text(&root));
            assert_eq!(tree(&elsewhere), before, "{level} / {name}");
            assert!(!elsewhere.join("missing").exists(), "{level} / {name}");
        }
    }
}
