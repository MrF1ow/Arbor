//! The types Core and the app share: events, errors, secrets, the clock, timings, the config.

mod common;

use std::sync::Arc;
use std::time::Duration;

use arbor_core::events::{
    ChatLine, DictationEvent, JobId, JobStart, JobStatus, JobTrigger, SyncState, SyncStateRow,
    ThreadId, UpdatePlan, WorkerEvent,
};
use arbor_core::secrets::{validate_account, validate_secret};
use arbor_core::{
    ApiError, Clock, ErrorKind, MainThread, MemorySecretStore, SecretError, SecretStore,
    SystemClock, Timings, QUIT_GRACE,
};
use serde_json::{json, Value};

use common::{CollectSink, Scratch};

/// The committed list of progress-line names: `(worker's, Core's own)`.
fn listed_names() -> (Vec<String>, Vec<String>) {
    let list = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/worker_event_names.txt"),
    )
    .expect("the committed list of names");
    let (mut worker, mut core) = (Vec::new(), Vec::new());
    for line in list
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        match line.split_once(' ') {
            Some(("worker", name)) => worker.push(name.to_string()),
            Some(("core", name)) => core.push(name.to_string()),
            _ => panic!(
                "a line of the list that is neither `worker <name>` nor `core <name>`: {line}"
            ),
        }
    }
    (worker, core)
}

#[test]
fn every_worker_event_name_parses_as_its_own_variant() {
    let (worker, core) = listed_names();
    assert!(worker.len() >= 41, "{worker:?}");
    for name in worker.iter().chain(&core) {
        let line = format!(r#"{{"type":"{name}","ts":"2026-12-23T10:00:00+00:00"}}"#);
        let event = WorkerEvent::parse(&line);
        assert!(
            !matches!(event, WorkerEvent::Other(_)),
            "{name} should be a known variant, got {event:?}"
        );
        // The variant's name is the event's name in CamelCase.
        let variant = format!("{event:?}");
        let camel: String = name
            .split('_')
            .map(|w| w[..1].to_uppercase() + &w[1..])
            .collect();
        assert!(variant.starts_with(&camel), "{name} parsed as {variant}");
    }
}

/// Every `.emit("<name>"` call under `dir`'s `.py` files, and each `.emit(` whose first argument
/// isn't a string literal (its name can't be read here).
fn emitted_names(
    dir: &std::path::Path,
    names: &mut std::collections::BTreeSet<String>,
    dynamic: &mut Vec<String>,
) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            emitted_names(&path, names, dynamic);
        } else if path.extension().is_some_and(|e| e == "py") {
            let source = std::fs::read_to_string(&path).unwrap();
            for (at, call) in source.match_indices(".emit(") {
                let rest = source[at + call.len()..].trim_start();
                match rest.chars().next() {
                    Some(quote @ ('"' | '\'')) => {
                        let name: String = rest[1..].chars().take_while(|c| *c != quote).collect();
                        names.insert(name);
                    }
                    _ => dynamic.push(format!(
                        "{}: {}",
                        path.display(),
                        rest.chars().take(40).collect::<String>()
                    )),
                }
            }
        }
    }
}

/// The worker can write a progress line Core has no variant for only if the committed list is
/// out of date, so it is compared with what the worker's Python sources emit, both ways. The
/// sources must be there: a change that removes or moves `python/` has to change this test too.
#[test]
fn the_committed_names_are_what_the_worker_sources_emit() {
    let sources =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/src/arbor_worker");
    let (worker, _) = listed_names();
    assert!(
        sources.is_dir(),
        "the worker's sources are not at {}: check out the whole tree, or, if python/ was moved \
         or removed, change this test to read the event names from where they are now",
        sources.display()
    );
    let (mut emitted, mut dynamic) = (Default::default(), Vec::new());
    emitted_names(&sources, &mut emitted, &mut dynamic);
    assert!(
        dynamic.is_empty(),
        "an emit() whose name can't be read: {dynamic:?}"
    );
    assert!(
        emitted.len() >= 41,
        "found the worker's emit calls: {emitted:?}"
    );
    let listed: std::collections::BTreeSet<String> = worker.into_iter().collect();
    let new: Vec<_> = emitted.difference(&listed).collect();
    let gone: Vec<_> = listed.difference(&emitted).collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "the worker emits {new:?} that tests/data/worker_event_names.txt lacks (add a WorkerEvent \
         variant and the name), and the list names {gone:?} that it no longer emits"
    );
}

