//! The event backlog: what Core keeps while nobody draws, and what it does once the window is
//! gone.

mod common;

use std::sync::Arc;

use arbor_core::backlog::{EventBacklog, MAX_PROGRESS_LINES};
use arbor_core::events::{
    ChatLine, CoreEvent, EventSink, JobId, JobStart, JobStatus, JobTrigger, ThreadId, WorkerEvent,
};

fn line(n: u64) -> WorkerEvent {
    WorkerEvent::Planned {
        ts: None,
        total: Some(n),
        extra: Default::default(),
    }
}

fn progress(job: Option<&str>, root: &str, n: u64) -> CoreEvent {
    CoreEvent::Progress {
        job: job.map(JobId::from),
        root: root.into(),
        line: line(n),
    }
}

fn numbers(events: &[CoreEvent], job: Option<&str>) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Progress {
                job: j,
                line: WorkerEvent::Planned { total: Some(n), .. },
                ..
            } if j.as_ref().map(|j| j.as_str()) == job => Some(*n),
            _ => None,
        })
        .collect()
}

fn delta(thread: &str, text: &str) -> CoreEvent {
    CoreEvent::ChatDelta {
        thread: thread.into(),
        text: text.into(),
    }
}

fn answer() -> ChatLine {
    ChatLine {
        ts: None,
        role: "assistant".into(),
        mode: None,
        content: Some("done".into()),
        supported: Some(true),
        citations: None,
        extra: Default::default(),
    }
}

fn started(job: &str) -> CoreEvent {
    CoreEvent::JobStarted(JobStart {
        job: job.into(),
        root: "/lib".into(),
        course: None,
        kind: "update".into(),
        trigger: JobTrigger::Manual,
    })
}

#[test]
fn undrained_progress_keeps_the_newest_5000_lines_of_each_job() {
    let backlog = EventBacklog::new();
    for n in 0..5_003 {
        backlog.send(progress(Some("a"), "/lib", n));
        if n < 10 {
            backlog.send(progress(Some("b"), "/lib", 1_000_000 + n));
        }
    }
    let events = backlog.drain();
    let a = numbers(&events, Some("a"));
    assert_eq!(a.len(), MAX_PROGRESS_LINES);
    assert_eq!(
        a,
        (3..5_003).collect::<Vec<_>>(),
        "the oldest three are dropped, the rest in order"
    );
    assert_eq!(
        numbers(&events, Some("b")),
        (1_000_000..1_000_010).collect::<Vec<_>>()
    );
    assert_eq!(MAX_PROGRESS_LINES, 5_000);
}

#[test]
fn lines_of_no_job_are_capped_per_library() {
    let backlog = EventBacklog::new();
    for n in 0..5_001 {
        backlog.send(progress(None, "/one", n));
        backlog.send(progress(None, "/two", 100_000 + n));
    }
    let events = backlog.drain();
    let one: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Progress {
                root,
                line: WorkerEvent::Planned { total: Some(n), .. },
                ..
            } if root.as_os_str() == "/one" => Some(*n),
            _ => None,
        })
        .collect();
    assert_eq!(one, (1..5_001).collect::<Vec<_>>());
    assert_eq!(events.len(), 10_000);
}

#[test]
fn nothing_but_progress_is_ever_dropped() {
    let backlog = EventBacklog::new();
    let mut expected = Vec::new();
    for n in 0..6_000u64 {
        let ev = match n % 5 {
            0 => started(&n.to_string()),
            1 => CoreEvent::FilesChanged {
                root: format!("/lib{n}").into(),
            },
            2 => CoreEvent::GradeDropped {
                message: n.to_string(),
            },
            3 => CoreEvent::JobFinished {
                job: n.to_string().into(),
                status: JobStatus::Succeeded,
                summary: String::new(),
                operation: "update".into(),
                root: "/lib".into(),
                course: None,
            },
            _ => CoreEvent::ChatFailed {
                thread: "t".into(),
                message: n.to_string(),
            },
        };
        expected.push(ev.clone());
        backlog.send(ev);
        backlog.send(progress(Some("busy"), "/lib", n));
    }
    let kept: Vec<CoreEvent> = backlog
        .drain()
        .into_iter()
        .filter(|e| !matches!(e, CoreEvent::Progress { .. }))
        .collect();
    assert_eq!(kept, expected);
}

