//! The grade queue's rules that need no Core: which errors are transient, each retry's delay, the
//! id a write is given, which spellings of a digest are one lecture, and the hash a hold keeps. The v0.6.3 queue's own table of these (its tests of
//! `isTransientStudyWriteError` and of its delays) is ported here.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use arbor_core::grade_queue::{
    dropped_message, is_transient, lecture_keys, new_write_id, retry_delay, same_lecture,
    sha256_hex, MAX_OTHER_FAILURES, TRANSIENT_WORDS,
};
use arbor_core::Timings;

/// v0.6.3's list, word for word, from `isTransientStudyWriteError`.
const V063_WORDS: [&str; 14] = [
    "timed out",
    "worker server",
    "failed to launch",
    "worker exited",
    "pool shut down",
    "network",
    "econnrefused",
    "econnreset",
    "enotfound",
    "connection refused",
    "connection reset",
    "broken pipe",
    "i/o error",
    "io error",
];

#[test]
fn transient_words_are_v063s_fourteen() {
    assert_eq!(TRANSIENT_WORDS, V063_WORDS);
}

#[test]
fn an_error_is_transient_when_its_message_holds_one_of_the_words_in_any_letter_case() {
    for word in V063_WORDS {
        assert!(is_transient(word), "{word}");
        assert!(is_transient(&word.to_uppercase()), "{word} upper");
        assert!(
            is_transient(&format!("worker failed: {word} after 30 s")),
            "{word} inside a message"
        );
    }
}

#[test]
fn any_other_message_is_not_transient_and_the_busy_library_is_one_of_them() {
    for message in [
        "",
        "invalid card id",
        "permanent validation failure",
        "bad request",
        "no such card",
        "The library is busy: a job is running in it.",
        "Invalid path",
        "Library folder not found: /x",
    ] {
        assert!(!is_transient(message), "{message}");
    }
    // v0.6.3's own two cases.
    assert!(is_transient("worker timed out after 30s"));
    assert!(!is_transient("invalid card id"));
}

#[test]
fn the_retries_wait_one_second_then_five_then_thirty_from_then_on() {
    let delays = Timings::default().grade_retry;
    let waits: Vec<Duration> = (1..=7)
        .map(|failures| retry_delay(&delays, failures))
        .collect();
    let seconds: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
    assert_eq!(seconds, [1, 5, 30, 30, 30, 30, 30]);
    // A write that has not failed has no delay of its own: the first is the one to use.
    assert_eq!(retry_delay(&delays, 0), Duration::from_secs(1));
}

#[test]
fn the_fifth_other_failure_is_the_one_that_drops_a_grade() {
    assert_eq!(MAX_OTHER_FAILURES, 5);
}

#[test]
fn a_dropped_grade_is_announced_with_the_why() {
    assert_eq!(
        dropped_message("no such card"),
        "A grade couldn't be saved: no such card"
    );
}

#[test]
fn a_write_id_is_a_version_4_uuid_and_every_one_is_new() {
    let ids: HashSet<String> = (0..200).map(|_| new_write_id()).collect();
    assert_eq!(ids.len(), 200);
    for id in &ids {
        let parts: Vec<&str> = id.split('-').collect();
        let lengths: Vec<usize> = parts.iter().map(|part| part.len()).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12], "{id}");
        assert!(
            id.bytes()
                .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{id}"
        );
        assert!(parts[2].starts_with('4'), "version 4: {id}");
        assert!("89ab".contains(&parts[3][..1]), "variant: {id}");
    }
}

#[test]
fn every_spelling_of_a_digest_the_worker_reads_as_one_lecture_is_one_lecture() {
    // The worker's `digest_key`: `digests/<stem>.md`, `<class>/digests/<stem>.md`, the bare name,
    // and a backslash for a slash; v0.6.3's `lectureKey` gave the same.
    let spellings = [
        "digests/2026-09-01.md",
        "cell-biology/digests/2026-09-01.md",
        "2026-09-01.md",
        "cell-biology\\digests\\2026-09-01.md",
        "digests\\2026-09-01.md",
    ];
    for a in spellings {
        for b in spellings {
            assert!(same_lecture(a, b), "{a} and {b}");
        }
    }
    for other in [
        "digests/2026-09-08.md",
        "cell-biology/digests/2026-09-08.md",
        "2026-09-08.md",
        "",
        "notes/2026-09-01.md",
        "Digests/2026-09-01.md",
    ] {
        assert!(!same_lecture("digests/2026-09-01.md", other), "{other}");
    }
    assert_eq!(lecture_keys("2026-09-01.md"), ["digests/2026-09-01.md"]);
}

#[test]
fn a_class_named_digests_has_its_lectures_held_in_both_spellings() {
    // The worker's own key keeps the class (the first `digests/`), the screens' is the last one:
    // a lecture of the class `digests` is held by either.
    assert_eq!(
        lecture_keys("digests/digests/2026-09-01.md"),
        ["digests/digests/2026-09-01.md", "digests/2026-09-01.md"]
    );
    assert!(same_lecture(
        "digests/digests/2026-09-01.md",
        "digests/2026-09-01.md"
    ));
    assert!(!same_lecture(
        "digests/digests/2026-09-08.md",
        "digests/2026-09-01.md"
    ));
}

#[test]
fn the_hash_a_hold_keeps_is_the_sha_256_of_the_file_in_lower_case_hex() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
