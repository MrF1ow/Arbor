//! What v0.6.3 decided about each worker command: how long it may take, whether the `serve`
//! worker answers it, whether it writes, and where `--now` goes.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};

/// The sub-command, as error texts name it.
pub fn sub_command(sub_args: &[String]) -> &str {
    sub_args.first().map_or("", String::as_str)
}

/// How long one call of this worker command may take (v0.6.3's table).
pub fn worker_deadline(sub_args: &[String]) -> Duration {
    let secs = match sub_command(sub_args) {
        "usage" => 20,
        "check-auth" => 15,
        "list-models" => 20,
        "list-providers" => 30,
        "sync" if sub_args.iter().any(|arg| arg == "--show") => 30,
        "sync" => 120,
        "reindex" => 300,
        // Each renames or removes files, commits once and reindexes the class (the auto-names
        // commit once per file, so they may take longer).
        "rename-lecture" | "replace-lecture" | "split-source" => 120,
        "apply-auto-names" => 300,
        // Fingerprints every picked file that clashes with a source, page by page, so the time
        // grows with the page count; twice `reindex`'s.
        "classify-import" => 600,
        "skill-install" | "skill-run" => 300,
        _ => 30,
    };
    Duration::from_secs(secs)
}

/// Whether a quit lets this command finish: a `sync` that is not `--show` (which only reads) and
/// `commit-written`. Killed in the middle, either leaves the library's git state half changed;
/// every other command is read-only or can be run again.
pub fn spared_at_quit(sub_args: &[String]) -> bool {
    match sub_command(sub_args) {
        "commit-written" => true,
        "sync" => !sub_args.iter().any(|arg| arg == "--show"),
        _ => false,
    }
}

/// The six commands the persistent `serve` worker answers. Not `skill-index`: it can fetch over
/// the network, and `serve` answers one request at a time.
pub fn serve_eligible(sub_args: &[String]) -> bool {
    match sub_command(sub_args) {
        "library-show" | "study-progress" | "study-plan" | "append-card" | "list-models" => true,
        "sync" => sub_args.iter().any(|arg| arg == "--show"),
        _ => false,
    }
}

/// Where the action of a `study-progress` call is: the first word after `--root <x>` and
/// `--course <x>` that isn't an option.
fn study_progress_action_at(sub_args: &[String]) -> Option<usize> {
    if sub_args.first().map(String::as_str) != Some("study-progress") {
        return None;
    }
    let mut i = 1;
    while i < sub_args.len() {
        match sub_args[i].as_str() {
            "--root" | "--course" => i += 2,
            arg if arg.starts_with('-') => i += 1,
            _ => return Some(i),
        }
    }
    None
}

/// Whether a `serve` request changes something, so that it is never sent twice: `append-card`,
/// and `study-progress` with the `grade` or `quiz` action.
pub fn serve_request_is_write(sub_args: &[String]) -> bool {
    match sub_command(sub_args) {
        "append-card" => true,
        "study-progress" => study_progress_action_at(sub_args)
            .is_some_and(|at| matches!(sub_args[at].as_str(), "grade" | "quiz")),
        _ => false,
    }
}

/// The `study-progress` actions whose parser takes `--now`.
const ACTIONS_WITH_NOW: [&str; 5] = ["due", "grade", "quiz", "stats", "digest-stats"];

/// `sub_args` with `--now <time>` added where the worker's parser takes it, unless the caller
/// already gave one. Only `study-progress` (`due`, `grade`, `quiz`, `stats`, `digest-stats`, with
/// the option right after the action), `study-today` and `replace-lecture` take it.
pub fn with_now(sub_args: &[String], now: DateTime<Utc>) -> Vec<String> {
    let given = sub_args
        .iter()
        .any(|arg| arg == "--now" || arg.starts_with("--now="));
    if given {
        return sub_args.to_vec();
    }
    let stamp = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut args = sub_args.to_vec();
    match sub_command(sub_args) {
        "study-today" | "replace-lecture" => {
            args.push("--now".to_string());
            args.push(stamp);
        }
        "study-progress" => {
            if let Some(at) = study_progress_action_at(sub_args) {
                if ACTIONS_WITH_NOW.contains(&sub_args[at].as_str()) {
                    args.insert(at + 1, stamp);
                    args.insert(at + 1, "--now".to_string());
                }
            }
        }
        _ => {}
    }
    args
}
