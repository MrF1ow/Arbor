//! The request the chat worker reads from its standard input, and the limit on the passage a
//! question may carry. The expected values are v0.6.3's: its `chat_worker_stdin_*` tests, and its
//! text for a request, which had the keys of every object in alphabetical order.

mod common;

use arbor_core::chat_request::{
    chat_request_text, chat_worker_stdin_payload, validate_chat_focus_text, ChatFocus,
    CHAT_FOCUS_TEXT_REJECT_CHARS,
};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use arbor_core::ErrorKind;
use serde_json::{json, Value};

fn payload(
    course: &str,
    question: &str,
    history: &[Value],
    digests: Option<&[String]>,
    focus: Option<&ChatFocus>,
) -> Value {
    chat_worker_stdin_payload(
        "/knowledge",
        course,
        question,
        "ask",
        "fake",
        "fake-model",
        history,
        digests,
        focus,
    )
}

#[test]
fn the_request_has_the_keys_the_worker_reads_and_none_that_would_let_it_write() {
    let request = payload(
        "Biology",
        "What is DNA?",
        &[json!({"role": "user", "content": "Hi"})],
        None,
        None,
    );
    assert_eq!(request["root"], "/knowledge");
    assert_eq!(request["course"], "Biology");
    assert_eq!(request["question"], "What is DNA?");
    assert_eq!(request["mode"], "ask");
    assert_eq!(request["provider"], "fake");
    assert_eq!(request["model"], "fake-model");
    assert_eq!(
        request["history"],
        json!([{"role": "user", "content": "Hi"}])
    );
    assert!(request.get("budget_chars").is_none());
    let text = request.to_string();
    assert!(!text.contains("plan"));
    assert!(!text.contains(".arbor/chat"));
}

#[test]
fn a_question_to_the_whole_library_sends_no_class() {
    let request = payload(
        LIBRARY_CHAT_SCOPE,
        "What do my classes cover?",
        &[],
        None,
        None,
    );
    assert!(request["course"].is_null());
    assert_eq!(request["question"], "What do my classes cover?");
    // `course` is there, as a null: the worker is given the key.
    assert!(request.as_object().unwrap().contains_key("course"));
}

#[test]
fn a_class_question_with_lectures_and_a_passage_carries_both() {
    let focus = ChatFocus {
        digest: "Bio/digests/intro.md".into(),
        heading: Some("Intro".into()),
        text: "  passage text  ".into(),
    };
    let request = payload(
        "Bio",
        "What is ATP?",
        &[],
        Some(&["Bio/digests/intro.md".to_string()]),
        Some(&focus),
    );
    assert_eq!(request["digests"], json!(["Bio/digests/intro.md"]));
    assert_eq!(request["focus"]["digest"], "Bio/digests/intro.md");
    assert_eq!(request["focus"]["text"], "passage text");
    assert_eq!(request["focus"]["heading"], "Intro");
}

#[test]
fn a_question_with_no_scope_has_no_scope_keys_and_is_the_request_v063_sent_before_scopes() {
    let unscoped = payload("Biology", "What is DNA?", &[], None, None);
    assert!(unscoped.get("digests").is_none());
    assert!(unscoped.get("focus").is_none());
    let legacy = json!({
        "root": "/knowledge",
        "course": "Biology",
        "question": "What is DNA?",
        "mode": "ask",
        "provider": "fake",
        "model": "fake-model",
        "history": [],
    });
    assert_eq!(unscoped, legacy);
    // A list with nothing in it is no list.
    let empty = payload("Biology", "What is DNA?", &[], Some(&[]), None);
    assert_eq!(empty, legacy);
}

#[test]
fn a_passage_of_more_than_four_thousand_characters_is_sent_whole() {
    let long = "a".repeat(5000);
    let focus = ChatFocus {
        digest: "Bio/digests/intro.md".into(),
        heading: None,
        text: long.clone(),
    };
    let request = payload("Bio", "What is ATP?", &[], None, Some(&focus));
    assert_eq!(request["focus"]["text"], long);
    assert!(request["focus"].get("heading").is_none());
}

#[test]
fn a_passage_of_a_hundred_thousand_and_one_characters_is_refused() {
    let huge = "x".repeat(CHAT_FOCUS_TEXT_REJECT_CHARS + 1);
    let error = validate_chat_focus_text(&huge).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(
        error.message,
        "focus text exceeds maximum size (100000 characters)"
    );
    assert!(validate_chat_focus_text(&"x".repeat(100_000)).is_ok());
    // Counted in characters, not bytes: a hundred thousand of two bytes each is allowed.
    assert!(validate_chat_focus_text(&"é".repeat(100_000)).is_ok());
}

#[test]
fn the_text_of_a_request_has_the_keys_of_every_object_in_alphabetical_order() {
    let focus = ChatFocus {
        digest: "Bio/digests/intro.md".into(),
        heading: Some("Intro".into()),
        text: "t".into(),
    };
    let request = payload(
        "Bio",
        "Why?",
        &[json!({"role": "user", "content": "Hi"})],
        Some(&["Bio/digests/intro.md".to_string()]),
        Some(&focus),
    );
    assert_eq!(
        chat_request_text(&request).unwrap(),
        concat!(
            r#"{"course":"Bio","digests":["Bio/digests/intro.md"],"#,
            r#""focus":{"digest":"Bio/digests/intro.md","heading":"Intro","text":"t"},"#,
            r#""history":[{"content":"Hi","role":"user"}],"mode":"ask","model":"fake-model","#,
            r#""provider":"fake","question":"Why?","root":"/knowledge"}"#
        )
    );
}