#[test]
fn undrained_deltas_of_a_thread_join_into_one_where_the_first_was() {
    let backlog = EventBacklog::new();
    backlog.send(CoreEvent::ChatRetrieved { thread: "x".into() });
    backlog.send(delta("x", "Hel"));
    backlog.send(delta("y", "one "));
    backlog.send(delta("x", "lo, "));
    backlog.send(started("1"));
    backlog.send(delta("x", "world"));
    backlog.send(delta("y", "two"));
    backlog.send(CoreEvent::ChatDone {
        thread: "x".into(),
        answer: answer(),
    });
    assert_eq!(
        backlog.drain(),
        vec![
            CoreEvent::ChatRetrieved { thread: "x".into() },
            delta("x", "Hello, world"),
            delta("y", "one two"),
            started("1"),
            CoreEvent::ChatDone {
                thread: "x".into(),
                answer: answer()
            },
        ]
    );
}

#[test]
fn a_delta_after_a_threads_done_or_failure_starts_a_new_one() {
    let backlog = EventBacklog::new();
    backlog.send(delta("x", "first "));
    backlog.send(CoreEvent::ChatDone {
        thread: "x".into(),
        answer: answer(),
    });
    backlog.send(delta("x", "second "));
    backlog.send(delta("x", "answer"));
    backlog.send(CoreEvent::ChatFailed {
        thread: "x".into(),
        message: "boom".into(),
    });
    backlog.send(delta("x", "third"));
    assert_eq!(
        backlog.drain(),
        vec![
            delta("x", "first "),
            CoreEvent::ChatDone {
                thread: "x".into(),
                answer: answer()
            },
            delta("x", "second answer"),
            CoreEvent::ChatFailed {
                thread: "x".into(),
                message: "boom".into()
            },
            delta("x", "third"),
        ]
    );
}

/// A retrieval is the start of an answer, so text sent before it belongs to an earlier one.
#[test]
fn a_delta_after_a_retrieval_does_not_join_the_text_before_it() {
    let backlog = EventBacklog::new();
    let events = vec![
        delta("x", "before"),
        CoreEvent::ChatRetrieved { thread: "x".into() },
        delta("x", "after"),
    ];
    for event in &events {
        backlog.send(event.clone());
    }
    assert_eq!(backlog.drain(), events);
}

#[test]
fn draining_empties_the_backlog_and_starts_the_counts_again() {
    let backlog = EventBacklog::new();
    for n in 0..MAX_PROGRESS_LINES as u64 {
        backlog.send(progress(Some("a"), "/lib", n));
    }
    backlog.send(delta("x", "a"));
    assert_eq!(backlog.drain().len(), MAX_PROGRESS_LINES + 1);
    assert!(backlog.drain().is_empty());
    for n in 0..MAX_PROGRESS_LINES as u64 {
        backlog.send(progress(Some("a"), "/lib", n));
    }
    backlog.send(delta("x", "b"));
    let events = backlog.drain();
    assert_eq!(numbers(&events, Some("a")).len(), MAX_PROGRESS_LINES);
    assert_eq!(
        events.last(),
        Some(&delta("x", "b")),
        "the delta of the new run is not joined to the old one"
    );
}

