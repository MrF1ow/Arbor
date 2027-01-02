//! A key never reaches a job line, an event, a one-shot answer, a streamed answer, an error text
//! or the standard error a call hands back, in whatever form a tool repeats it: as kept, trimmed,
//! with its line breaks escaped, or quoted the way a JSON string or a Python error quotes it,
//! including the `\uXXXX` spelling of the worker's own `json.dumps` for a character outside ASCII.
//! A line or an answer that holds no key stays as the worker printed it.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::events::WorkerEvent;
use arbor_core::process::CancelToken;
use arbor_core::python::{Links, PythonBridge};
use arbor_core::{Level, LogWriter, MemorySecretStore, SecretStore, Settings};
use common::standin::python;
use common::{fixed_clock, Scratch};
use serde_json::Value;

const PROMPT: Duration = Duration::from_secs(30);

/// Keys as a person may save them: with a line break or a space at an end, with a line break in
/// the middle, with a quote and a backslash in them.
///
/// The last four hold a character outside ASCII, as a key pasted from a web page does: a hyphen
/// below U+FFFF, a zero-width space, a character above U+FFFF (two `\u` escapes in `json.dumps`)
/// and a DEL, with a line break and a quote in one of them.
const KEYS: [&str; 8] = [
    "sk-test-trailing-not-real\n",
    "  sk-test-leading-not-real",
    "sk-test-upper\nlower-not-real\r\n",
    "sk-test-quote\"inside\\slash-not-real",
    "sk-test-hyphen\u{2011}inside-not-real",
    "sk-test-zero\u{200b}width-not-real\n",
    "sk-test-emoji\u{1F600}inside-not-real",
    "sk-test-mixed\u{2011}\"firstpart\u{7f}secondpart\nthirdpart\u{1F600}-not-real",
];

/// What a tool does with the key it was given: `list-models` fails with the key in its standard
/// error, `update` prints it in lines and in the answer.
const WORKER: &str = r#"
import json, os, sys

key = os.environ['ARBOR_OPENAI_API_KEY']
bare = key.strip()
escaped = bare.replace('\r', '\\r').replace('\n', '\\n')
shapes = [
    # What http.client says when a header value holds a line break.
    repr(('Bearer ' + key).encode()),
    escaped,
    json.dumps(bare, ensure_ascii=False)[1:-1],
    json.dumps(escaped, ensure_ascii=False)[1:-1],
    # What the real worker prints: json.dumps with its default, every character outside printable
    # ASCII as a lowercase \\uXXXX (a pair above U+FFFF).
    json.dumps(bare)[1:-1],
    json.dumps(escaped)[1:-1],
    # What ascii() shows.
    ascii(bare)[1:-1],
    ascii(escaped)[1:-1],
]
if '\n' not in bare and '\r' not in bare:
    shapes += [bare, 'Bearer ' + key]

if sys.argv[1] == 'list-models':
    sys.stderr.write('failed: ' + ' | '.join(shapes))
    sys.exit(3)

for shape in shapes:
    print('line: ' + shape, flush=True)
sys.stderr.write('stderr: ' + ' | '.join(shapes))
print(json.dumps({'type': 'run_done', 'processed': 1, 'failed': 0, 'skipped': 0,
                  'echo': [bare, escaped, 'Bearer ' + escaped], 'nested': {bare: [escaped]}}), flush=True)
"#;

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// The pieces of `key` that are free of everything a quoting changes: any of them left in a text
/// means the key, or a part of it, got through. A quoting changes a line break, a quote, a
/// backslash and every character outside printable ASCII.
fn pieces(key: &str) -> Vec<String> {
    key.trim()
        .split(|c: char| matches!(c, '"' | '\\') || !(' '..='~').contains(&c))
        .filter(|piece| !piece.is_empty())
        .map(String::from)
        .collect()
}

fn assert_hidden(what: &str, key: &str, text: &str) {
    for piece in pieces(key) {
        assert!(
            !text.contains(&piece),
            "{what}: {piece:?} of the key {key:?} is in {text:?}"
        );
    }
}

fn connected(scratch: &Scratch, script: &str, key: &str) -> PythonBridge {
    let script = python(&scratch.root, "worker.py", script);
    let bridge = PythonBridge::for_test(&scratch.root)
        .with_worker_command(script, Vec::new())
        .without_serve();
    let store = MemorySecretStore::new();
    store.set("openai_api", key).unwrap();
    let settings = Settings::default();
    bridge.connect(Links {
        secrets: Arc::new(store),
        log: LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock()),
        settings: Arc::new(move || settings.clone()),
        clock: fixed_clock(),
        block_remote_api: false,
    });
    bridge
}

#[test]
fn a_key_is_hidden_in_every_form_in_the_error_of_a_call() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let error = bridge
            .run_json(&args(&["list-models", "--provider", "openai_api"]), PROMPT)
            .unwrap_err();
        assert!(error.message.contains("***"), "{error}");
        assert_hidden("a call's error", key, &error.message);
    }
}

#[test]
fn a_key_is_hidden_in_every_form_in_the_lines_and_the_stderr_of_a_job() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let mut lines = Vec::new();
        let end = bridge
            .run_job_stream(
                &args(&["update", "--provider", "openai_api"]),
                &|| false,
                &mut |line| lines.push(line.to_string()),
            )
            .unwrap();
        assert_hidden("a job's lines", key, &lines.join("\n"));
        assert_hidden("a job's last line", key, &end.last_line);
        assert_hidden("a job's stderr", key, &end.stderr);
        assert!(end.stderr.contains("***"), "{}", end.stderr);
    }
}

