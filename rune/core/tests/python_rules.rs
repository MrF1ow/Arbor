//! What v0.6.3 decided about the worker's commands and output, as pure functions: how its
//! answer is read and its errors worded, its deadlines, which commands the `serve` worker takes,
//! and where `--now` goes.

mod common;

use std::time::Duration;

use arbor_core::python::parse::{parse_worker_json_output, stderr_tail};
use arbor_core::python::repo::{project_dir, project_missing, repo_dir};
use arbor_core::python::rules::{
    address_given, is_sync_call, library_of, serve_eligible, serve_request_is_write, with_now,
    worker_deadline,
};
use chrono::{TimeZone, Utc};
use common::{awkward, child_root, run_in_child, Scratch};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

#[test]
fn parse_worker_json_uses_the_last_json_line() {
    let value = parse_worker_json_output(
        "warning: downloading\n{\"authenticated\":false,\"reason\":\"not found\"}\nerror: exit 1\n",
        "",
        None,
    )
    .unwrap();
    assert_eq!(value["authenticated"], false);
    assert_eq!(value["reason"], "not found");
}

#[test]
fn parse_worker_json_reports_stderr_when_stdout_is_empty() {
    let err = parse_worker_json_output("", "failed to launch uv", None).unwrap_err();
    assert_eq!(
        err,
        "worker produced no output (stderr: failed to launch uv)"
    );
}

#[test]
fn parse_worker_json_startup_failure_includes_exit_and_stderr() {
    let err =
        parse_worker_json_output("", "Python shared library load failed", Some(255)).unwrap_err();
    assert_eq!(
        err,
        "worker failed to start (exit 255): Python shared library load failed"
    );
}

#[test]
fn parse_worker_json_startup_tail_does_not_split_a_char() {
    let stderr = format!("{}{}", "é", "a".repeat(599));
    assert_eq!(stderr.len(), 601);
    assert!(!stderr.is_char_boundary(1));
    let err = parse_worker_json_output("", &stderr, Some(255)).unwrap_err();
    assert!(err.starts_with("worker failed to start (exit 255): "));
    // The cut moved forward to the next character: 599 bytes are left, all of them `a`.
    assert_eq!(
        err,
        format!("worker failed to start (exit 255): {}", "a".repeat(599))
    );
    assert_eq!(stderr_tail(&stderr, 600), "a".repeat(599));
}

#[test]
fn a_last_line_that_is_not_json_is_reported_with_the_reason_and_the_line() {
    let err = parse_worker_json_output("not json at all\n", "", Some(1)).unwrap_err();
    assert!(err.starts_with("invalid worker json: expected "), "{err}");
    assert!(err.ends_with(": not json at all"), "{err}");
    // An earlier line that is JSON is the answer even when a later one isn't.
    let value = parse_worker_json_output("{\"a\":1}\ntrailing words\n", "", Some(1)).unwrap();
    assert_eq!(value["a"], 1);
    // Blank lines and spaces around a line are not what is read.
    let value = parse_worker_json_output("\n   {\"b\":2}   \n\n", "", None).unwrap();
    assert_eq!(value["b"], 2);
}

/// Text of every awkward kind comes through the worker's output without being changed.
#[test]
fn awkward_text_in_the_workers_json_comes_back_as_it_was_written() {
    for text in awkward::texts().into_iter().chain(awkward::paths()) {
        let line = serde_json::json!({ "value": text }).to_string();
        let value = parse_worker_json_output(&format!("{line}\n"), "", None).unwrap();
        assert_eq!(value["value"], text.as_str(), "{text:?}");
    }
}

#[test]
fn worker_deadline_mapping() {
    let secs = |parts: &[&str]| worker_deadline(&args(parts)).as_secs();
    assert_eq!(secs(&["usage"]), 20);
    assert_eq!(secs(&["check-auth"]), 15);
    assert_eq!(secs(&["list-models"]), 20);
    assert_eq!(secs(&["list-providers"]), 30);
    assert_eq!(secs(&["sync", "--root", "/k", "--show"]), 30);
    assert_eq!(secs(&["sync", "--root", "/k"]), 120);
    assert_eq!(secs(&["reindex"]), 300);
    assert_eq!(secs(&["rename-lecture"]), 120);
    assert_eq!(secs(&["replace-lecture"]), 120);
    assert_eq!(secs(&["split-source"]), 120);
    assert_eq!(secs(&["apply-auto-names"]), 300);
    assert_eq!(secs(&["skill-install"]), 300);
    assert_eq!(secs(&["skill-run"]), 300);
    assert_eq!(secs(&["library-show"]), 30);
    assert_eq!(secs(&["something-new"]), 30);
    assert_eq!(secs(&[]), 30);
    assert_eq!(
        worker_deadline(&args(&[
            "classify-import",
            "--root",
            "/k",
            "--course",
            "Bio",
            "--files-file",
            "/t/f.json"
        ])),
        Duration::from_secs(600)
    );
}

