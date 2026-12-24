//! The bridge against the real Python worker (`uv run --project python arbor-worker`), under a
//! scratch `HOME` with stand-ins for the provider CLIs first on the path. Only commands that
//! read and write the library are run here; none of them starts a provider CLI, which the
//! stand-ins would show.

mod common;

use std::sync::Arc;
use std::time::Duration;

use arbor_core::python::PythonBridge;
use arbor_core::FixedClock;
use chrono::{DateTime, Utc};
use common::real::{Home, Library, COURSE, DIGEST};
use serde_json::{json, Value};

const PROMPT: Duration = Duration::from_secs(120);
/// The two ways a call can reach the worker: a one-shot process, or the persistent server.
const WAYS: [bool; 2] = [false, true];

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

fn at(instant: &str) -> Arc<FixedClock> {
    let time: DateTime<Utc> = instant.parse().unwrap();
    Arc::new(FixedClock(time))
}

/// A bridge whose clock stands at `instant`.
fn bridge(home: &Home, serve: bool, instant: &str) -> PythonBridge {
    let bridge = PythonBridge::for_test(&home.home).with_clock(at(instant));
    if serve {
        bridge
    } else {
        bridge.without_serve()
    }
}

fn study(library: &Library, action: &[&str]) -> Vec<String> {
    let root = library.root();
    let mut all = args(&["study-progress", "--root", &root, "--course", COURSE]);
    all.extend(args(action));
    all
}

/// Grades card `c1` at an instant the caller names itself, so the real clock and the bridge's
/// stay out of it. `c1` is then due again a day later.
fn grade_c1(home: &Home, library: &Library, serve: bool, instant: &str) {
    bridge(home, serve, "2035-05-05T05:05:05Z")
        .run_json(
            &study(
                library,
                &[
                    "grade", "--id", "c1", "--result", "mastered", "--now", instant,
                ],
            ),
            PROMPT,
        )
        .expect("grade");
}

fn due_ids(value: &Value) -> Vec<String> {
    value["due_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_string())
        .collect()
}

// --- each use of --now, against the real parser ------------------------------------------------

/// `study-progress due`: a card graded on 2020-01-01 is due again on the 2nd.
#[test]
fn study_progress_due_is_asked_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        grade_c1(&home, &library, serve, "2020-01-01T00:00:00Z");
        let before = bridge(&home, serve, "2020-01-01T12:00:00Z")
            .run_json(&study(&library, &["due"]), PROMPT)
            .unwrap();
        assert_eq!(due_ids(&before), ["c2"], "serve: {serve}");
        let after = bridge(&home, serve, "2020-01-03T00:00:00Z")
            .run_json(&study(&library, &["due"]), PROMPT)
            .unwrap();
        assert_eq!(due_ids(&after), ["c1", "c2"], "serve: {serve}");
        assert!(home.cli_calls().is_empty());
    }
}

/// `study-progress grade`: the next review is a day after the instant of the bridge.
#[test]
fn study_progress_grade_is_recorded_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        let graded = bridge(&home, serve, "2031-02-03T04:05:06Z")
            .run_json(
                &study(&library, &["grade", "--id", "c1", "--result", "mastered"]),
                PROMPT,
            )
            .unwrap();
        assert_eq!(
            graded["cards"]["c1"]["due_at"], "2031-02-04T04:05:06Z",
            "serve: {serve}"
        );
        let rows = library.history();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ts"], "2031-02-03T04:05:06Z");
        assert_eq!(rows[0]["kind"], "card");
    }
}

/// A `--now` the caller gives is the one the worker uses: the bridge doesn't add a second.
#[test]
fn a_callers_own_now_is_the_one_the_worker_uses_and_is_not_doubled() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        let graded = bridge(&home, serve, "2031-02-03T04:05:06Z")
            .run_json(
                &study(
                    &library,
                    &[
                        "grade",
                        "--id",
                        "c1",
                        "--result",
                        "mastered",
                        "--now",
                        "2040-06-07T08:09:10Z",
                    ],
                ),
                PROMPT,
            )
            .unwrap();
        assert_eq!(
            graded["cards"]["c1"]["due_at"], "2040-06-08T08:09:10Z",
            "serve: {serve}"
        );
        let equals = bridge(&home, serve, "2031-02-03T04:05:06Z")
            .run_json(
                &study(
                    &library,
                    &[
                        "quiz",
                        "--id",
                        "q1",
                        "--result",
                        "correct",
                        "--now=2041-01-01T00:00:00Z",
                    ],
                ),
                PROMPT,
            )
            .unwrap();
        assert_eq!(equals["questions"]["q1"]["seen"], 1);
        let stamps: Vec<_> = library.history().iter().map(|r| r["ts"].clone()).collect();
        assert_eq!(
            stamps,
            [json!("2040-06-07T08:09:10Z"), json!("2041-01-01T00:00:00Z")]
        );
    }
}

/// `study-progress quiz`.
#[test]
fn study_progress_quiz_is_recorded_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        bridge(&home, serve, "2031-02-03T04:05:06Z")
            .run_json(
                &study(&library, &["quiz", "--id", "q1", "--result", "wrong"]),
                PROMPT,
            )
            .unwrap();
        let rows = library.history();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ts"], "2031-02-03T04:05:06Z");
        assert_eq!(rows[0]["kind"], "question");
    }
}

