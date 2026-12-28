//! The log file: its line shape, what it hides, how it rolls and what happens when it can't be
//! written.

mod common;

use std::fs;
use std::io;
use std::sync::{Arc, Mutex};

use arbor_core::log::{LogOutput, Report, RollingFile, LOG_FILE, MAX_LOG_BYTES, TAIL_CHARS};
use arbor_core::redact::{key_forms, redact};
use arbor_core::{log_at, Level, LogWriter};

use common::Scratch;

fn open(scratch: &Scratch) -> Arc<LogWriter> {
    LogWriter::open(&scratch.dirs(), Level::Info, common::fixed_clock())
}

fn lines(scratch: &Scratch) -> Vec<String> {
    common::read(&scratch.log_path())
        .lines()
        .map(String::from)
        .collect()
}

/// Everything a writer reports, in order.
fn reports() -> (Arc<Mutex<Vec<String>>>, Report) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    (
        seen,
        Box::new(move |line| sink.lock().unwrap().push(line.to_string())),
    )
}

#[test]
fn a_line_is_time_level_module_message() {
    let scratch = Scratch::new();
    let log = LogWriter::open(&scratch.dirs(), Level::Debug, common::fixed_clock());
    log.log(Level::Info, "arbor_core::jobs", "job 7 started");
    log.log(Level::Warn, "arbor_core::sync", "two\nlines\r\nhere");
    log_at!(log, Level::Error, "failed after {} tries", 3);
    log.log(Level::Debug, "m", "detail");
    assert_eq!(
        lines(&scratch),
        vec![
            "2026-12-23T10:11:12.345Z INFO arbor_core::jobs job 7 started".to_string(),
            "2026-12-23T10:11:12.345Z WARN arbor_core::sync two\\nlines\\r\\nhere".to_string(),
            "2026-12-23T10:11:12.345Z ERROR log failed after 3 tries".to_string(),
            "2026-12-23T10:11:12.345Z DEBUG m detail".to_string(),
        ]
    );
}

#[test]
fn only_debug_mode_writes_debug_lines_and_warnings_always_go_in() {
    let table = [
        (None, Level::Info),
        (Some("debug"), Level::Debug),
        (Some("info"), Level::Info),
        (Some("DEBUG"), Level::Info),
        (Some("trace"), Level::Info),
        (Some(""), Level::Info),
    ];
    for (setting, level) in table {
        assert_eq!(Level::from_setting(setting), level, "{setting:?}");
    }
    let scratch = Scratch::new();
    let log = open(&scratch);
    log.log(Level::Debug, "m", "d");
    log.log(Level::Info, "m", "i");
    log.log(Level::Warn, "m", "w");
    log.log(Level::Error, "m", "e");
    let seen: Vec<String> = lines(&scratch)
        .iter()
        .map(|l| l.split(' ').nth(1).unwrap().to_string())
        .collect();
    assert_eq!(seen, ["INFO", "WARN", "ERROR"]);
}