#[test]
fn skill_index_is_not_serve_eligible() {
    assert!(!serve_eligible(&args(&["skill-index", "--source", "/x"])));
}

#[test]
fn serve_eligible_matches_allow_list() {
    assert!(serve_eligible(&args(&["library-show", "--root", "/r"])));
    assert!(serve_eligible(&args(&["sync", "--root", "/r", "--show"])));
    assert!(!serve_eligible(&args(&["sync", "--root", "/r"])));
    assert!(serve_eligible(&args(&[
        "study-progress",
        "--root",
        "/r",
        "--course",
        "c",
        "due"
    ])));
    assert!(serve_eligible(&args(&["append-card", "--root", "/r"])));
    assert!(serve_eligible(&args(&["study-plan", "--root", "/r"])));
    assert!(serve_eligible(&args(&["list-models"])));
    assert!(!serve_eligible(&args(&["check-auth"])));
    assert!(!serve_eligible(&args(&[])));
    // Exactly six commands.
    let all = [
        "library-show",
        "study-progress",
        "study-plan",
        "append-card",
        "list-models",
        "sync",
    ];
    assert_eq!(
        all.iter()
            .filter(|c| serve_eligible(&args(&[c, "--show"])))
            .count(),
        6
    );
}

#[test]
fn serve_request_is_write_ignores_course_name_quiz() {
    assert!(!serve_request_is_write(&args(&[
        "study-progress",
        "--root",
        "/r",
        "--course",
        "quiz",
        "due"
    ])));
    assert!(serve_request_is_write(&args(&[
        "study-progress",
        "--root",
        "/r",
        "--course",
        "c",
        "grade",
        "--id",
        "1",
        "--result",
        "mastered",
    ])));
    assert!(serve_request_is_write(&args(&[
        "study-progress",
        "--root",
        "/r",
        "--course",
        "c",
        "quiz",
        "--id",
        "1",
        "--result",
        "wrong",
    ])));
    assert!(serve_request_is_write(&args(&[
        "append-card",
        "--root",
        "/r"
    ])));
    assert!(!serve_request_is_write(&args(&[
        "library-show",
        "--root",
        "/r"
    ])));
    assert!(!serve_request_is_write(&args(&["list-models"])));
}

fn at(h: u32, m: u32, s: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, h, m, s).unwrap() + chrono::Duration::milliseconds(789)
}

/// The commands that take `--now`, with it where the worker's parser takes it; every other
/// command, and an action that takes none, is passed as it is.
#[test]
fn now_goes_where_the_parser_takes_it_and_nowhere_else() {
    let now = at(10, 11, 12);
    let stamp = "2026-12-23T10:11:12Z";
    let progress = |action: &[&str]| {
        let mut parts = vec!["study-progress", "--root", "/r", "--course", "c"];
        parts.extend(action);
        args(&parts)
    };
    // study-progress: right after the action, for the five that take it.
    for action in ["due", "stats", "digest-stats"] {
        assert_eq!(
            with_now(&progress(&[action]), now),
            progress(&[action, "--now", stamp]),
            "{action}"
        );
    }
    assert_eq!(
        with_now(
            &progress(&["grade", "--id", "1", "--result", "mastered", "--heading"]),
            now
        ),
        progress(&[
            "grade",
            "--now",
            stamp,
            "--id",
            "1",
            "--result",
            "mastered",
            "--heading"
        ])
    );
    assert_eq!(
        with_now(
            &progress(&["quiz", "--id", "2", "--result", "correct"]),
            now
        ),
        progress(&["quiz", "--now", stamp, "--id", "2", "--result", "correct"])
    );
    // The two that take no --now.
    for action in ["show", "weak", "recommend", "overview"] {
        assert_eq!(
            with_now(&progress(&[action]), now),
            progress(&[action]),
            "{action}"
        );
    }
    // No action at all.
    assert_eq!(with_now(&progress(&[]), now), progress(&[]));
    // study-today and replace-lecture: at the end.
    assert_eq!(
        with_now(&args(&["study-today", "--root", "/r"]), now),
        args(&["study-today", "--root", "/r", "--now", stamp])
    );
    assert_eq!(
        with_now(
            &args(&[
                "replace-lecture",
                "--root",
                "/r",
                "--course",
                "c",
                "--digest",
                "d.md"
            ]),
            now
        ),
        args(&[
            "replace-lecture",
            "--root",
            "/r",
            "--course",
            "c",
            "--digest",
            "d.md",
            "--now",
            stamp
        ])
    );
    // Any other command.
    for other in [
        "library-show",
        "list-models",
        "sync",
        "update",
        "check-auth",
        "chat",
        "",
    ] {
        let given = args(&[other, "--root", "/r"]);
        assert_eq!(with_now(&given, now), given, "{other}");
    }
    assert_eq!(with_now(&[], now), Vec::<String>::new());
}

