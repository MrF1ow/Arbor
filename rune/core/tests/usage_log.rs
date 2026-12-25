//! Weekly provider usage: the ported v0.6.3 tests, and what the summary and its errors may carry.
//! Every library is made with `library_in`.

mod common;

use std::fs;

use arbor_core::usage_log::{summarize_calls, usage_summary_at, ProviderUsageSummary};
use arbor_core::ErrorKind;
use chrono::{DateTime, Utc};
use common::files::Lib;
use common::{library_in, Scratch};

fn lib() -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    Lib::init(scratch, root)
}

fn at(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .unwrap()
        .with_timezone(&Utc)
}

fn line(ts: &str, provider: &str, input: Option<u64>, output: Option<u64>) -> String {
    serde_json::json!({
        "ts": ts,
        "provider": provider,
        "model": "m",
        "input_tokens": input,
        "output_tokens": output,
        "source": "job",
    })
    .to_string()
}

fn fixture_log() -> String {
    [
        line("2026-11-11T12:00:00Z", "claude", Some(100), Some(20)),
        line("2026-11-10T09:00:00Z", "claude", Some(50), Some(5)),
        line("2026-11-09T09:00:00Z", "claude", None, None),
        line("2026-11-08T09:00:00Z", "grok", Some(7), None),
        line("2026-11-11T01:00:00Z", "grok", Some(1), Some(2)),
        // Older than 7 days: ignored.
        line("2026-11-03T11:59:59Z", "claude", Some(9999), Some(9999)),
        line("2026-10-01T00:00:00Z", "ollama", Some(1), Some(1)),
        // After `now`: ignored.
        line("2026-11-12T00:00:00Z", "ollama", Some(1), Some(1)),
        "not json".to_string(),
        "{\"provider\": \"claude\"}".to_string(),
        "{\"ts\": \"2026-11-11T00:00:00Z\"}".to_string(),
        String::new(),
    ]
    .join("\n")
}

#[test]
fn sums_the_window_and_ignores_older_lines() {
    let summary = summarize_calls(&fixture_log(), at("2026-11-11T12:00:00Z"), 7);
    assert_eq!(
        summary,
        vec![
            ProviderUsageSummary {
                provider: "claude".into(),
                requests: 3,
                input_tokens: 150,
                output_tokens: 25,
                tokens_known: 2,
            },
            ProviderUsageSummary {
                provider: "grok".into(),
                requests: 2,
                input_tokens: 8,
                output_tokens: 2,
                tokens_known: 1,
            },
        ]
    );
}

#[test]
fn window_is_open_at_the_old_end_and_closed_at_now() {
    let now = at("2026-11-11T12:00:00Z");
    let log = [
        line("2026-11-04T12:00:00Z", "a", Some(1), Some(1)),
        line("2026-11-04T12:00:01Z", "a", Some(1), Some(1)),
        line("2026-11-11T12:00:00Z", "a", Some(1), Some(1)),
    ]
    .join("\n");
    let summary = summarize_calls(&log, now, 7);
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].requests, 2);
}

#[test]
fn a_shorter_window_drops_more_lines() {
    let summary = summarize_calls(&fixture_log(), at("2026-11-11T12:00:00Z"), 1);
    assert_eq!(summary.len(), 2);
    assert_eq!(summary.iter().map(|s| s.requests).sum::<u64>(), 2);
}

#[test]
fn empty_log_gives_an_empty_list() {
    assert!(summarize_calls("", at("2026-11-11T12:00:00Z"), 7).is_empty());
}

#[test]
fn missing_file_gives_an_empty_list_and_a_present_one_is_summed() {
    let lib = lib();
    let now = at("2026-11-11T12:00:00Z");
    assert!(usage_summary_at(&lib.git, &lib.root, 7, now)
        .unwrap()
        .is_empty());

    fs::create_dir_all(lib.local_dir()).unwrap();
    fs::write(lib.local_dir().join("provider_calls.jsonl"), fixture_log()).unwrap();
    let summary = usage_summary_at(&lib.git, &lib.root, 7, now).unwrap();
    assert_eq!(summary.len(), 2);
    assert_eq!(summary[0].provider, "claude");
    assert_eq!(summary[0].requests, 3);
}

// ---- what a summary and its errors carry (a line's prompt, a key) --------------------------

const SECRET: &str = "sk-test-NOT-A-REAL-KEY prompt: summarise my private notes";

#[test]
fn a_summary_carries_the_provider_and_the_counts_and_nothing_else_of_a_line() {
    let mut text = String::new();
    text.push_str(
        &serde_json::json!({
            "ts": "2026-11-11T10:00:00Z", "provider": "claude", "model": SECRET,
            "input_tokens": 3, "output_tokens": 4, "source": SECRET, "prompt": SECRET,
            "api_key": SECRET, "response": SECRET,
        })
        .to_string(),
    );
    text.push('\n');
    let summary = summarize_calls(&text, at("2026-11-11T12:00:00Z"), 7);
    let shown = format!("{summary:?} {}", serde_json::to_string(&summary).unwrap());
    assert!(!shown.contains("sk-test"), "{shown}");
    assert!(!shown.contains("summarise"), "{shown}");
    assert_eq!(
        serde_json::to_value(&summary).unwrap(),
        serde_json::json!([{
            "provider": "claude", "requests": 1, "input_tokens": 3, "output_tokens": 4,
            "tokens_known": 1,
        }])
    );
}

#[test]
fn the_error_of_a_log_that_cannot_be_read_names_the_file_and_never_a_line() {
    let lib = lib();
    fs::create_dir_all(lib.local_dir()).unwrap();
    let mut bytes = SECRET.as_bytes().to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    fs::write(lib.local_dir().join("provider_calls.jsonl"), bytes).unwrap();
    let error = usage_summary_at(&lib.git, &lib.root, 7, at("2026-11-11T12:00:00Z")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("could not read "),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .ends_with("stream did not contain valid UTF-8"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("sk-test") && !error.message.contains("summarise"));
}

#[test]
fn core_never_writes_the_call_log() {
    let lib = lib();
    usage_summary_at(&lib.git, &lib.root, 7, at("2026-11-11T12:00:00Z")).unwrap();
    assert!(
        !lib.local_dir().join("provider_calls.jsonl").exists(),
        "reading the usage makes no log"
    );
}

#[test]
fn a_library_that_is_not_there_has_no_usage() {
    let lib = lib();
    let gone = lib.root.join("gone");
    let now = at("2026-11-11T12:00:00Z");
    assert_eq!(usage_summary_at(&lib.git, &gone, 7, now).unwrap(), []);
}

#[test]
fn a_window_longer_than_the_calendar_counts_every_call_up_to_now() {
    let now = at("2026-11-11T12:00:00Z");
    let all = summarize_calls(&fixture_log(), now, u32::MAX);
    let decades = summarize_calls(&fixture_log(), now, 20_000);
    assert!(!all.is_empty());
    assert_eq!(all, decades);
}