/// Every form of a key or URL credential, checked where the line is written.
#[test]
fn the_writer_hides_keys_and_url_credentials_in_every_form() {
    // (keys registered, text logged, what the line holds after the module)
    let table: &[(&[&str], &str, &str)] = &[
        (&["sk-abc123"], "key sk-abc123 here", "key *** here"),
        (
            &["sk-abc123"],
            "twice sk-abc123 and sk-abc123",
            "twice *** and ***",
        ),
        (
            &["sk-abc"],
            "a long key sk-abcdef9 holds a short one",
            "a long key ***def9 holds a short one",
        ),
        (&["sk-abc", "sk-abcdef"], "x sk-abcdef y", "x *** y"),
        (&["sk-abcdef", "sk-abc"], "x sk-abcdef y", "x *** y"),
        (&["abcd", "cdef"], "abcdef", "***"),
        (&["aa"], "aaa", "***"),
        (&["ключ-é"], "the ключ-é is here", "the *** is here"),
        (&["", "  ", "\n", "\t "], "a b\tc", "a b\tc"),
        (&["  padded  "], "a padded b", "a *** b"),
        (&["line1\nline2"], "see line1\nline2 now", "see *** now"),
        (
            &["line1\nline2"],
            "split line1\\nline2 text",
            "split *** text",
        ),
        (
            &[],
            "https://alice:hunter2@example.com/repo.git",
            "https://***@example.com/repo.git",
        ),
        (
            &[],
            "https://alice@example.com/repo.git",
            "https://***@example.com/repo.git",
        ),
        (
            &[],
            "ssh://git@github.com/org/repo.git",
            "ssh://***@github.com/org/repo.git",
        ),
        (&[], "https://u:p@ss:w@host/path", "https://***@host/path"),
        (&[], "https://user:pa:ss@host", "https://***@host"),
        (
            &[],
            "got \"https://u:p@host\" back",
            "got \"https://***@host\" back",
        ),
        (
            &[],
            "(see https://u:p@host/x) and http://a:b@h2/y",
            "(see https://***@h2/y",
        ),
        (&[], "https://host/a@b/c", "https://host/a@b/c"),
        (&[], "https://host/?mail=a@b", "https://host/?mail=a@b"),
        (&[], "https://host#frag@x", "https://host#frag@x"),
        (
            &[],
            "git@github.com:org/repo.git",
            "git@github.com:org/repo.git",
        ),
        (&[], "mail me at a@b.org", "mail me at a@b.org"),
        (&[], "file:///a@b", "file:///a@b"),
        (
            &["tok"],
            "https://u:tok@h/ then tok",
            "https://***@h/ then ***",
        ),
        // A password with an unencoded `/`, `?` or `#`: git echoes the URL as it was typed.
        (
            &[],
            "remote https://bob:p/w@github.com/x.git failed",
            "remote https://***@github.com/x.git failed",
        ),
        (
            &[],
            "remote https://bob:p?w@github.com/x.git failed",
            "remote https://***@github.com/x.git failed",
        ),
        (
            &[],
            "remote https://bob:p#w@github.com/x.git failed",
            "remote https://***@github.com/x.git failed",
        ),
        (
            &[],
            "(https://bob:p/w@h) and more@text",
            "(https://***@text",
        ),
        (&[], "https://bob:p/w@h and a@b", "https://***@b"),
        // An `@` in the password, or in an email user name, before one of those characters; a
        // password that starts with one; and an `@` in the path of a plain user name's URL.
        (
            &[],
            "https://bob:P@ss/w0rd@github.com/x.git",
            "https://***@github.com/x.git",
        ),
        (
            &[],
            "https://me@school.edu:pa/ss@github.com/x.git",
            "https://***@github.com/x.git",
        ),
        (
            &[],
            "https://me@school.edu:hunter2#x@github.com/x.git",
            "https://***@github.com/x.git",
        ),
        (&[], "https://bob:p@ss word@host/x", "https://***@host/x"),
        (
            &[],
            "access 'https://me@corp.invalid:pa/ss@git.invalid/x.git/': URL rejected",
            "access 'https://***@git.invalid/x.git/': URL rejected",
        ),
        (&[], "https://bob:#s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob:?s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob:/s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob: s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob:\"s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob:<s3cret@h/x", "https://***@h/x"),
        (&[], "https://bob:'/s3cret@h/x", "https://***@h/x"),
        (&[], "https://me@host:8443/a@b", "https://***@host:8443/a@b"),
        (&[], "https://me@host/a@b", "https://***@host/a@b"),
        (
            &[],
            "https://u:p@h/x\nnext a@b",
            "https://***@h/x\\nnext a@b",
        ),
        // What follows the colon is a port (digits): the `@` is in the path. With no digits it
        // may as well be a password that starts with `/`.
        (
            &[],
            "http://localhost:8080/a@b",
            "http://localhost:8080/a@b",
        ),
        (&[], "http://localhost:/a@b", "http://***@b"),
        (&[], "http://[::1]:8080/a@b", "http://[::1]:8080/a@b"),
        // Brackets, quotes and a space in the user information.
        (&[], "https://u:p'q@host/x", "https://***@host/x"),
        (&[], "https://u:(p)@host/x", "https://***@host/x"),
        (&[], "https://u:[p]@host/x", "https://***@host/x"),
        (&[], "https://u:{p}@host/x", "https://***@host/x"),
        (&[], "https://u:a\"b@host/x", "https://***@host/x"),
        (&[], "https://u:a<b@host/x", "https://***@host/x"),
        (&[], "https://u:a>b@host/x", "https://***@host/x"),
        (&[], "https://u:a`b@host/x", "https://***@host/x"),
        (&[], "https://u:pa ss@host/x", "https://***@host/x"),
        (&[], "https://(u):p@host/x", "https://***@host/x"),
        (&[], "https://u:p/w'x@host/x", "https://***@host/x"),
        (
            &[],
            "git said 'https://u:p@host/x'",
            "git said 'https://***@host/x'",
        ),
        (&[], "https://u:p\tq@host", "https://***@host"),
        // A line of its own: the hiding stops at the end of the line.
        (
            &[],
            "https://u:a b@host\nnext a@b",
            "https://***@host\\nnext a@b",
        ),
        // A user name with one of those characters, and digits that are not only a port.
        (&[], "https://team/bob:pw@h/x", "https://***@h/x"),
        (&[], "https://me@corp/bob:pw@h/x", "https://***@h/x"),
        (&[], "https://bob#1:pw@h/x", "https://***@h/x"),
        (&[], "https://bob\u{7}x:pw@h/x", "https://***@h/x"),
        (&[], "https://bob?1:pw@h/x", "https://***@h/x"),
        (&[], "https://a\"b:pw@h/x", "https://***@h/x"),
        (&[], "https://[bob]:pa/ss@h/x", "https://***@h/x"),
        (&[], "https://[bob:pw]/x@h/x", "https://***@h/x"),
        (&[], "https://bob:12)/s3cret@h", "https://***@h"),
        (&[], "https://bob:2024'#s3cret@h", "https://***@h"),
        // The same shape in a path is hidden too.
        (&[], "https://h/a:b@c", "https://***@c"),
        // Left as it is: such a user name, and a space in the password.
        (&[], "https://team/bob:p w@h", "https://team/bob:p w@h"),
        // Not user information: a port, a colon in a quoted value, an address in brackets. A
        // port with a closing mark after it may be a password.
        (
            &[],
            "(https://example.com:8080) ann@example.org",
            "(https://***@example.org",
        ),
        (
            &[],
            "\"https://example.com\": \"ann@example.org\"",
            "\"https://example.com\": \"ann@example.org\"",
        ),
        (&[], "https://[::1]:8080/a@b", "https://[::1]:8080/a@b"),
        (&[], "'http://localhost:8080' a@b", "'http://***@b"),
        (&[], "http://localhost:8080] a@b", "http://***@b"),
        // Two forms can't be told from plain text and stay: a password that starts like a port,
        // and a user name with a space.
        (&[], "https://bob:12/3@host", "https://bob:12/3@host"),
        (&[], "https://my name@host", "https://my name@host"),
        (&[], "https://my name:pw@host", "https://my name:pw@host"),
        // Hiding more than the user information is fine here.
        (
            &[],
            "see https://example.com,ann@example.org for help",
            "see https://***@example.org for help",
        ),
    ];
    for (keys, text, expected) in table {
        let scratch = Scratch::new();
        let log = open(&scratch);
        // The text exists before the key is registered.
        let message = text.to_string();
        for key in *keys {
            log.register_secret(key);
        }
        log.log(Level::Info, "m", &message);
        assert_eq!(
            lines(&scratch),
            vec![format!("2026-12-23T10:11:12.345Z INFO m {expected}")],
            "{text:?}"
        );
    }
}