#[test]
fn senders_on_many_threads_lose_nothing_but_the_oldest_lines() {
    let backlog = Arc::new(EventBacklog::new());
    let threads: Vec<_> = (0..4u64)
        .map(|t| {
            let backlog = Arc::clone(&backlog);
            std::thread::spawn(move || {
                for n in 0..2_000u64 {
                    backlog.send(progress(Some("shared"), "/lib", t * 10_000 + n));
                    backlog.send(delta(&format!("thread-{t}"), "d"));
                    backlog.send(CoreEvent::FilesChanged {
                        root: format!("/{t}/{n}").into(),
                    });
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let events = backlog.drain();
    let lines = numbers(&events, Some("shared"));
    assert_eq!(lines.len(), MAX_PROGRESS_LINES);
    for t in 0..4u64 {
        let own: Vec<u64> = lines.iter().copied().filter(|n| n / 10_000 == t).collect();
        assert!(
            own.windows(2).all(|w| w[0] < w[1]),
            "one sender's lines stay in order"
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CoreEvent::FilesChanged { .. }))
            .count(),
        8_000
    );
    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::ChatDelta { thread, text } => {
                Some((thread.as_str().to_string(), text.len()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 4, "one joined delta per thread");
    assert!(deltas.iter().all(|(_, len)| *len == 2_000));
}

/// Ids, paths and text as the backlog keys and joins them.
#[test]
fn awkward_ids_paths_and_text_do_not_mix_up_keys_or_texts() {
    let ids = [
        "",
        "0",
        "-1",
        "not-a-uuid",
        "../x",
        "id with space",
        "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
    ];
    let paths = [
        "",
        " ",
        "a b/c d.txt",
        "./../x",
        "/abs/path",
        "~",
        "x/",
        ".hidden",
        "-rf",
        "a'b\"c",
        "a\nb",
        "名前.txt",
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

    let backlog = EventBacklog::new();
    for id in ids {
        for n in 0..3 {
            backlog.send(progress(Some(id), "/lib", n));
        }
    }
    for path in paths {
        for n in 0..3 {
            backlog.send(progress(None, path, n));
        }
    }
    for id in ids {
        for text in texts {
            backlog.send(delta(id, text));
        }
    }
    let events = backlog.drain();
    for id in ids {
        assert_eq!(numbers(&events, Some(id)), vec![0, 1, 2], "job id {id:?}");
    }
    for path in paths {
        let found = events
            .iter()
            .filter(|e| matches!(e, CoreEvent::Progress { job: None, root, .. } if root.as_os_str() == path))
            .count();
        assert_eq!(found, 3, "library {path:?}");
    }
    let joined = texts.concat();
    for id in ids {
        let own: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                CoreEvent::ChatDelta { thread, text } if thread == &ThreadId::from(id) => {
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(own, vec![&joined], "thread id {id:?}");
    }
}

#[test]
fn unreadable_worker_lines_reach_the_sink_as_other_and_known_ones_stay_typed() {
    let backlog = EventBacklog::new();
    for raw in [
        r#"{"type":"run_done","processed":2}"#,
        r#"{"type":"never_heard_of_it","x":1}"#,
        "plain text",
    ] {
        backlog.send(CoreEvent::Progress {
            job: Some("1".into()),
            root: "/lib".into(),
            line: WorkerEvent::parse(raw),
        });
    }
    let lines: Vec<WorkerEvent> = backlog
        .drain()
        .into_iter()
        .filter_map(|e| match e {
            CoreEvent::Progress { line, .. } => Some(line),
            _ => None,
        })
        .collect();
    assert!(matches!(
        lines[0],
        WorkerEvent::RunDone {
            processed: Some(2),
            ..
        }
    ));
    assert_eq!(
        lines[1].raw_line().unwrap(),
        r#"{"type":"never_heard_of_it","x":1}"#
    );
    assert_eq!(lines[2].raw_line().unwrap(), "plain text");
}

#[test]
fn once_the_window_is_gone_events_are_dropped_and_no_sender_waits() {
    let backlog = Arc::new(EventBacklog::new());
    backlog.send(started("queued before the window went"));
    backlog.close();
    assert!(
        backlog.drain().is_empty(),
        "what was queued goes with the window"
    );

    let senders: Vec<_> = (0..4)
        .map(|t| {
            let backlog = Arc::clone(&backlog);
            std::thread::spawn(move || {
                for n in 0..5_000u64 {
                    backlog.send(progress(Some("a"), "/lib", n));
                    backlog.send(delta(&format!("t{t}"), "x"));
                    backlog.send(CoreEvent::GradeDropped {
                        message: "m".into(),
                    });
                }
            })
        })
        .collect();
    for s in senders {
        s.join().expect("send neither blocks nor panics");
    }
    assert!(backlog.drain().is_empty());
}
