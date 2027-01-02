//! What `study_progress` takes: the argument list it gives the worker for every action, compared with
//! v0.6.3's, and the refusals of a wrong argument with v0.6.3's words. Nothing here reads the
//! grade queue's file: a refused call is shown by what Core was told and by what the worker was
//! asked, so the arguments may name paths a test has no business making.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::api::study::*;
use arbor_core::events::CoreEvent;
use arbor_core::ErrorKind;
use common::api_values::{
    ABS_DIGEST, ABS_HOSTS, UP, UP_AFTER_BACKSLASH, UP_AFTER_FILE, UP_FILE, UP_IN_DIGESTS,
};
use common::library_in;
use core_support::{make_repository, Running, Setup, WAIT};

/// The worker: every call's arguments go to `argv`.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); printf '%s\n' "$line" >> "$here/argv"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  *) echo '{}' ;;
esac
"#;

fn start() -> (Running, PathBuf) {
    let (setup, root) = Setup::new().with_library("lib", true);
    make_repository(&root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio")).unwrap();
    (setup.with_worker(WORKER).start(), root)
}

fn write_args(root: &Path, class: &str, action: &str, id: &str) -> StudyProgressArgs {
    StudyProgressArgs {
        root: root.to_string_lossy().into_owned(),
        course: class.into(),
        action: action.into(),
        id: Some(id.into()),
        result: Some(
            if action == "grade" {
                "mastered"
            } else {
                "correct"
            }
            .into(),
        ),
        digest: None,
        heading: None,
        write_id: None,
    }
}

fn read_args(root: &Path, class: &str, action: &str) -> StudyProgressArgs {
    StudyProgressArgs {
        id: None,
        result: None,
        ..write_args(root, class, action, "")
    }
}

// --- the argument list --------------------------------------------------------------------------

/// v0.6.3's `build_study_progress_argv`, as it was (its `--name value` form).
#[allow(clippy::too_many_arguments)]
fn v063_argv(
    root: &str,
    course: &str,
    action: &str,
    id: Option<&str>,
    result: Option<&str>,
    digest: Option<&str>,
    heading: Option<&str>,
    write_id: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut argv = vec![
        "study-progress".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
    ];
    match action {
        "due" | "weak" | "recommend" | "overview" | "stats" | "digest-stats" => {
            argv.push(action.to_string());
        }
        "grade" | "quiz" => {
            let card_id = id.ok_or_else(|| format!("{action} requires id"))?;
            let outcome = result.ok_or_else(|| format!("{action} requires result"))?;
            argv.push(action.to_string());
            argv.push("--id".to_string());
            argv.push(card_id.to_string());
            argv.push("--result".to_string());
            argv.push(outcome.to_string());
            if let Some(d) = digest {
                if !d.is_empty() {
                    argv.push("--digest".to_string());
                    argv.push(d.to_string());
                }
            }
            argv.push("--heading".to_string());
            argv.push(heading.unwrap_or("").to_string());
            if let Some(wid) = write_id {
                if !wid.is_empty() {
                    argv.push("--write-id".to_string());
                    argv.push(wid.to_string());
                }
            }
        }
        _ => return Err(format!("unknown study-progress action: {action}")),
    }
    Ok(argv)
}

/// A `--name value` list as the `--name=value` list that means the same to the worker's parser: the
/// options that take a value (`--root`, `--course`, `--id`, `--result`, `--digest`, `--heading`,
/// `--write-id`) are joined to it.
fn joined(argv: &[String]) -> Vec<String> {
    const TAKES: [&str; 7] = [
        "--root",
        "--course",
        "--id",
        "--result",
        "--digest",
        "--heading",
        "--write-id",
    ];
    let mut out = Vec::new();
    let mut at = 0;
    while at < argv.len() {
        if TAKES.contains(&argv[at].as_str()) {
            out.push(format!("{}={}", argv[at], argv[at + 1]));
            at += 2;
        } else {
            out.push(argv[at].clone());
            at += 1;
        }
    }
    out
}

/// An action with the card id, result, digest, heading and write id it is called with.
type Case<'a> = (
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

#[test]
fn the_argument_list_is_v063s_for_every_action_with_every_value_joined_to_its_name() {
    let setup = Setup::new();
    let library = library_in(&setup.scratch, "argv");
    let root = library.to_str().unwrap();
    let cases: Vec<Case> = vec![
        ("due", None, None, None, None, None),
        ("weak", None, None, None, None, None),
        ("recommend", None, None, None, None, None),
        ("overview", None, None, None, None, None),
        ("stats", None, None, None, None, None),
        ("digest-stats", None, None, None, None, None),
        (
            "grade",
            Some("fc_1"),
            Some("mastered"),
            Some("digests/a.md"),
            Some("Cells"),
            Some("wid-1"),
        ),
        ("quiz", Some("q_1"), Some("wrong"), None, None, None),
        (
            "grade",
            Some("fc_2"),
            Some("again"),
            Some(""),
            None,
            Some(""),
        ),
        // Values that start with a dash are one option's value, not another option.
        (
            "grade",
            Some("-x"),
            Some("wrong"),
            None,
            Some("--now"),
            None,
        ),
    ];
    for (action, id, result, digest, heading, write_id) in cases {
        let theirs = v063_argv(root, "Bio", action, id, result, digest, heading, write_id).unwrap();
        let args = StudyProgressArgs {
            root: root.into(),
            course: "Bio".into(),
            action: action.into(),
            id: id.map(str::to_string),
            result: result.map(str::to_string),
            digest: digest.map(str::to_string),
            heading: heading.map(str::to_string),
            write_id: None,
        };
        let ours = progress_argv(&library, &args, write_id.filter(|w| !w.is_empty()));
        assert_eq!(ours, joined(&theirs), "{action} {id:?}");
    }
}

// --- the refusals ---------------------------------------------------------------------------------

#[test]
fn a_wrong_argument_is_refused_with_v063s_words_and_nothing_is_queued() {
    let (run, root) = start();
    let mut no_id = write_args(&root, "Bio", "grade", "x");
    no_id.id = None;
    let mut no_result = write_args(&root, "Bio", "quiz", "x");
    no_result.result = None;
    let mut unknown = read_args(&root, "Bio", "nope");
    unknown.id = Some("x".into());
    let mut relative = write_args(&root, "Bio", "grade", "x");
    relative.root = "lib".into();
    let mut bad_digest = write_args(&root, "Bio", "grade", "x");
    bad_digest.digest = Some(UP_FILE.into());
    let cases = [
        (no_id, "grade requires id"),
        (no_result, "quiz requires result"),
        (unknown, "unknown study-progress action: nope"),
        (
            write_args(&root, &format!("{UP}/Bio"), "grade", "x"),
            "Invalid course name",
        ),
        (write_args(&root, "", "grade", "x"), "Invalid course name"),
        (relative, "The library path must be absolute"),
        (bad_digest, "Invalid digest path"),
    ];
    for (args, text) in cases {
        let error = study_progress(&run.core, args).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{text}");
        assert!(error.message.contains(text), "{text}: {}", error.message);
    }
    // Nothing is queued, nothing was announced, and the worker was never asked.
    assert_eq!(flush_grades(&run.core, Duration::ZERO), 0);
    assert!(run
        .events
        .all()
        .iter()
        .all(|event| !matches!(event, CoreEvent::GradesChanged { .. })));
    let argv = fs::read_to_string(run.scratch.root.join("argv")).unwrap_or_default();
    assert!(!argv.contains("study-progress"), "{argv}");
}

// --- the digest, as a card holds it ---------------------------------------------------------------

/// The ways a card, or a quiz question, can write the digest it came from: both forms the screens
/// know, the bare file name, a backslash, a class's older name, and a file that is not a note.
const SPELLINGS: [&str; 7] = [
    "digests/a.md",
    "Bio/digests/a.md",
    "a.md",
    "digests\\a.md",
    "Older/digests/a.md",
    "digests/a.txt",
    "digests/a..md",
];

/// What the worker was given for `--digest` in each `study-progress` call, in order.
fn digests_sent(run: &Running) -> Vec<String> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("study-progress"))
        .filter_map(|line| {
            line.split('\u{1f}')
                .find_map(|part| part.strip_prefix("--digest=").map(str::to_string))
        })
        .collect()
}