/// A key as a worker repeats it inside a line of JSON: its quote and its backslash escaped, a line
/// break written as `\n`.
#[test]
fn a_key_is_hidden_as_a_line_of_json_quotes_it() {
    let scratch = Scratch::new();
    let log = open(&scratch);
    log.register_secret("sk-test-quote\"inside\\slash-not-real\n");
    log.register_secret("sk-test-upper\nlower-not-real");
    log.log(
        Level::Info,
        "m",
        r#"{"a":"sk-test-quote\"inside\\slash-not-real","b":"sk-test-upper\\nlower-not-real"}"#,
    );
    log.log(
        Level::Info,
        "m",
        "sk-test-quote\"inside\\slash-not-real sk-test-upper\nlower-not-real",
    );
    assert_eq!(
        lines(&scratch),
        vec![
            "2026-12-23T10:11:12.345Z INFO m {\"a\":\"***\",\"b\":\"***\"}".to_string(),
            "2026-12-23T10:11:12.345Z INFO m *** ***".to_string(),
        ]
    );
}

/// The forms of a key that the log and the bridge to the worker both hide.
#[test]
fn a_key_is_hidden_trimmed_with_its_line_breaks_escaped_and_as_json_and_python_quote_it() {
    assert!(key_forms("").is_empty());
    assert!(key_forms(" \n\t ").is_empty());
    assert_eq!(key_forms("  sk-plain\n"), ["sk-plain"]);
    assert_eq!(
        key_forms("sk-a\"b\\c"),
        ["sk-a\"b\\c", "sk-a\\\"b\\\\c", "sk-a\"b\\\\c"]
    );
    assert_eq!(
        key_forms("sk-a\nb\r\n"),
        ["sk-a\nb", "sk-a\\nb", "sk-a\\\\nb"]
    );
}