/// A caller's own `--now` is kept and no second one is added, wherever it is.
#[test]
fn a_callers_own_now_is_not_doubled() {
    let now = at(1, 2, 3);
    let own = [
        args(&[
            "study-today",
            "--root",
            "/r",
            "--now",
            "2020-01-01T00:00:00Z",
        ]),
        args(&["study-today", "--now=2020-01-01T00:00:00Z", "--root", "/r"]),
        args(&[
            "study-progress",
            "--root",
            "/r",
            "--course",
            "c",
            "due",
            "--now",
            "2020-01-01T00:00:00Z",
        ]),
        args(&[
            "replace-lecture",
            "--now",
            "2020-01-01T00:00:00Z",
            "--root",
            "/r",
        ]),
    ];
    for given in own {
        assert_eq!(with_now(&given, now), given);
    }
}

/// The time is in RFC 3339, in UTC with a `Z`, to the second.
#[test]
fn the_time_is_rfc_3339_in_utc_to_the_second() {
    for (h, m, s, text) in [
        (0, 0, 0, "2026-12-23T00:00:00Z"),
        (23, 59, 59, "2026-12-23T23:59:59Z"),
        (10, 11, 12, "2026-12-23T10:11:12Z"),
    ] {
        let got = with_now(&args(&["study-today", "--root", "/r"]), at(h, m, s));
        assert_eq!(got.last().unwrap(), text);
    }
}

/// Sub-arguments of every awkward kind are passed through the time rule unchanged.
#[test]
fn awkward_sub_arguments_pass_through_the_now_rule_unchanged() {
    let now = at(9, 9, 9);
    let mut values = awkward::all();
    values.extend(awkward::NUMBERS.iter().map(|n| n.to_string()));
    for value in values {
        for command in ["study-today", "replace-lecture", "library-show"] {
            let given = vec![command.to_string(), "--root".to_string(), value.clone()];
            let got = with_now(&given, now);
            assert_eq!(got[..3], given[..], "{command} {value:?}");
            assert!(got.len() == 3 || got.len() == 5);
        }
        let given = vec![
            "study-progress".to_string(),
            "--root".to_string(),
            value.clone(),
            "--course".to_string(),
            value.clone(),
            "due".to_string(),
        ];
        let got = with_now(&given, now);
        assert_eq!(got[..6], given[..], "{value:?}");
        assert_eq!(got[6], "--now");
    }
}

#[test]
fn the_repo_is_the_one_the_build_came_from_and_has_the_worker_project() {
    let repo = repo_dir(None);
    assert!(
        project_missing(&project_dir(&repo)).is_none(),
        "{} has no python/pyproject.toml",
        repo.display()
    );
    assert!(repo.join("python/pyproject.toml").is_file());
}

#[test]
fn an_explicit_repo_wins_and_a_missing_project_is_said_in_v063s_words() {
    let scratch = Scratch::new();
    let repo = repo_dir(Some(&scratch.root));
    assert_eq!(repo, scratch.root);
    let project = project_dir(&repo);
    assert_eq!(project, scratch.root.join("python"));
    let text = project_missing(&project).unwrap();
    assert_eq!(
        text,
        format!(
            "worker project not found at '{}'. Set ARBOR_REPO_DIR to the Arbor repo root (the folder that contains python/).",
            project.display()
        )
    );
    // A pyproject.toml is all that is asked for.
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("pyproject.toml"), "").unwrap();
    assert!(project_missing(&project).is_none());
}

/// What a child of this test binary finds for the repository when `ARBOR_REPO_DIR` is whatever
/// the parent gave it. A variable of this process is never set by a test: the parent sets it on
/// the child it starts.
#[test]
fn scenario_repo_from_the_environment() {
    if child_root().is_none() {
        return;
    }
    println!("repo={}", repo_dir(None).display());
}

