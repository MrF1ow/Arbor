//! When Core names the sources of a library by itself, with no window: once at start (and the
//! first time a library is the active one), and each time the library goes from busy to idle after
//! a job ran in it. What each call is told, what is sent for its answer, what a library that is
//! busy is given once more, and what a viewer is spared.
//!
//! The worker is a stand-in. Nothing is waited for with a sleep: a test that shows a call was not
//! made waits for `Core::wait_follow_ups_settled`, which answers once the follow-up thread has
//! looked at everything handed to it and no call is out.

mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::events::CoreEvent;
use arbor_core::repo_locks::hold_repo_lock_within;
use arbor_core::Timings;
use common::assert_library_is_scratch;
use core_support::{
    job_ended, make_repository, submit_update, switch_to, until, Running, Setup, NOTHING, WAIT,
};
use serde_json::json;

const BUSY: &str = "The library is busy. Try again in a moment.";
const MOVE: &str = r#"[{"from":"Bio/a-2.pdf","to":"Bio/Cells.pdf"}]"#;

/// The answer of `apply-auto-names` is what the files `stdout-names`, `stderr-names` and
/// `exit-names` hold; none of them: no moves and no failures.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  update|generate)
    echo '{"type":"run_started"}'
    echo '{"type":"run_done"}' ;;
  apply-auto-names)
    if [ -e "$here/stderr-names" ]; then cat "$here/stderr-names" >&2; fi
    if [ -e "$here/stdout-names" ]; then cat "$here/stdout-names"; else echo '[]'; fi
    if [ -e "$here/exit-names" ]; then exit "$(cat "$here/exit-names")"; fi ;;
esac
"#;

/// A library with one class, one lecture and its source; `role` is the user's role in a library
/// they share, `None` for one nobody shares.
fn library(root: &Path, role: Option<&str>) {
    make_repository(root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join("Bio/digests/a.md"), "# Cells\n").unwrap();
    fs::write(root.join("Bio/a.pdf"), "pdf").unwrap();
    fs::write(
        root.join("Bio/arbor-course.json"),
        json!({"version": 1, "records": [{"digest_file": "digests/a.md", "source_path": "Bio/a.pdf"}]})
            .to_string(),
    )
    .unwrap();
    if let Some(role) = role {
        let members =
            json!([{"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": role}]);
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor/library.json"),
            json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        )
        .unwrap();
    }
}

/// A library of the scratch folder, listed in the settings, and the active one if `active`.
fn scratch_library(setup: Setup, name: &str, active: bool) -> (Setup, PathBuf) {
    let (setup, root) = setup.with_library(name, active);
    assert_library_is_scratch(&setup.scratch, &root);
    (setup, root)
}

fn answer(setup: &Setup, stdout: Option<&str>, stderr: Option<&str>, exit: Option<i32>) {
    let put = |name: &str, text: Option<String>| {
        if let Some(text) = text {
            fs::write(setup.scratch.root.join(name), text).unwrap();
        }
    };
    put("stdout-names", stdout.map(str::to_string));
    put("stderr-names", stderr.map(str::to_string));
    put("exit-names", exit.map(|code| code.to_string()));
}

/// A Core on one active library that is made before it starts.
fn start_with(role: Option<&str>, prepare: impl FnOnce(&Setup, &Path)) -> (Running, PathBuf) {
    let (setup, root) = scratch_library(Setup::new().with_worker(WORKER), "lib", true);
    library(&root, role);
    prepare(&setup, &root);
    (setup.start(), root)
}

/// What an `AutoNamed` event holds: the moves and the failures.
type Told = (Vec<(PathBuf, PathBuf)>, Vec<String>);

fn names(events: &[CoreEvent]) -> Vec<Told> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::AutoNamed {
                moves, failures, ..
            } => Some((moves.clone(), failures.clone())),
            _ => None,
        })
        .collect()
}

fn moved() -> Vec<(PathBuf, PathBuf)> {
    vec![("Bio/a-2.pdf".into(), "Bio/Cells.pdf".into())]
}