/// A key of plain printable ASCII is spelled the same by every tool that writes ASCII, so it gets
/// the three forms it always had and no more.
#[test]
fn a_key_of_printable_ascii_gets_only_its_own_three_forms() {
    assert_eq!(
        key_forms("sk-test-plain-not-real"),
        ["sk-test-plain-not-real"]
    );
    assert_eq!(
        key_forms("sk-a\"b\\c'd"),
        ["sk-a\"b\\c'd", "sk-a\\\"b\\\\c'd", "sk-a\"b\\\\c'd"]
    );
}

/// A character outside printable ASCII is what Python's `json.dumps` (the worker's own), `repr`
/// of the UTF-8 bytes (what `http.client` prints) and `ascii()` each spell their own way.
#[test]
fn a_key_with_a_character_outside_ascii_is_hidden_as_python_writes_it_in_ascii() {
    assert_eq!(
        key_forms("sk-a\u{2011}b"),
        ["sk-a\u{2011}b", "sk-a\\u2011b", "sk-a\\xe2\\x80\\x91b"]
    );
    // Above U+FFFF: a pair of \u escapes in json.dumps, one \U in ascii().
    assert_eq!(
        key_forms("sk-\u{1F600}"),
        [
            "sk-\u{1F600}",
            "sk-\\ud83d\\ude00",
            "sk-\\xf0\\x9f\\x98\\x80",
            "sk-\\U0001f600"
        ]
    );
    // DEL, a character below U+0100, and a line break and a quote with them.
    assert_eq!(
        key_forms("sk-\u{7f}\u{e9}\"\n"),
        [
            "sk-\u{7f}\u{e9}\"",
            "sk-\u{7f}\u{e9}\\\"",
            "sk-\\u007f\\u00e9\\\"",
            "sk-\\x7f\\xc3\\xa9\"",
            "sk-\\x7f\\xe9\""
        ]
    );
}

#[test]
fn a_key_with_a_character_outside_ascii_is_hidden_as_json_dumps_writes_it_in_a_log_line() {
    let scratch = Scratch::new();
    let log = open(&scratch);
    log.register_secret("sk-test-hyphen\u{2011}emoji\u{1F600}-not-real\n");
    log.log(
        Level::Info,
        "m",
        r#"{"message": "bad key sk-test-hyphen\u2011emoji\ud83d\ude00-not-real"}"#,
    );
    assert_eq!(
        lines(&scratch),
        vec!["2026-12-23T10:11:12.345Z INFO m {\"message\": \"bad key ***\"}".to_string()]
    );
}