#[test]
fn a_key_is_hidden_in_every_form_in_the_lines_the_events_and_the_answer_of_a_stream() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let seen: Mutex<Vec<(String, WorkerEvent)>> = Mutex::new(Vec::new());
        let call = bridge.run_stream_lines(
            &args(&["update", "--provider", "openai_api"]),
            None,
            &CancelToken::new(),
            &mut |line, event| seen.lock().unwrap().push((line.to_string(), event)),
        );
        let seen = seen.into_inner().unwrap();
        assert!(seen.len() > 3, "{seen:?}");
        for (line, event) in &seen {
            assert_hidden("a stream's line", key, line);
            assert_hidden("a stream's event", key, &format!("{event:?}"));
        }
        let answer = call.result.unwrap();
        assert_eq!(answer["type"], "run_done");
        assert_hidden("a stream's answer", key, &answer.to_string());
        assert!(answer.to_string().contains("***"), "{answer}");

        // The same stream through the shorter call.
        let events: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let answer = bridge
            .run_stream(&args(&["update", "--provider", "openai_api"]), &|event| {
                events.lock().unwrap().push(format!("{event:?}"))
            })
            .unwrap();
        assert_hidden(
            "run_stream's events",
            key,
            &events.lock().unwrap().join("\n"),
        );
        assert_hidden("run_stream's answer", key, &answer.to_string());
    }
}

#[test]
fn a_key_is_hidden_in_every_form_in_the_answer_of_a_one_shot_call() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let answer = bridge
            .run_json(&args(&["update", "--provider", "openai_api"]), PROMPT)
            .unwrap();
        assert_hidden("a call's answer", key, &answer.to_string());
        let call = bridge.call_json(&args(&["update", "--provider", "openai_api"]), PROMPT);
        assert_hidden("a call's answer", key, &call.result.unwrap().to_string());
    }
}

#[test]
fn a_key_is_hidden_in_every_form_in_the_lines_of_a_chat() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let mut lines = Vec::new();
        let code = bridge
            .run_chat("openai_api", b"{}", &CancelToken::new(), &mut |line, _| {
                lines.push(line.to_string())
            })
            .unwrap();
        assert_eq!(code, Some(0));
        assert!(lines.len() > 3, "{lines:?}");
        assert_hidden("a chat's lines", key, &lines.join("\n"));
        assert!(lines[0].contains("***"), "{lines:?}");
    }
}

#[test]
fn a_key_is_hidden_in_every_form_in_both_streams_of_a_captured_call() {
    for key in KEYS {
        let scratch = Scratch::new();
        let bridge = connected(&scratch, WORKER, key);
        let output = bridge
            .run_captured(&args(&["update", "--provider", "openai_api"]), PROMPT)
            .unwrap();
        assert_eq!(output.code, Some(0));
        assert_hidden("a captured call's stdout", key, &output.stdout);
        assert_hidden("a captured call's stderr", key, &output.stderr);
        assert!(output.stdout.contains("***"), "{output:?}");
        assert!(output.stderr.contains("***"), "{output:?}");
    }
}

/// Lines and an answer with no key in them, with the awkward things a rewrite could change:
/// escapes, other letters, a number with a fraction, a long one, the order of the fields.
const PLAIN: &str = r#"
import sys
sys.stdout.write('not json, and no key: https://example.com/a?b=c&d=e\n')
sys.stdout.write('  spaces around it \t \n')
sys.stdout.write('{"type":"planned","total":2,"note":"caf\\u00e9 \\"quoted\\" back\\\\slash \\n two lines"}\n')
sys.stdout.write('{"type":"run_done","processed":2,"failed":0,"skipped":0,"ratio":1.50,"big":12345678901234567890,"z":"é日😀","pad":" x  ","a":[1,2.0,null,true]}\n')
sys.stdout.flush()
"#;

#[test]
fn a_line_and_an_answer_with_no_key_in_them_stay_as_the_worker_printed_them() {
    let scratch = Scratch::new();
    let bridge = connected(&scratch, PLAIN, "sk-test-unrelated-not-real");
    let printed = [
        "not json, and no key: https://example.com/a?b=c&d=e",
        "  spaces around it \t ",
        r#"{"type":"planned","total":2,"note":"caf\u00e9 \"quoted\" back\\slash \n two lines"}"#,
        r#"{"type":"run_done","processed":2,"failed":0,"skipped":0,"ratio":1.50,"big":12345678901234567890,"z":"é日😀","pad":" x  ","a":[1,2.0,null,true]}"#,
    ];
    let parsed: Value = serde_json::from_str(printed[3]).unwrap();

    let mut lines = Vec::new();
    let call = bridge.run_stream_lines(
        &args(&["update", "--provider", "openai_api"]),
        None,
        &CancelToken::new(),
        &mut |line, _| lines.push(line.to_string()),
    );
    assert_eq!(lines, printed);
    assert_eq!(
        serde_json::to_string(&call.result.unwrap()).unwrap(),
        serde_json::to_string(&parsed).unwrap()
    );

    let answer = bridge
        .run_json(&args(&["update", "--provider", "openai_api"]), PROMPT)
        .unwrap();
    assert_eq!(
        serde_json::to_string(&answer).unwrap(),
        serde_json::to_string(&parsed).unwrap()
    );

    let mut printed_by_the_job = Vec::new();
    bridge
        .run_job_stream(
            &args(&["update", "--provider", "openai_api"]),
            &|| false,
            &mut |line| printed_by_the_job.push(line.to_string()),
        )
        .unwrap();
    assert_eq!(printed_by_the_job, printed);
}