fn settle(run: &Running) {
    assert!(
        run.core.wait_follow_ups_settled(WAIT),
        "the follow-up thread never caught up"
    );
}

fn asked(run: &Running) -> usize {
    run.calls_to("apply-auto-names").len()
}

#[test]
fn the_active_library_is_named_once_when_core_starts_and_an_empty_answer_says_nothing() {
    let (run, root) = start_with(None, |_, _| {});
    settle(&run);
    assert_eq!(asked(&run), 1);
    assert!(run.calls_to("apply-auto-names")[0].ends_with(&root.to_string_lossy().to_string()));
    assert_eq!(names(&run.events.all()), vec![]);
}

#[test]
fn what_was_named_and_what_failed_are_sent_in_one_event() {
    let (run, _) = start_with(None, |setup, _| {
        answer(
            setup,
            Some(MOVE),
            Some("Something else went wrong.\n"),
            Some(1),
        )
    });
    settle(&run);
    assert_eq!(
        names(&run.events.all()),
        vec![(moved(), vec!["Something else went wrong.".to_string()])]
    );
}

#[test]
fn moves_alone_are_sent_with_no_failures() {
    let (run, _) = start_with(None, |setup, _| answer(setup, Some(MOVE), None, None));
    settle(&run);
    assert_eq!(names(&run.events.all()), vec![(moved(), vec![])]);
}

#[test]
fn a_call_that_failed_sends_its_text_as_the_one_failure_and_no_moves() {
    let (run, _) = start_with(None, |setup, _| {
        answer(
            setup,
            Some(""),
            Some("Something else went wrong.\n"),
            Some(1),
        )
    });
    settle(&run);
    let sent = names(&run.events.all());
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, vec![]);
    assert_eq!(sent[0].1.len(), 1);
    assert!(
        sent[0].1[0].contains("Something else went wrong."),
        "{:?}",
        sent[0].1
    );
    assert!(run.log().contains("naming sources was refused"));
}

#[test]
fn a_busy_library_is_told_on_the_first_try_and_on_the_one_retry_and_asked_no_more() {
    let (setup, root) = scratch_library(Setup::new().with_worker(WORKER), "lib", true);
    library(&root, None);
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let run = setup.with_timings(timings()).start();
    run.events
        .wait_until("both refusals", |events| names(events).len() == 2);
    settle(&run);
    let sent = names(&run.events.all());
    assert_eq!(sent, vec![(vec![], vec![BUSY.to_string()]); 2]);
    assert_eq!(asked(&run), 0);
    // Nothing asks again until a job has run: the retry's own refusal is not retried.
    drop(held);
    assert!(
        !until(NOTHING, || asked(&run) > 0),
        "the library was asked again when it was free"
    );
    settle(&run);
    assert_eq!(names(&run.events.all()).len(), 2);
    assert_eq!(asked(&run), 0);
}

#[test]
fn a_busy_first_try_is_made_again_after_the_pause_and_names_what_it_finds() {
    let (setup, root) = scratch_library(Setup::new().with_worker(WORKER), "lib", true);
    library(&root, None);
    answer(&setup, Some(MOVE), None, None);
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let run = setup.with_timings(timings()).start();
    run.events
        .wait_until("the first refusal", |events| !names(events).is_empty());
    drop(held);
    run.events
        .wait_until("the names", |events| names(events).len() == 2);
    settle(&run);
    assert_eq!(
        names(&run.events.all()),
        vec![(vec![], vec![BUSY.to_string()]), (moved(), vec![]),]
    );
    assert_eq!(asked(&run), 1);
}

/// The waits of a Core in which a lock that is held makes a call say it is busy at once.
fn timings() -> Timings {
    Timings {
        import_repo_lock: Duration::from_millis(100),
        ..Timings::fast()
    }
}