/// The redactor on its own, given keys the writer would never register.
#[test]
fn redact_ignores_empty_and_blank_keys_itself() {
    let keys: Vec<String> = ["", " ", "\n", "\t\t"]
        .iter()
        .map(|k| k.to_string())
        .collect();
    assert_eq!(redact("a b\tc\nd", &keys), "a b\tc\nd");
    assert_eq!(redact("a b", &["".to_string(), "b".to_string()]), "a ***");
}

#[test]
fn a_key_in_the_module_column_and_one_registered_later_are_hidden() {
    let scratch = Scratch::new();
    let log = open(&scratch);
    log.log(Level::Info, "m", "before the key: sk-late-key");
    log.register_secret("sk-late-key");
    log.log(Level::Info, "mod_sk-late-key", "after the key: sk-late-key");
    let all = lines(&scratch);
    assert!(
        all[0].ends_with("m before the key: sk-late-key"),
        "a line already written stays as written"
    );
    assert!(
        all[1].ends_with("INFO mod_*** after the key: ***"),
        "{}",
        all[1]
    );
}

#[test]
fn a_tail_is_cleaned_first_and_then_cut_to_500_characters() {
    let scratch = Scratch::new();
    let log = open(&scratch);
    log.register_secret("SECRETKEYVALUE");
    // The cut falls in the middle of the key: 490 characters before it, 600 after.
    let stderr = format!("{}SECRETKEYVALUE{}\n", "é".repeat(490), "z".repeat(600));
    log.log_tail(Level::Warn, "m", "provider failed: ", &stderr);
    let all = lines(&scratch);
    let tail = all[0].split_once("provider failed: ").unwrap().1;
    assert_eq!(tail.chars().count(), TAIL_CHARS);
    assert_eq!(tail, "z".repeat(500), "only the end is kept");
    assert!(!all[0].contains("KEYVALUE") && !all[0].contains("SECRET"));

    // The cut falls inside the mask: what is left of it is still stars, not a fragment of the key.
    let stderr = format!("{}SECRETKEYVALUE{}", "é".repeat(490), "z".repeat(498));
    log.log_tail(Level::Warn, "m", "again: ", &stderr);
    let again = lines(&scratch).pop().unwrap();
    let tail = again.split_once("again: ").unwrap().1;
    assert_eq!(tail.chars().count(), TAIL_CHARS);
    assert_eq!(tail, format!("**{}", "z".repeat(498)));
    assert!(!again.contains("KEYVALUE") && !again.contains("EYVALUE"));

    log.log_tail(Level::Warn, "m", "short: ", "just this\n");
    assert!(lines(&scratch).pop().unwrap().ends_with("short: just this"));
}

#[test]
fn the_file_rolls_over_to_dot_one_at_five_megabytes() {
    assert_eq!(MAX_LOG_BYTES, 5 * 1024 * 1024);
    let scratch = Scratch::new();
    let log = open(&scratch);
    let body = "y".repeat(1000);
    let total = 5_400;
    for n in 0..total {
        log.log(Level::Info, "m", &format!("{n:05} {body}"));
    }
    let current = scratch.log_path();
    let rolled = current.with_file_name(format!("{LOG_FILE}.1"));
    let rolled_size = fs::metadata(&rolled).expect("a rolled file").len();
    let current_size = fs::metadata(&current).unwrap().len();
    assert!(
        rolled_size <= MAX_LOG_BYTES && rolled_size > MAX_LOG_BYTES - 1100,
        "{rolled_size}"
    );
    assert!(current_size < MAX_LOG_BYTES - 1_000_000);
    let kept = common::read(&rolled).lines().count() + common::read(&current).lines().count();
    assert_eq!(kept, total, "every line is in one of the two files");
    let first_now = common::read(&current).lines().next().unwrap().to_string();
    assert!(first_now.contains(&format!(
        " {:05} ",
        total - common::read(&current).lines().count()
    )));
}