/// `study-progress stats` counts the quiz answers of the seven days before the instant it is given.
#[test]
fn study_progress_stats_counts_the_week_that_ends_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        bridge(&home, serve, "2035-05-05T05:05:05Z")
            .run_json(
                &study(
                    &library,
                    &[
                        "quiz",
                        "--id",
                        "q1",
                        "--result",
                        "correct",
                        "--now",
                        "2020-01-01T00:00:00Z",
                    ],
                ),
                PROMPT,
            )
            .unwrap();
        let this_week = bridge(&home, serve, "2020-01-03T00:00:00Z")
            .run_json(&study(&library, &["stats"]), PROMPT)
            .unwrap();
        assert_eq!(
            this_week["quiz"]["this_week"],
            json!({"correct": 1, "total": 1}),
            "serve: {serve}"
        );
        let much_later = bridge(&home, serve, "2020-03-01T00:00:00Z")
            .run_json(&study(&library, &["stats"]), PROMPT)
            .unwrap();
        assert_eq!(
            much_later["quiz"]["this_week"],
            json!({"correct": 0, "total": 0})
        );
        assert_eq!(
            much_later["quiz"]["last_week"],
            json!({"correct": 0, "total": 0})
        );
    }
}

/// `study-progress digest-stats` counts the cards due at the instant it is given.
#[test]
fn study_progress_digest_stats_counts_cards_due_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        grade_c1(&home, &library, serve, "2020-01-01T00:00:00Z");
        let early = bridge(&home, serve, "2020-01-01T12:00:00Z")
            .run_json(&study(&library, &["digest-stats"]), PROMPT)
            .unwrap();
        assert_eq!(early["digests"][DIGEST]["cards"], 2, "serve: {serve}");
        assert_eq!(early["digests"][DIGEST]["due"], 1);
        let late = bridge(&home, serve, "2020-01-03T00:00:00Z")
            .run_json(&study(&library, &["digest-stats"]), PROMPT)
            .unwrap();
        assert_eq!(late["digests"][DIGEST]["due"], 2);
    }
}

/// `study-today`: the cards due, across the courses, at the bridge's time.
#[test]
fn study_today_is_asked_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        grade_c1(&home, &library, serve, "2020-01-01T00:00:00Z");
        let ask = |instant: &str| {
            bridge(&home, serve, instant)
                .run_json(&args(&["study-today", "--root", &library.root()]), PROMPT)
                .unwrap()
        };
        assert_eq!(
            due_ids(&ask("2020-01-01T12:00:00Z")["courses"][0]),
            ["c2"],
            "serve: {serve}"
        );
        assert_eq!(
            due_ids(&ask("2020-01-03T00:00:00Z")["courses"][0]),
            ["c1", "c2"]
        );
    }
}

/// `replace-lecture` writes its reset row at the bridge's time, or the caller's.
#[test]
fn replace_lecture_writes_its_reset_row_at_the_bridges_time() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        // The worker checks a deck it removes cards from against its whole schema; this one only
        // has what the other tests read.
        std::fs::remove_file(library.root.join(COURSE).join("study/flashcards.json")).unwrap();
        let replace = |instant: &str, extra: &[&str]| {
            let mut sub = args(&[
                "replace-lecture",
                "--root",
                &library.root(),
                "--course",
                COURSE,
            ]);
            sub.extend(args(&["--digest", DIGEST]));
            sub.extend(args(extra));
            bridge(&home, serve, instant)
                .run_json(&sub, PROMPT)
                .unwrap()
        };
        let done = replace("2033-03-03T03:03:03Z", &[]);
        assert_eq!(done["digest_file"], DIGEST);
        let again = replace("2033-03-03T03:03:03Z", &["--now", "2034-04-04T04:04:04Z"]);
        assert_eq!(again["digest_file"], DIGEST);
        let rows: Vec<_> = library
            .history()
            .into_iter()
            .filter(|r| r["kind"] == "lecture_reset")
            .map(|r| r["ts"].clone())
            .collect();
        assert_eq!(
            rows,
            [json!("2033-03-03T03:03:03Z"), json!("2034-04-04T04:04:04Z")]
        );
    }
}

// --- the real worker and the real `uv` ----------------------------------------------------------

#[test]
fn the_first_real_call_syncs_the_environment_once_and_no_provider_cli_runs() {
    let home = Home::new();
    let library = home.library();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    assert!(!bridge.is_synced());
    for _ in 0..2 {
        let shown = bridge
            .run_json(&args(&["library-show", "--root", &library.root()]), PROMPT)
            .unwrap();
        assert_eq!(shown["present"], false);
    }
    assert!(bridge.is_synced());
    assert!(home.cli_calls().is_empty(), "{:?}", home.cli_calls());
}

#[test]
fn pool_real_python_serve_ten_concurrent() {
    let home = Home::new();
    let library = home.library();
    let bridge = PythonBridge::for_test(&home.home);
    let handles: Vec<_> = (0..10)
        .map(|_| {
            let bridge = bridge.clone();
            let root = library.root();
            std::thread::spawn(move || {
                bridge
                    .run_json(&args(&["library-show", "--root", &root]), PROMPT)
                    .unwrap()
            })
        })
        .collect();
    for handle in handles {
        let value = handle.join().unwrap();
        assert!(value.get("present").is_some(), "{value}");
    }
    assert!(bridge.has_serve_worker(), "the calls went to the server");
    assert_eq!(bridge.slot_counts().high_water, 0, "none ran as a one-shot");
    bridge.shutdown();
    assert!(!bridge.has_serve_worker());
    assert!(home.cli_calls().is_empty());
}