#[test]
fn a_grade_or_a_quiz_answer_is_queued_and_sent_with_the_digest_as_it_was_given() {
    let (run, root) = start();
    fs::create_dir_all(root.join("Bio/study")).unwrap();
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    for (at, spelling) in SPELLINGS.iter().enumerate() {
        for action in ["grade", "quiz"] {
            let mut args = write_args(&root, "Bio", action, &format!("c{at}"));
            args.digest = Some((*spelling).into());
            assert_eq!(
                study_progress(&run.core, args).unwrap(),
                StudyProgress::Queued,
                "{action} {spelling:?}"
            );
        }
    }
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    let mut sent = digests_sent(&run);
    let mut given: Vec<String> = SPELLINGS
        .iter()
        .flat_map(|spelling| [spelling.to_string(), spelling.to_string()])
        .collect();
    sent.sort();
    given.sort();
    assert_eq!(sent, given);
}

#[test]
fn a_digest_with_a_nul_an_absolute_path_or_a_parent_part_is_refused_in_every_spelling() {
    let (run, root) = start();
    for bad in [
        UP_FILE,
        UP_IN_DIGESTS,
        UP_AFTER_FILE,
        "digests\\..\\x.md",
        "..\\x.md",
        UP_AFTER_BACKSLASH,
        ABS_HOSTS,
        ABS_DIGEST,
        "digests/a\0.md",
        "\0",
    ] {
        let mut args = write_args(&root, "Bio", "grade", "x");
        args.digest = Some(bad.into());
        let error = study_progress(&run.core, args).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad:?}");
        assert_eq!(error.message, "Invalid digest path", "{bad:?}");
    }
    assert_eq!(flush_grades(&run.core, Duration::ZERO), 0);
    let argv = fs::read_to_string(run.scratch.root.join("argv")).unwrap_or_default();
    assert!(!argv.contains("study-progress"), "{argv}");
}