#[test]
fn a_second_roll_replaces_the_first_rolled_file() {
    let scratch = Scratch::new();
    let path = scratch.log_path();
    let mut file = RollingFile::open(&path, 100).unwrap();
    let rolled = path.with_file_name(format!("{LOG_FILE}.1"));
    for n in 0..30 {
        file.write_line(&format!("line {n:02} {}", "x".repeat(30)))
            .unwrap();
    }
    let current = common::read(&path);
    let old = common::read(&rolled);
    assert!(current.len() <= 100 && old.len() <= 100);
    assert!(current.ends_with(&format!("line 29 {}\n", "x".repeat(30))));
    assert!(
        !old.contains("line 00"),
        "the first file was replaced by a later one"
    );
}

#[cfg(unix)]
#[test]
fn the_log_file_is_private_to_its_owner_from_the_start_and_after_a_roll() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let scratch = Scratch::new();
    let path = scratch.log_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "older line\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let mut file = RollingFile::open(&path, 60).unwrap();
    assert_eq!(mode(&path), 0o600, "an existing file is made private");
    for n in 0..6 {
        file.write_line(&format!("line {n} {}", "x".repeat(20)))
            .unwrap();
    }
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&path.with_file_name(format!("{LOG_FILE}.1"))), 0o600);
}