/// `kind` and `exit_code`, which the worker adds to a failure that came from a provider.
fn failure(event: &WorkerEvent) -> Option<(Option<&str>, Option<i64>)> {
    use WorkerEvent::*;
    match event {
        Error {
            kind, exit_code, ..
        }
        | SourceFailed {
            kind, exit_code, ..
        }
        | SkillFailed {
            kind, exit_code, ..
        }
        | CourseSynthesisFailed {
            kind, exit_code, ..
        }
        | ChunkFailed {
            kind, exit_code, ..
        }
        | SynthesisFailed {
            kind, exit_code, ..
        } => Some((kind.as_deref(), *exit_code)),
        _ => None,
    }
}

#[test]
fn a_provider_failure_keeps_its_kind_and_exit_code_on_every_event_that_has_them() {
    let failures = [
        r#"{"type":"error","ts":"t","message":"Codex is rate limited (HTTP 429).","kind":"rate_limited","exit_code":1}"#,
        r#"{"type":"source_failed","ts":"t","course_dir":"A","source":"a.pdf","message":"m","kind":"quota","exit_code":2}"#,
        r#"{"type":"skill_failed","ts":"t","course":"A","skill":"quiz","message":"m","kind":"auth","exit_code":3}"#,
        r#"{"type":"course_synthesis_failed","ts":"t","course_dir":"A","code":"x","message":"m","kind":"cli_usage","exit_code":4}"#,
        r#"{"type":"chunk_failed","ts":"t","course_dir":"A","chunk_id":1,"page_start":1,"page_end":2,"code":"x","message":"m","kind":"unknown","exit_code":5}"#,
        r#"{"type":"synthesis_failed","ts":"t","course_dir":"A","code":"x","message":"m","kind":"cancelled","exit_code":6}"#,
    ];
    for (n, line) in failures.iter().enumerate() {
        let event = WorkerEvent::parse(line);
        let (kind, exit_code) = failure(&event).unwrap_or_else(|| panic!("{line} gave {event:?}"));
        let wanted: Value = serde_json::from_str(line).unwrap();
        assert_eq!(kind, wanted["kind"].as_str(), "{line}");
        assert_eq!(exit_code, Some(n as i64 + 1), "{line}");
        assert!(
            event.extra().unwrap().is_empty(),
            "nothing is left over: {event:?}"
        );
    }
    // A failure with no provider behind it carries neither.
    let plain = WorkerEvent::parse(r#"{"type":"error","ts":"t","message":"no model"}"#);
    assert_eq!(failure(&plain), Some((None, None)));
}

#[test]
fn a_flashcards_or_quiz_run_keeps_the_ids_it_added() {
    let done = WorkerEvent::parse(
        r#"{"type":"skill_done","ts":"t","course":"A","skill":"quiz","file":"study/quiz.json","added_ids":["q1","q2"]}"#,
    );
    let WorkerEvent::SkillDone {
        added_ids, extra, ..
    } = done
    else {
        panic!("not skill_done");
    };
    assert_eq!(added_ids, Some(vec!["q1".to_string(), "q2".to_string()]));
    assert!(extra.is_empty());
}

#[test]
fn the_sync_commit_skip_and_exit_lines_have_variants_with_their_fields() {
    let line = |s: &str| WorkerEvent::parse(s);
    assert!(matches!(
        line(r#"{"type":"sync_conflict","ts":"t","files":["A/course.md","B/x.md"],"message":"Sync conflict in: A/course.md, B/x.md"}"#),
        WorkerEvent::SyncConflict { files: Some(f), message: Some(m), extra, .. }
            if f == ["A/course.md", "B/x.md"] && m.starts_with("Sync conflict in") && extra.is_empty()
    ));
    assert!(matches!(
        line(r#"{"type":"sync_done","ts":"t","action":"pushed","commit":"abc"}"#),
        WorkerEvent::SyncDone { action: Some(a), commit: Some(c), .. } if a == "pushed" && c == "abc"
    ));
    // The commit can be null.
    assert!(matches!(
        line(r#"{"type":"sync_done","ts":"t","action":"pulled","commit":null}"#),
        WorkerEvent::SyncDone {
            action: Some(_),
            commit: None,
            ..
        }
    ));
    assert!(matches!(
        line(r#"{"type":"sync_deferred","ts":"t","message":"Sync will run when this library's jobs finish."}"#),
        WorkerEvent::SyncDeferred { message: Some(m), .. } if m.starts_with("Sync will run")
    ));
    assert!(matches!(
        line(r#"{"type":"commit_paths","ts":"t","paths":["A/x.md"]}"#),
        WorkerEvent::CommitPaths { paths: Some(p), .. } if p == ["A/x.md"]
    ));
    assert!(matches!(
        line(r#"{"type":"skipped_already_digested","ts":"t","paths":["A/x.pdf"]}"#),
        WorkerEvent::SkippedAlreadyDigested { paths: Some(p), .. } if p == ["A/x.pdf"]
    ));
    // Core writes this one itself, with no `ts`.
    assert!(matches!(
        line(r#"{"type":"worker_exit","code":1}"#),
        WorkerEvent::WorkerExit {
            ts: None,
            code: Some(1),
            ..
        }
    ));
}

#[test]
fn a_field_no_variant_names_is_kept_in_the_line_it_came_with() {
    let (worker, core) = listed_names();
    for name in worker.iter().chain(&core) {
        let line =
            format!(r#"{{"type":"{name}","ts":"t","zz_newer":{{"deep":[1,2]}},"aa_newest":"x"}}"#);
        let event = WorkerEvent::parse(&line);
        let extra = event
            .extra()
            .unwrap_or_else(|| panic!("{name} gave {event:?}"));
        assert_eq!(
            extra.keys().collect::<Vec<_>>(),
            ["zz_newer", "aa_newest"],
            "{name}: unknown fields stay, in the order they came"
        );
        assert_eq!(extra["zz_newer"], json!({"deep": [1, 2]}), "{name}");
    }
}

#[test]
fn a_line_core_cannot_read_comes_back_with_its_keys_in_the_order_they_came() {
    let line = r#"{"type":"zz_new","b":1,"a":2,"nested":{"y":1,"x":2}}"#;
    let event = WorkerEvent::parse(line);
    assert!(matches!(event, WorkerEvent::Other(_)));
    assert_eq!(event.raw_line().as_deref(), Some(line));
    // A known type whose field has the wrong type is an unreadable line too, order kept.
    let bad = r#"{"type":"planned","total":"three","b":1,"a":2}"#;
    assert_eq!(WorkerEvent::parse(bad).raw_line().as_deref(), Some(bad));
}

#[test]
fn known_worker_lines_carry_their_fields() {
    let planned = WorkerEvent::parse(r#"{"type":"planned","total":3,"ts":"t"}"#);
    assert_eq!(
        planned,
        WorkerEvent::Planned {
            ts: Some("t".into()),
            total: Some(3),
            extra: Default::default(),
        }
    );
    let source = WorkerEvent::parse(
        r#"{"type":"source_started","course_dir":"Bio","source":"Bio/a.pdf","ranges":[[1,4],[7,9]],"index":2,"total":5}"#,
    );
    assert_eq!(
        source,
        WorkerEvent::SourceStarted {
            ts: None,
            course_dir: Some("Bio".into()),
            source: Some("Bio/a.pdf".into()),
            ranges: Some(vec![(1, 4), (7, 9)]),
            index: Some(2),
            total: Some(5),
            extra: Default::default(),
        }
    );
    let done = WorkerEvent::parse(
        r#"{"type":"chat_done","mode":"ask","supported":true,"markdown":"Hi","citations":[{"digest_path":"Bio/digests/a.md","heading_id":"h","page_range":"3-4","extra":1}]}"#,
    );
    let WorkerEvent::ChatDone {
        markdown,
        citations,
        supported,
        ..
    } = done
    else {
        panic!("not chat_done");
    };
    assert_eq!(markdown.as_deref(), Some("Hi"));
    assert_eq!(supported, Some(true));
    let citation = &citations.unwrap()[0];
    assert_eq!(citation.digest_path.as_deref(), Some("Bio/digests/a.md"));
    assert_eq!(citation.extra["extra"], json!(1));
}

#[test]
fn a_line_core_cannot_read_arrives_as_other_with_its_raw_text() {
    let lines = [
        r#"{"type":"custom_unknown","message":"hello"}"#,
        r#"{"type":"planned","total":"three"}"#,
        r#"{"type":"source_started","ranges":[1,2]}"#,
        "not json at all",
        r#""a json string""#,
        "[1,2,3]",
        "42",
        r#"{"no_type":true}"#,
        "",
    ];
    for line in lines {
        let event = WorkerEvent::parse(line);
        assert!(
            matches!(event, WorkerEvent::Other(_)),
            "{line:?} gave {event:?}"
        );
        let raw = event.raw_line().expect("an Other line has its raw text");
        if serde_json::from_str::<Value>(line).map_or(true, |v| v.is_string()) {
            assert_eq!(
                raw, line,
                "text that isn't a JSON object comes back as it came"
            );
        } else {
            assert_eq!(
                serde_json::from_str::<Value>(&raw).unwrap(),
                serde_json::from_str::<Value>(line).unwrap()
            );
        }
    }
    assert_eq!(
        WorkerEvent::parse(r#"{"type":"run_done"}"#).raw_line(),
        None
    );
}

/// The printed numbers, where a worker line holds a count.
#[test]
fn printed_numbers_in_a_count_field_are_read_or_refused() {
    // (printed value, the `total` it gives; `None` means the line isn't a `planned` event)
    let table: [(&str, Option<u64>); 13] = [
        ("", None),
        ("0", Some(0)),
        ("-0", None),
        ("-1", None),
        ("007", None),
        (" 7 ", Some(7)),
        ("0.1", None),
        ("1,5", None),
        ("1e9", None),
        ("9007199254740993", Some(9_007_199_254_740_993)),
        ("NaN", None),
        ("Infinity", None),
        ("٣", None),
    ];
    for (printed, expected) in table {
        let line = format!(r#"{{"type":"planned","total":{printed}}}"#);
        match (WorkerEvent::parse(&line), expected) {
            (WorkerEvent::Planned { total, .. }, Some(n)) => {
                assert_eq!(total, Some(n), "{printed}")
            }
            (WorkerEvent::Other(_), None) => {}
            (other, _) => panic!("{printed:?} gave {other:?}, expected total {expected:?}"),
        }
    }
}

#[test]
fn chat_line_and_update_plan_keep_fields_they_do_not_know() {
    let stored = json!({
        "ts": "2026-12-23T10:00:00Z", "role": "assistant", "mode": "ask", "content": "Hi",
        "supported": true,
        "citations": [{"digest_path": "a.md", "heading_id": "h", "newer": [1, 2]}],
        "from_a_newer_arbor": {"deep": ["x"]},
    });
    let line: ChatLine = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(line.extra["from_a_newer_arbor"], json!({"deep": ["x"]}));
    assert_eq!(serde_json::to_value(&line).unwrap(), stored);

    let bare: ChatLine = serde_json::from_value(json!({"role": "user"})).unwrap();
    assert_eq!(
        serde_json::to_value(&bare).unwrap(),
        json!({"role": "user"})
    );
    assert!(serde_json::from_value::<ChatLine>(json!({"content": "no role"})).is_err());

    let plan = json!({
        "pending": [{
            "path": "Bio/a.pdf", "course": "Bio", "source_type": "pdf", "page_count": 12,
            "suggested_ranges": [[1, 12]], "alignment_status": "aligned",
            "previously_digested": false, "content_status": null, "future_field": true,
        }],
        "synthesis_pending": ["Bio"],
        "plan_version": 3,
    });
    let parsed: UpdatePlan = serde_json::from_value(plan.clone()).unwrap();
    assert_eq!(parsed.pending[0].extra["future_field"], json!(true));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), plan);
    let old: UpdatePlan = serde_json::from_value(json!({"pending": []})).unwrap();
    assert!(old.synthesis_pending.is_empty());
}

/// The printed ids and text that go into a stored chat line and come back.
#[test]
fn awkward_ids_and_text_survive_a_stored_chat_line() {
    let ids = [
        "",
        "0",
        "-1",
        "not-a-uuid",
        "../x",
        "id with space",
        "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
    ];
    let long = "x".repeat(10_000);
    let texts = [
        "",
        " ",
        "a\nb",
        "tab\there",
        "a\u{0}b",
        "👩‍👩‍👧",
        "אבג",
        "<script>",
        "'; --",
        long.as_str(),
    ];
    for text in texts {
        let line = ChatLine {
            ts: None,
            role: "assistant".into(),
            mode: None,
            content: Some(text.into()),
            supported: None,
            citations: None,
            extra: Default::default(),
        };
        let stored = serde_json::to_string(&line).unwrap();
        assert!(!stored.contains('\n'), "a stored line is one line");
        assert_eq!(serde_json::from_str::<ChatLine>(&stored).unwrap(), line);
    }
    for id in ids {
        let stored = serde_json::to_string(&(JobId::from(id), ThreadId::from(id))).unwrap();
        assert_eq!(
            stored,
            format!("[{0},{0}]", serde_json::to_string(id).unwrap())
        );
        let back: (JobId, ThreadId) = serde_json::from_str(&stored).unwrap();
        assert_eq!((back.0.as_str(), back.1.as_str()), (id, id));
    }
}

#[test]
fn payloads_have_the_fields_the_ui_reads() {
    let start = JobStart {
        job: "17".into(),
        root: "/lib".into(),
        course: Some("Bio".into()),
        kind: "update".into(),
        trigger: JobTrigger::Watch,
    };
    assert_eq!(serde_json::to_value(start.trigger).unwrap(), json!("watch"));
    assert_eq!(
        serde_json::to_value(JobStatus::Succeeded).unwrap(),
        json!("succeeded")
    );
    let row = SyncStateRow {
        root: "/lib".into(),
        state: SyncState::Conflict,
        running: 2,
    };
    assert_eq!(serde_json::to_value(row.state).unwrap(), json!("conflict"));
    assert_eq!(
        serde_json::to_value(DictationEvent::Error {
            code: "x".into(),
            message: "y".into()
        })
        .unwrap(),
        json!({"kind": "error", "code": "x", "message": "y"})
    );
    assert_eq!(
        serde_json::to_value(DictationEvent::Listening).unwrap(),
        json!({"kind": "listening"})
    );
}

#[test]
fn api_error_keeps_its_kind_and_shows_its_message() {
    let table = [
        (ApiError::invalid("a"), ErrorKind::Invalid),
        (ApiError::not_found("a"), ErrorKind::NotFound),
        (ApiError::busy("a"), ErrorKind::Busy),
        (ApiError::auth("a"), ErrorKind::Auth),
        (ApiError::provider("a"), ErrorKind::Provider),
        (ApiError::io("a"), ErrorKind::Io),
        (ApiError::cancelled("a"), ErrorKind::Cancelled),
    ];
    for (error, kind) in table {
        assert_eq!(error.kind, kind);
        assert_eq!(error.to_string(), "a");
    }
}

#[test]
fn the_memory_secret_store_works_like_the_keychain_one() {
    let store = MemorySecretStore::new();
    assert_eq!(store.get("openai_api"), Ok(None));
    store.set("openai_api", "sk-1").unwrap();
    assert_eq!(store.get("openai_api"), Ok(Some("sk-1".into())));
    store.delete("openai_api").unwrap();
    store.delete("openai_api").unwrap();
    assert_eq!(store.get("openai_api"), Ok(None));

    assert_eq!(
        store.set("other", "x"),
        Err(SecretError::Other("invalid secret account".into()))
    );
    assert_eq!(
        store.get("other"),
        Err(SecretError::Other("invalid secret account".into()))
    );
    assert_eq!(
        store.set("openai_api", "  \n"),
        Err(SecretError::Other("secret must not be empty".into()))
    );
    assert_eq!(validate_account("anthropic_api"), Ok(()));
    assert_eq!(validate_secret("k"), Ok(()));

    store.set("anthropic_api", "sk-2").unwrap();
    store.deny(true);
    assert_eq!(store.get("anthropic_api"), Err(SecretError::Denied));
    assert_eq!(store.set("anthropic_api", "x"), Err(SecretError::Denied));
    assert_eq!(store.delete("anthropic_api"), Err(SecretError::Denied));
    store.deny(false);
    assert_eq!(store.get("anthropic_api"), Ok(Some("sk-2".into())));
}

#[test]
fn timings_default_is_the_old_apps_waits() {
    let t = Timings::default();
    let s = Duration::from_secs;
    assert_eq!(t.watch_debounce, s(3));
    assert_eq!(t.watch_expiry, s(12));
    assert_eq!(t.watch_ignore, s(5));
    assert_eq!(t.grade_retry, [s(1), s(5), s(30)]);
    assert_eq!(t.follow_up_limit, s(60));
    assert_eq!(t.auto_name_retry, s(5));
    assert_eq!(t.auth_refresh, s(60));
    assert_eq!(t.git_deadline, s(120));
    assert_eq!(t.quit_ceiling, s(135));
    assert_eq!(t.dictation_auto_stop, s(120));
    assert_eq!(t.dictation_final_wait, s(3));
}

/// What the app gives a quit: ten seconds for jobs and chats to end by themselves, and the whole
/// quit held to 135 s, which is that grace, the longest `git` call and the time to kill what is
/// left. A commit that begins as the grace ends must be able to take its whole deadline.
#[test]
fn the_apps_quit_is_ten_seconds_of_grace_inside_a_ceiling_of_135_seconds() {
    assert_eq!(QUIT_GRACE, Duration::from_secs(10));
    let timings = Timings::default();
    assert_eq!(timings.quit_ceiling, Duration::from_secs(135));
    assert!(
        QUIT_GRACE + timings.git_deadline < timings.quit_ceiling,
        "a commit that begins when the grace ends must end before the ceiling"
    );
}

#[test]
fn fast_timings_are_milliseconds_and_never_zero() {
    let f = Timings::fast();
    let all = [
        f.watch_debounce,
        f.watch_expiry,
        f.watch_ignore,
        f.grade_retry[0],
        f.grade_retry[1],
        f.grade_retry[2],
        f.follow_up_limit,
        f.auto_name_retry,
        f.auth_refresh,
        f.git_deadline,
        f.quit_ceiling,
        f.dictation_auto_stop,
        f.dictation_final_wait,
    ];
    for t in all {
        assert!(t > Duration::ZERO && t < Duration::from_secs(2), "{t:?}");
    }
    assert_eq!(
        f.grade_retry,
        [
            Duration::from_millis(10),
            Duration::from_millis(50),
            Duration::from_millis(300)
        ]
    );
    assert_eq!(f.quit_ceiling, Duration::from_millis(1350));
    assert_eq!(f.dictation_auto_stop, Duration::from_millis(1200));
    assert_eq!(f.dictation_final_wait, Duration::from_millis(30));
}

#[test]
fn main_thread_inline_runs_on_the_calling_thread() {
    let here = std::thread::current().id();
    let (tx, rx) = std::sync::mpsc::channel();
    MainThread::inline().run(Box::new(move || {
        tx.send(std::thread::current().id()).unwrap()
    }));
    assert_eq!(rx.try_recv().unwrap(), here);
}

#[test]
fn a_core_config_is_made_of_scratch_pieces_only() {
    let scratch = Scratch::new();
    let config = common::test_config(&scratch, Arc::new(CollectSink::default()));
    assert!(config.dirs.logs().starts_with(&scratch.root));
    assert!(config.dirs.data().starts_with(&scratch.root));
    assert!(config.block_remote_api);
    assert_eq!(
        config.python.test_home(),
        Some(scratch.decoy_home.as_path())
    );
    assert_eq!(config.clock.now(), common::fixed_time());
    assert!(SystemClock.now() > common::fixed_time());
}