#[test]
fn arbor_repo_dir_env_wins_over_walk() {
    let scratch = Scratch::new();
    let asked = scratch.root.join("somewhere-else");
    let text = |value: &str| {
        let out = run_in_child(
            "scenario_repo_from_the_environment",
            &scratch,
            &[("ARBOR_REPO_DIR", value)],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // The variable names the repository, whether or not it holds the worker.
    assert!(text(asked.to_str().unwrap()).contains(&format!("repo={}\n", asked.display())));
    // An empty one is as good as none: the repository the build came from.
    let built_from = repo_dir(None);
    assert!(text("").contains(&format!("repo={}\n", built_from.display())));
}

#[test]
fn a_quit_lets_a_commit_and_a_sync_finish_and_nothing_that_only_reads_or_can_run_again() {
    use arbor_core::python::rules::spared_at_quit;
    for spared in [
        args(&["commit-written", "--root", "/r", "--no-sync", "--", "a.md"]),
        args(&["sync", "--root", "/r"]),
        args(&["sync", "--root", "/r", "--if-enabled"]),
    ] {
        assert!(spared_at_quit(&spared), "{spared:?}");
    }
    for ended in [
        args(&["sync", "--show", "--root", "/r"]),
        args(&["sync", "--root", "/r", "--show"]),
        args(&["library-show", "--root", "/r"]),
        args(&["study-progress", "--root", "/r"]),
        args(&["update", "--root", "/r"]),
        args(&["generate"]),
        args(&["check-auth"]),
        args(&["list-models"]),
        args(&[]),
    ] {
        assert!(!spared_at_quit(&ended), "{ended:?}");
    }
}

#[test]
fn a_call_names_its_library_by_root_or_in_the_request_of_a_chat() {
    assert_eq!(
        library_of(
            &args(&["study-progress", "--root", "/lib", "--course", "c"]),
            None
        ),
        Some("/lib".to_string())
    );
    assert_eq!(
        library_of(&args(&["sync", "--root=/lib", "--show"]), None),
        Some("/lib".to_string())
    );
    assert_eq!(library_of(&args(&["list-models"]), None), None);
    assert_eq!(library_of(&args(&["sync", "--root"]), None), None);
    let request = br#"{"root": "/lib", "question": "q"}"#;
    assert_eq!(
        library_of(&args(&["chat"]), Some(request)),
        Some("/lib".to_string())
    );
    assert_eq!(library_of(&args(&["chat"]), Some(b"not json")), None);
    assert_eq!(library_of(&args(&["chat"]), Some(b"{}")), None);
    assert_eq!(library_of(&args(&["chat"]), None), None);
}

#[test]
fn only_a_sync_that_goes_to_the_remote_is_a_sync_call() {
    for sync in [
        args(&["sync", "--root", "/r"]),
        args(&["sync", "--root", "/r", "--if-enabled"]),
        args(&["sync-continue", "--root", "/r"]),
    ] {
        assert!(is_sync_call(&sync), "{sync:?}");
    }
    for other in [
        args(&["sync", "--root", "/r", "--show"]),
        args(&["sync", "--root", "/r", "--shared"]),
        args(&["sync", "--root", "/r", "--no-shared"]),
        args(&["sync", "--root", "/r", "--set-remote", "/x.git"]),
        args(&[
            "sync",
            "--root",
            "/r",
            "--set-remote=/x.git",
            "--if-enabled",
        ]),
        args(&["sync-abort", "--root", "/r"]),
        args(&["sync-resolve", "--root", "/r"]),
        args(&["commit-written", "--root", "/r"]),
        args(&["study-progress", "--root", "/r"]),
        args(&[]),
    ] {
        assert!(!is_sync_call(&other), "{other:?}");
    }
}

#[test]
fn the_address_a_call_gives_is_the_one_of_set_remote_and_join() {
    assert_eq!(
        address_given(&args(&["sync", "--root", "/r", "--set-remote", "../x.git"])),
        Some("../x.git")
    );
    assert_eq!(
        address_given(&args(&["sync", "--set-remote=../x.git", "--root", "/r"])),
        Some("../x.git")
    );
    assert_eq!(
        address_given(&args(&["library-join", "--url", "ext::x", "--dest", "/d"])),
        Some("ext::x")
    );
    assert_eq!(
        address_given(&args(&["library-join", "--url=-x", "--dest=/d"])),
        Some("-x")
    );
    assert_eq!(address_given(&args(&["library-join", "--url="])), Some(""));
    assert_eq!(address_given(&args(&["sync", "--root", "/r"])), None);
    assert_eq!(address_given(&args(&["sync", "--set-remote"])), None);
    // `--url` of another command is no address to judge.
    assert_eq!(address_given(&args(&["update", "--url", "ext::x"])), None);
}