#[test]
fn many_threads_write_whole_lines_and_lose_none() {
    let scratch = Scratch::new();
    let log = open(&scratch);
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let log = Arc::clone(&log);
            std::thread::spawn(move || {
                for n in 0..500 {
                    log.log(
                        Level::Info,
                        "m",
                        &format!("t{t} n{n:03} {}", "p".repeat(200)),
                    );
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let all = lines(&scratch);
    assert_eq!(all.len(), 4_000);
    for line in &all {
        assert!(
            line.ends_with(&"p".repeat(200))
                && line.starts_with("2026-12-23T10:11:12.345Z INFO m t"),
            "{line}"
        );
    }
    for t in 0..8 {
        let own: Vec<&String> = all
            .iter()
            .filter(|l| l.contains(&format!(" t{t} n")))
            .collect();
        assert_eq!(own.len(), 500);
        assert!(
            own.windows(2).all(|w| w[0] < w[1]),
            "a thread's lines stay in order"
        );
    }
}

/// An output that fails on its `fail_at`th line.
struct Failing {
    written: usize,
    fail_at: usize,
}

impl LogOutput for Failing {
    fn write_line(&mut self, _: &str) -> io::Result<()> {
        self.written += 1;
        if self.written >= self.fail_at {
            return Err(io::Error::other("disk full"));
        }
        Ok(())
    }
}

#[test]
fn a_file_that_cannot_be_opened_leaves_one_report_and_a_writer_that_goes_on() {
    let (seen, report) = reports();
    let log = LogWriter::with_output(
        Err(io::Error::other("permission denied")),
        "the log file /x/arbor-rune.log",
        Level::Info,
        common::fixed_clock(),
        report,
    );
    for n in 0..100 {
        log.log(Level::Error, "m", &format!("line {n}"));
    }
    log.register_secret("k");
    log.log_tail(Level::Error, "m", "t: ", "k");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].contains("/x/arbor-rune.log") && seen[0].contains("permission denied"),
        "{}",
        seen[0]
    );
}

#[test]
fn a_write_that_fails_reports_once_and_the_rest_is_dropped() {
    let (seen, report) = reports();
    let log = LogWriter::with_output(
        Ok(Box::new(Failing {
            written: 0,
            fail_at: 3,
        })),
        "the log file",
        Level::Info,
        common::fixed_clock(),
        report,
    );
    for n in 0..50 {
        log.log(Level::Info, "m", &format!("line {n}"));
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_roll_that_fails_reports_once_not_once_per_line() {
    let scratch = Scratch::new();
    let path = scratch.log_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // A non-empty folder where the rolled file must go: the rename can't succeed.
    let blocker = path.with_file_name(format!("{LOG_FILE}.1"));
    fs::create_dir_all(blocker.join("inside")).unwrap();
    let file = RollingFile::open(&path, 200).unwrap();
    let (seen, report) = reports();
    let log = LogWriter::with_output(
        Ok(Box::new(file)),
        "the log file",
        Level::Info,
        common::fixed_clock(),
        report,
    );
    for n in 0..100 {
        log.log(Level::Info, "m", &format!("line {n} {}", "x".repeat(50)));
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(
        common::read(&path).lines().count() < 100,
        "nothing is written after the failed roll"
    );
}

/// The rule that hides to the end of the line looks at each line once, however many URLs it has.
#[test]
fn a_long_line_full_of_urls_is_hidden_right_and_without_searching_it_once_for_each() {
    let many = "x://a:b ".repeat(300_000);
    let start = std::time::Instant::now();
    assert_eq!(redact(&many, &[]), many, "no @, so nothing to hide");
    assert_eq!(redact(&format!("{many}p@h"), &[]), "x://***@h");
    // Once for each URL would be hundreds of gigabytes of text to read.
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(20), "{took:?}");
}

/// What is remembered of one line must not be used for the next, nor for a URL after its last `@`.
#[test]
fn each_line_has_its_own_last_at_sign() {
    assert_eq!(
        redact(
            "x://a:p/w@h x://b:q/r end\nx://c:s/t none\r\nx://d:u/v@h x://e:f/g@i",
            &[]
        ),
        "x://***@h x://b:q/r end\nx://c:s/t none\r\nx://***@i"
    );
}

/// Every password of up to four of the characters that matter to a URL, for user names of every
/// shape. All of it is hidden, but for the forms redact.rs names.
#[test]
fn no_short_password_of_any_shape_is_left_but_the_named_forms() {
    let alphabet = [
        'a', '1', '@', '/', ':', '#', '?', ' ', '"', '\'', '<', ')', '[', ']',
    ];
    let mut passwords = vec![String::new()];
    let mut from = 0;
    for _ in 0..4 {
        let to = passwords.len();
        for i in from..to {
            for c in alphabet {
                passwords.push(format!("{}{c}", passwords[i]));
            }
        }
        from = to;
    }
    let (mut like_ports, mut with_spaces) = (0, 0);
    for user in [
        "bob",
        "me@school.edu",
        "[bob]",
        "team/bob",
        "bob#1",
        "b?x",
        "a\"b",
        "me@corp/bob",
        "a:b/c",
    ] {
        let split_user = user.contains(['/', '#', '?', '"']) && !user.contains(':');
        for password in passwords.iter().skip(1) {
            let url = format!("https://{user}:{password}@host/x");
            let hidden = redact(&url, &[]) == "https://***@host/x";
            // Digits, then a character that ends the authority.
            let digits = password.trim_start_matches('1');
            let like_a_port = !split_user
                && !user.contains(':')
                && digits.len() < password.len()
                && digits.starts_with(['/', '#', '?', ' ', '"', '<']);
            let space_first = split_user
                && password
                    .find([' ', '@'])
                    .is_some_and(|n| password[n..].starts_with(' '));
            if like_a_port {
                like_ports += usize::from(!hidden);
            } else if space_first {
                with_spaces += usize::from(!hidden);
            } else {
                assert!(hidden, "{url} shows as {}", redact(&url, &[]));
            }
        }
    }
    assert!(
        like_ports > 0 && with_spaces > 0,
        "the named forms are real"
    );
}

/// One long word of URLs, with no whitespace to stop at.
#[test]
fn a_long_word_full_of_urls_is_not_searched_once_for_each() {
    let many = "x://a/".repeat(300_000);
    let start = std::time::Instant::now();
    assert_eq!(redact(&many, &[]), many);
    assert_eq!(redact(&format!("{many}p@h"), &[]), "x://***@h");
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(20), "{took:?}");
}

/// A write cut short by a full disk or a crash leaves a line with no end; the next run's first
/// entry starts on a line of its own.
#[test]
fn a_file_that_ends_in_a_cut_line_gets_its_line_end_before_the_next_entry() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.dirs().logs()).unwrap();
    std::fs::write(scratch.log_path(), "cut by a full di").unwrap();
    for _ in 0..2 {
        open(&scratch).log(Level::Info, "m", "next run");
    }
    let entry = "2026-12-23T10:11:12.345Z INFO m next run";
    assert_eq!(lines(&scratch), ["cut by a full di", entry, entry]);
}