#[test]
fn a_viewer_is_not_asked_and_is_told_nothing_when_core_starts_or_a_job_has_run() {
    let (run, root) = start_with(Some("viewer"), |_, _| {});
    settle(&run);
    let id = submit_update(&run.core, &root, "Bio", 1);
    run.events
        .wait_until("the Update to end", |events| job_ended(events, &id));
    settle(&run);
    assert_eq!(asked(&run), 0);
    assert_eq!(names(&run.events.all()), vec![]);
}

#[test]
fn a_library_is_named_again_when_a_job_ran_in_it_and_it_is_idle_and_not_for_its_own_commands() {
    let (run, root) = start_with(None, |_, _| {});
    settle(&run);
    assert_eq!(asked(&run), 1);
    let id = submit_update(&run.core, &root, "Bio", 1);
    run.events
        .wait_until("the Update to end", |events| job_ended(events, &id));
    assert!(
        until(WAIT, || asked(&run) == 2),
        "the library was not named after the job: {:?}",
        run.calls()
    );
    settle(&run);
    // The two commands' own busy and idle are no job: nothing asks a third time.
    assert_eq!(asked(&run), 2);
    assert!(
        !until(NOTHING, || asked(&run) > 2),
        "the naming asked itself again"
    );
}

#[test]
fn a_library_is_named_the_first_time_it_is_the_active_one_and_not_again_when_it_is_active_again() {
    let (setup, first) = scratch_library(Setup::new().with_worker(WORKER), "one", true);
    let (setup, second) = scratch_library(setup, "two", false);
    library(&first, None);
    library(&second, None);
    let run = setup.start();
    settle(&run);
    assert_eq!(asked(&run), 1);
    switch_to(&run.core, &second).unwrap();
    settle(&run);
    assert_eq!(asked(&run), 2);
    assert!(run.calls_to("apply-auto-names")[1].ends_with(&second.to_string_lossy().to_string()));
    switch_to(&run.core, &first).unwrap();
    settle(&run);
    assert_eq!(asked(&run), 2);
}

/// The call a job's end asks for a library that the settings do not list answers that it is not
/// there. It has returned, so it is not out any more: the follow-ups settle, and the library, listed
/// and made the active one later, is named as any library is the first time it is the active one.
#[test]
fn a_naming_call_that_found_its_library_unlisted_is_not_left_out_and_the_library_is_named_when_listed(
) {
    let (setup, root) = scratch_library(Setup::new().with_worker(WORKER), "lib", true);
    library(&root, None);
    let away = common::library_in(&setup.scratch, "away");
    library(&away, None);
    let run = setup.start();
    settle(&run);
    assert_eq!(asked(&run), 1, "the active library is named at start");
    // A job ran in a library that is not listed: its end asks for a call, which finds it gone.
    let id = submit_update(&run.core, &away, "Bio", 1);
    run.events
        .wait_until("the Update to end", |events| job_ended(events, &id));
    assert!(
        run.core.wait_follow_ups_settled(WAIT),
        "a naming call stays out after it has returned"
    );
    assert_eq!(
        asked(&run),
        1,
        "nothing was named in the library that is not listed"
    );
    // The library is listed and is the active one now: named, the first time it is.
    core_support::edit(&run.core, |settings| {
        core_support::list(settings, &away, true)
    })
    .unwrap();
    assert!(
        until(WAIT, || asked(&run) == 2),
        "the library was never named when it was listed: {:?}",
        run.calls()
    );
    assert!(run.calls_to("apply-auto-names")[1].ends_with(&away.to_string_lossy().to_string()));
    settle(&run);
}

#[test]
fn a_settings_file_that_could_not_be_read_at_start_brings_the_naming_when_it_is_read() {
    let (setup, root) = scratch_library(Setup::new().with_worker(WORKER), "lib", true);
    library(&root, None);
    let file = setup.scratch.dirs().config().join("settings.json");
    core_support::write_settings(&setup.scratch, setup.settings.as_ref().unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let run = Setup {
        settings: None,
        ..setup
    }
    .start();
    settle(&run);
    assert_eq!(asked(&run), 0);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    run.core.settings().unwrap();
    assert!(
        until(WAIT, || asked(&run) == 1),
        "the library was not named once the settings could be read"
    );
}
