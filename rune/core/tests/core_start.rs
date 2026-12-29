//! `Core::start`, the folder watch it starts, a start with a broken part, and `shutdown`.
//!
//! Every test starts its own Core on a scratch folder, with a shell script for the Python worker.
//! A wait is for an event or a state, with a deadline.
//!
//! Core's folder watch is a [`FakeWatch`] the test feeds events to, except in the three tests that
//! are about the system's own watcher (the watch right after a start, a library behind a link, and
//! the move to another library): the system may take long to start it and to report a change, so
//! those write a change again until it is reported, and their deadline says the system never
//! answered.

mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::db::with_connection;
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::repo_locks::jobs_running_marker_path;
use arbor_core::settings::SaveSettingsArgs;
use arbor_core::ErrorKind;
use common::awkward;
use common::standin::{pid_in, wait_until_dead, Fifo};
use common::{capture_log, library_in, Scratch};
use core_support::{
    edit, files_changed, hold_the_watch_thread_of, job_ended, submit_update, switch_to, until,
    watch_error_of, FakeWatch, Setup, NOTHING, WAIT,
};

// --- the watch runs from the start -----------------------------------------------------------

#[test]
fn the_watch_runs_right_after_start_with_no_other_call() {
    let (setup, root) = Setup::new().with_system_watcher().with_library("bio", true);
    let run = setup.start();
    assert!(
        until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)),
        "the system never answered: the library was never watched"
    );
    assert_eq!(run.core.watcher_threads(), 1);
    run.write_until(&root.join("Bio").join("a.md"), "a change report", |run| {
        run.events.count(|e| files_changed(e, &root)) > 0
    });
}

#[test]
fn a_library_reached_through_a_link_is_watched_and_reported_as_given() {
    let (setup, real) = Setup::new()
        .with_system_watcher()
        .with_library("real", false);
    let link = real.with_file_name("linked");
    symlink(&real, &link).unwrap();
    let mut settings = arbor_core::Settings::default();
    core_support::list(&mut settings, &link, true);
    let run = setup.with_settings(settings).start();
    assert!(
        until(WAIT, || run.core.watched_root().as_deref() == Some(&*link)),
        "the system never answered: the library was never watched"
    );
    run.write_until(&real.join("Bio").join("a.md"), "a report", |run| {
        run.events.count(|e| files_changed(e, &link)) > 0
    });
    assert_eq!(run.events.count(|e| files_changed(e, &real)), 0);
}

#[test]
fn a_new_watch_ends_the_old_watcher_thread() {
    let (setup, first) = Setup::new().with_system_watcher().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    let run = setup.start();
    assert!(
        until(WAIT, || run.core.watched_root().as_deref() == Some(&*first)),
        "the system never answered: the first library was never watched"
    );
    assert_eq!(run.core.watcher_threads(), 1);

    switch_to(&run.core, &second).unwrap();
    assert!(
        until(WAIT, || run.core.watched_root().as_deref()
            == Some(&*second)),
        "the system never answered: the second library was never watched"
    );
    assert!(
        until(WAIT, || run.core.watcher_threads() == 1),
        "the old watcher thread did not end: {}",
        run.core.watcher_threads()
    );

    // The old library is no longer watched, the new one is. What the system said about the old
    // one before the switch is not the question: nothing is said after it.
    let before = run.events.count(|e| files_changed(e, &first));
    fs::write(first.join("old.md"), "# Old\n").unwrap();
    assert!(
        !run.events.wait_for(NOTHING, |events| {
            events.iter().filter(|e| files_changed(e, &first)).count() > before
        }),
        "the old library was reported after the switch"
    );
    run.write_until(&second.join("new.md"), "the new library's report", |run| {
        run.events.count(|e| files_changed(e, &second)) > 0
    });
}

#[test]
fn two_switches_at_once_end_with_one_watcher_thread_on_the_library_saved_last() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    let (setup, third) = setup.with_library("three", false);
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*first)));
    let go = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for target in [&second, &third] {
            let (core, go) = (&run.core, &go);
            scope.spawn(move || {
                go.wait();
                switch_to(core, target).unwrap();
            });
        }
    });
    // Whichever save landed last is the active library, and the one watched.
    let active = run.core.settings().unwrap().active_root.unwrap();
    assert!(until(WAIT, || {
        run.core
            .watched_root()
            .is_some_and(|root| root.to_string_lossy() == active.as_str())
    }));
    assert!(until(WAIT, || run.core.watcher_threads() == 1));

    // Only the library saved last is watched: the others, the first one included, have no watcher
    // left, and the last one's changes are reported.
    let active: std::path::PathBuf = active.into();
    for stray in [&first, &second, &third]
        .into_iter()
        .filter(|root| **root != active)
    {
        assert!(
            !run.watch.is_set_up(stray),
            "{} is still watched",
            stray.display()
        );
    }
    run.watch.file_changed(&active, "last.md");
    run.events
        .wait_until("the last library's report", |events| {
            events.iter().any(|e| files_changed(e, &active))
        });
}

#[test]
fn a_save_that_removes_every_library_stops_the_watch() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
    edit(&run.core, |settings| {
        settings.knowledge_roots.clear();
        settings.knowledge_root = None;
        settings.active_root = None;
    })
    .unwrap();
    assert!(until(WAIT, || run.core.watched_root().is_none()));
    assert!(until(WAIT, || run.core.watcher_threads() == 0));
}

#[test]
fn a_save_that_keeps_the_active_library_leaves_its_watcher_alone() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
    edit(&run.core, |settings| settings.max_running_jobs = 5).unwrap();
    assert_eq!(run.core.watched_root().as_deref(), Some(&*root));
    assert_eq!(run.core.watcher_threads(), 1);
}

#[test]
fn a_settings_file_that_could_not_be_read_at_start_starts_the_watch_when_it_can_be() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let file = setup.scratch.dirs().config().join("settings.json");
    core_support::write_settings(&setup.scratch, setup.settings.as_ref().unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let run = Setup {
        settings: None,
        ..setup
    }
    .start();
    assert!(run.core.settings().is_err(), "the file was read");
    assert_eq!(run.core.watched_root(), None);
    assert!(
        !until(NOTHING, || run.core.watched_root().is_some()),
        "a watch started without settings"
    );

    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    run.core.settings().unwrap();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
}

// --- a save is judged by the file, not by what the screen edited -----------------------------------

/// Two libraries (`alpha` first and watched), and the settings as a screen loaded them then. The
/// names differ in length, so a file written by hand is never the size of the one before it.
fn two_libraries_the_first_watched() -> (
    core_support::Running,
    PathBuf,
    PathBuf,
    arbor_core::Settings,
) {
    let (setup, first) = Setup::new().with_library("alpha", true);
    let (setup, second) = setup.with_library("beta", false);
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*first)));
    let loaded = run.core.settings().unwrap();
    (run, first, second, loaded)
}

/// What a screen that loaded before another one switched to `second` saves when it removes
/// `second`: the file then names `first`, though the screen never edited the active library.
fn removal_of(loaded: &arbor_core::Settings, second: &Path) -> SaveSettingsArgs {
    let gone = second.to_string_lossy().into_owned();
    let mut edited = loaded.clone();
    edited.knowledge_roots.retain(|entry| entry.path != gone);
    SaveSettingsArgs {
        loaded: loaded.clone(),
        edited,
    }
}

#[test]
fn a_save_whose_removal_changes_the_active_library_in_the_file_moves_the_watch_to_it() {
    let (run, first, second, loaded) = two_libraries_the_first_watched();
    // Another screen switches to `beta`, and the watch follows.
    switch_to(&run.core, &second).unwrap();
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*second)));

    // The first screen removes `beta` from its list. It never touched the active library, but the
    // file's moves back to `alpha`, since `beta` is gone.
    let saved = run
        .core
        .save_settings(&removal_of(&loaded, &second))
        .unwrap();
    assert_eq!(saved.settings.active_root.as_deref(), first.to_str());
    assert!(
        until(WAIT, || run.core.watched_root().as_deref() == Some(&*first)),
        "the watch stayed on {:?}, and the file says {}",
        run.core.watched_root(),
        first.display()
    );
    assert!(until(WAIT, || run.core.watcher_threads() == 1));
    assert!(
        !run.watch.is_set_up(&second),
        "the removed library is still watched"
    );
}

#[test]
fn a_save_whose_removal_changes_the_active_library_in_the_file_drops_the_titles() {
    let (run, first, second, loaded) = two_libraries_the_first_watched();
    switch_to(&run.core, &second).unwrap();
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*second)));
    // The watch thread of `beta` is held inside the sink, so the drop it makes when it ends can't
    // come: only the save can drop the title kept for `beta`.
    let release = hold_the_watch_thread_of(&run, &second);
    let digest = second.join("digest.md");
    fs::write(&digest, "# One\n").unwrap();
    assert_eq!(
        run.core.digest_title(&second, &digest).as_deref(),
        Some("One")
    );

    run.core
        .save_settings(&removal_of(&loaded, &second))
        .unwrap();
    fs::write(&digest, "# Two\n").unwrap();
    assert_eq!(
        run.core.digest_title(&first, &digest).as_deref(),
        Some("Two"),
        "the title kept while `beta` was watched is still served"
    );
    release.send(()).unwrap();
}

/// The settings file as another app leaves it: `second` is the active library.
fn another_app_makes_active(
    run: &core_support::Running,
    loaded: &arbor_core::Settings,
    second: &Path,
) {
    let mut by_the_other_app = loaded.clone();
    by_the_other_app.active_root = Some(second.to_string_lossy().into_owned());
    by_the_other_app.knowledge_root = by_the_other_app.active_root.clone();
    core_support::write_settings(&run.scratch, &by_the_other_app);
}

#[test]
fn a_screen_that_picks_the_library_another_app_already_put_in_the_file_moves_the_watch() {
    let (run, first, second, loaded) = two_libraries_the_first_watched();
    another_app_makes_active(&run, &loaded, &second);
    // Core does not follow what another app wrote.
    assert!(!until(NOTHING, || run.core.watched_root().as_deref()
        != Some(&*first)));

    // The screen, which loaded before that, now picks `beta`: the file already says so, and the
    // watch is not there yet.
    let mut edited = loaded.clone();
    edited.active_root = Some(second.to_string_lossy().into_owned());
    let saved = run
        .core
        .save_settings(&SaveSettingsArgs { loaded, edited })
        .unwrap();
    assert_eq!(saved.previous.active_root.as_deref(), second.to_str());
    assert!(
        until(WAIT, || run.core.watched_root().as_deref()
            == Some(&*second)),
        "the watch stayed on {:?}",
        run.core.watched_root()
    );
    assert!(until(WAIT, || run.core.watcher_threads() == 1));
}

#[test]
fn a_change_only_another_app_made_to_the_active_library_waits_for_the_next_start() {
    let (run, first, second, loaded) = two_libraries_the_first_watched();
    another_app_makes_active(&run, &loaded, &second);
    // A save of something else: neither the screen nor this save moved the active library.
    let saved = edit(&run.core, |settings| settings.max_running_jobs = 5).unwrap();
    assert_eq!(saved.settings.active_root.as_deref(), second.to_str());
    assert!(
        !until(NOTHING, || run.core.watched_root().as_deref()
            != Some(&*first)),
        "the watch followed another app to {:?}",
        run.core.watched_root()
    );
    assert_eq!(run.core.watcher_threads(), 1);
}

// --- a file-event service that does not answer ------------------------------------------------------

#[test]
fn a_start_while_the_file_event_service_hangs_returns_at_once_and_the_watch_runs_when_it_answers() {
    let hanging = FakeWatch::hanging();
    let (setup, root) = Setup::new()
        .with_watch(hanging.clone())
        .with_setup_limit(Duration::from_millis(100))
        .with_library("bio", true);
    let (setup, other) = setup.with_library("other", false);
    let begun = Instant::now();
    let run = setup.start();
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "start waited for the service: {:?}",
        begun.elapsed()
    );
    // The window is told once, in plain words, and Core runs without the watch.
    run.events
        .wait_until("the report that the service is slow", |events| {
            events
                .iter()
                .any(|e| watch_error_of(e, &root).is_some_and(|m| m.starts_with("watch failed: ")))
        });
    assert_eq!(run.core.watched_root(), None);
    assert_eq!(run.core.settings().unwrap().knowledge_roots.len(), 2);

    // Saving and switching do not wait for it either.
    let switched = Instant::now();
    switch_to(&run.core, &other).unwrap();
    assert!(
        switched.elapsed() < Duration::from_secs(5),
        "{:?}",
        switched.elapsed()
    );

    // The watch of the library saved last is slow too, and the window is told so. It answers at
    // last: that library is watched, and the window is told it works.
    run.events
        .wait_until("the report that the second watch is slow", |events| {
            events.iter().any(|e| watch_error_of(e, &other).is_some())
        });
    hanging.release();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*other)));
    run.events
        .wait_until("the report that the watch works", |events| {
            events.iter().any(|e| files_changed(e, &other))
        });
    // The thread of the library before it, which was told to end in its setup, ends now.
    assert!(until(WAIT, || run.core.watcher_threads() == 1));
    assert!(!run.watch.is_set_up(&root));
}

#[test]
fn a_shutdown_while_the_file_event_service_hangs_returns_and_reports_nothing_after() {
    let hanging = FakeWatch::hanging();
    let (setup, root) = Setup::new()
        .with_watch(hanging.clone())
        .with_setup_limit(Duration::from_secs(3600))
        .with_library("bio", true);
    let run = setup.start();
    assert!(until(WAIT, || hanging.setups() == 1));
    let begun = Instant::now();
    run.core.shutdown();
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    hanging.release();
    assert!(until(WAIT, || run.core.watcher_threads() == 0));
    assert_eq!(run.core.watched_root(), None);
    assert!(
        run.events
            .all()
            .iter()
            .all(|e| !files_changed(e, &root) && watch_error_of(e, &root).is_none()),
        "{:#?}",
        run.events.all()
    );
}

// --- the log says when a library is watched ------------------------------------------------------------

/// What the log says under `watch` at the info level, one entry for each line, oldest first.
fn watch_lines(run: &core_support::Running) -> Vec<String> {
    run.log()
        .lines()
        .filter_map(|line| {
            line.split_once(" INFO watch ")
                .map(|(_, text)| text.to_string())
        })
        .collect()
}

fn times(lines: &[String], text: &str) -> usize {
    lines.iter().filter(|line| line.as_str() == text).count()
}

#[test]
fn the_log_says_when_a_library_is_watched_and_when_that_watch_has_ended() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    let run = setup.start();
    let watching = |root: &Path| format!("watching {}", root.display());
    let stopped = |root: &Path| format!("stopped watching {}", root.display());
    assert!(until(WAIT, || times(&watch_lines(&run), &watching(&first)) == 1));
    assert_eq!(times(&watch_lines(&run), &stopped(&first)), 0);

    switch_to(&run.core, &second).unwrap();
    assert!(
        until(WAIT, || {
            let lines = watch_lines(&run);
            times(&lines, &stopped(&first)) == 1 && times(&lines, &watching(&second)) == 1
        }),
        "{:#?}",
        watch_lines(&run)
    );

    // The end of the last watch is in the log once `shutdown` has returned, and each line is there
    // once.
    run.core.shutdown();
    let lines = watch_lines(&run);
    for text in [
        watching(&first),
        stopped(&first),
        watching(&second),
        stopped(&second),
    ] {
        assert_eq!(times(&lines, &text), 1, "{text}: {lines:#?}");
    }
}

#[test]
fn a_watch_that_never_got_there_leaves_no_line_of_a_watch_begun_or_ended() {
    // A library that is gone, and one whose watcher does not answer before the end.
    let hanging = FakeWatch::hanging();
    let (setup, gone) = Setup::new()
        .with_watch(hanging.clone())
        .with_library("gone", true);
    let (setup, stuck) = setup.with_library("stuck", false);
    fs::remove_dir(&gone).unwrap();
    let run = setup.start();
    run.events
        .wait_until("the watch error of the missing library", |events| {
            events.iter().any(|e| watch_error_of(e, &gone).is_some())
        });
    switch_to(&run.core, &stuck).unwrap();
    assert!(until(WAIT, || hanging.setups() == 1));
    run.core.shutdown();
    hanging.release();
    assert!(until(WAIT, || run.core.watcher_threads() == 0));
    let lines = watch_lines(&run);
    assert!(
        lines.iter().all(|line| !line.contains("watching")),
        "a watch that never ran has a line: {lines:#?}"
    );
}

#[test]
fn a_watcher_that_came_late_is_one_watching_line_and_no_other() {
    let hanging = FakeWatch::hanging();
    let (setup, root) = Setup::new()
        .with_watch(hanging.clone())
        .with_setup_limit(Duration::from_millis(50))
        .with_library("bio", true);
    let run = setup.start();
    run.events
        .wait_until("the report that the service is slow", |events| {
            events.iter().any(|e| watch_error_of(e, &root).is_some())
        });
    assert!(watch_lines(&run).is_empty(), "{:#?}", watch_lines(&run));
    hanging.release();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
    assert_eq!(
        watch_lines(&run),
        vec![format!("watching {}", root.display())]
    );
}

#[test]
fn a_setup_that_never_returns_still_counts_as_a_thread_after_shutdown() {
    let hanging = FakeWatch::hanging();
    let (setup, _root) = Setup::new()
        .with_watch(hanging.clone())
        .with_setup_limit(Duration::from_secs(3600))
        .with_library("bio", true);
    let run = setup.start();
    assert!(until(WAIT, || hanging.setups() == 1));
    run.core.shutdown();
    // The watcher's setup has not returned, so its thread is alive, and the count says so.
    assert_eq!(
        run.core.watcher_threads(),
        1,
        "a thread that is still inside its setup is not counted"
    );
    hanging.release();
    assert!(until(WAIT, || run.core.watcher_threads() == 0));
}

// --- the watch follows the library saved last -----------------------------------------------------

#[test]
fn a_switch_saved_right_after_start_ends_on_the_library_saved() {
    // The start's own work and the save race each other; a few rounds make the wrong order likely.
    for round in 0..10 {
        let (setup, first) = Setup::new().with_library("one", true);
        let (setup, second) = setup.with_library("two", false);
        let run = setup.start();
        switch_to(&run.core, &second).unwrap();
        // Everything the start left to threads is over once only the sign-in refresh remains.
        assert!(until(WAIT, || run.core.background_threads() <= 1));
        assert!(
            until(WAIT, || run.core.watched_root().is_some()),
            "round {round}"
        );
        assert!(until(WAIT, || run.core.watcher_threads() == 1));
        assert_eq!(
            run.core.watched_root().as_deref(),
            Some(&*second),
            "round {round}: the watch is on {}",
            first.display()
        );
        assert!(!run.watch.is_set_up(&first), "round {round}");
    }
}

#[test]
fn a_start_has_begun_the_watch_of_the_active_library_when_it_returns() {
    // Nothing is waited for: the call that starts Core begins the watch, so a save made right
    // after it moves a watch that is there, and no later thread can put the old library back.
    for round in 0..20 {
        let (setup, _root) = Setup::new().with_library("one", true);
        let run = setup.start();
        assert_eq!(run.core.watcher_threads(), 1, "round {round}");
    }
}

#[test]
fn a_save_that_waits_for_the_job_hub_does_not_hold_up_the_next_save() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    // The hub is held the way a library's reconcile holds it while it waits for the database.
    let (inside_tx, inside_rx) = std::sync::mpsc::channel::<()>();
    let (let_go_tx, let_go_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let (hub, root) = (run.core.runner().hub().clone(), root.clone());
        std::thread::spawn(move || {
            hub.reconcile_library_with(&root, |_spared| {
                inside_tx.send(()).unwrap();
                let _ = let_go_rx.recv_timeout(Duration::from_secs(60));
                Ok(0)
            })
        })
    };
    inside_rx.recv_timeout(WAIT).unwrap();
    let save_cap = |cap: u8| {
        let core = run.core.clone();
        std::thread::spawn(move || edit(&core, |settings| settings.max_running_jobs = cap))
    };
    // A save sets the cap of running jobs once it is written, and that needs the hub.
    let first = save_cap(2);
    assert!(until(WAIT, || run
        .core
        .settings()
        .unwrap()
        .max_running_jobs
        == 2));
    // A second save, made while the first waits, is written all the same.
    let second = save_cap(3);
    let written = until(Duration::from_secs(20), || {
        run.core.settings().unwrap().max_running_jobs == 3
    });
    let_go_tx.send(()).unwrap();
    holder.join().unwrap().unwrap();
    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    assert!(
        written,
        "the second save waited for the hub the first one was waiting for"
    );
}

/// A worker that holds a job until `go` is there, so a job counts as running for as long as the
/// test wants.
const HOLDS_JOBS: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  update|generate)
    echo '{"type":"run_started"}'
    n=0
    while [ ! -e "$here/go" ] && [ $n -lt 3000 ]; do sleep 0.02; n=$((n+1)); done
    echo '{"type":"run_done"}'
    ;;
  check-auth) echo '{"authenticated":true}' ;;
esac
"#;

#[test]
fn a_cap_that_waits_for_the_hub_is_the_one_the_settings_say_when_it_is_set() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let setup = setup.with_worker(HOLDS_JOBS);
    core_support::make_repository(&root, None);
    let run = setup.start();
    // The hub is held the way a library's reconcile holds it while it waits for the database.
    let (inside_tx, inside_rx) = std::sync::mpsc::channel::<()>();
    let (let_go_tx, let_go_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let (hub, root) = (run.core.runner().hub().clone(), root.clone());
        std::thread::spawn(move || {
            hub.reconcile_library_with(&root, |_spared| {
                inside_tx.send(()).unwrap();
                let _ = let_go_rx.recv_timeout(Duration::from_secs(60));
                Ok(0)
            })
        })
    };
    inside_rx.recv_timeout(WAIT).unwrap();
    let first = {
        let core = run.core.clone();
        std::thread::spawn(move || edit(&core, |settings| settings.max_running_jobs = 2))
    };
    assert!(until(WAIT, || run
        .core
        .settings()
        .unwrap()
        .max_running_jobs
        == 2));
    // The save is written and waits for the hub. It has looked at the settings by now, if it ever
    // does before it waits: it can't have ended, with the hub held.
    assert!(
        !until(NOTHING, || first.is_finished()),
        "a save ended while the hub was held"
    );
    // The settings change while the save waits, as a save made meanwhile would change them.
    let mut changed = run.core.settings().unwrap();
    changed.max_running_jobs = 5;
    core_support::write_settings(&run.scratch, &changed);

    let_go_tx.send(()).unwrap();
    holder.join().unwrap().unwrap();
    first.join().unwrap().unwrap();
    assert_eq!(run.core.settings().unwrap().max_running_jobs, 5);
    // Three jobs in three classes: all three run when the cap is five, and only two when it is two.
    let ids: Vec<String> = ["Bio", "Chem", "Phys"]
        .iter()
        .zip(1..)
        .map(|(class, at)| submit_update(&run.core, &root, class, at))
        .collect();
    let running = run
        .core
        .runner()
        .hub()
        .read(|sched| sched.running_ids().len());
    fs::write(run.scratch.root.join("go"), "x").unwrap();
    run.events.wait_until("every job to end", |events| {
        ids.iter().all(|id| job_ended(events, id))
    });
    assert_eq!(
        running, 3,
        "the cap was set to what the settings said before the save waited for the hub"
    );
}

#[test]
fn a_read_that_starts_the_old_library_cannot_overtake_a_save_that_switches_it() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    // An open sync conflict in the first library: the first look at it at start tells the sink, on
    // the thread that makes the start, which holds that thread there for as long as the test
    // wants, between "the start has begun" and the end of what it does.
    fs::create_dir_all(first.join(".arbor")).unwrap();
    fs::write(first.join(".arbor").join("sync-conflict.json"), "{}").unwrap();
    let file = setup.scratch.dirs().config().join("settings.json");
    core_support::write_settings(&setup.scratch, setup.settings.as_ref().unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let run = Setup {
        settings: None,
        ..setup
    }
    .start();
    assert!(run.core.settings().is_err(), "the file was read");

    let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
    let (paused_tx, resume_rx) = (
        std::sync::Mutex::new(paused_tx),
        std::sync::Mutex::new(resume_rx),
    );
    let once = std::sync::atomic::AtomicBool::new(false);
    let told_of = first.clone();
    run.events.on_event(move |event| {
        let is_the_look = matches!(
            event,
            CoreEvent::SyncState(row) if row.root == told_of
        );
        if is_the_look && !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = paused_tx.lock().unwrap().send(());
            let _ = resume_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    // The file can be read now: this read finds the old settings and makes the start, and the
    // sink holds it in the middle of it.
    let reader = {
        let core = run.core.clone();
        std::thread::spawn(move || core.settings().map(|_| ()))
    };
    paused_rx.recv_timeout(WAIT).unwrap();
    // A save that moves to the second library lands while the read's start has not ended.
    switch_to(&run.core, &second).unwrap();
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*second)));
    resume_tx.send(()).unwrap();
    reader.join().unwrap().unwrap();
    // Waiting for something that must not happen: the old library taking the watch back.
    assert!(
        !until(NOTHING, || run.core.watched_root().as_deref()
            != Some(&*second)),
        "the watch went back to {:?}, and the settings say {}",
        run.core.watched_root(),
        second.display()
    );
    assert_eq!(run.core.watcher_threads(), 1);
}

#[test]
fn a_sink_that_saves_in_answer_to_the_start_a_save_makes_is_not_held_up() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    // An open sync conflict: the first look at the library tells the sink.
    fs::create_dir_all(first.join(".arbor")).unwrap();
    fs::write(first.join(".arbor").join("sync-conflict.json"), "{}").unwrap();
    let file = setup.scratch.dirs().config().join("settings.json");
    let loaded = setup.settings.clone().unwrap();
    core_support::write_settings(&setup.scratch, &loaded);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let run = Setup {
        settings: None,
        ..setup
    }
    .start();
    assert!(run.core.settings().is_err(), "the file was read");

    let once = std::sync::atomic::AtomicBool::new(false);
    let told_of = first.clone();
    let core = run.core.clone();
    run.events.on_event(move |event| {
        let is_the_look = matches!(event, CoreEvent::SyncState(row) if row.root == told_of);
        if is_the_look && !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
            edit(&core, |settings| settings.max_running_jobs = 2).unwrap();
        }
    });
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    // No read comes first, so this save is the one that finds the file readable and makes the
    // start. It runs on a thread of its own, since one that is held up never comes back.
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let core = run.core.clone();
    let mut edited = loaded.clone();
    edited.active_root = Some(second.to_string_lossy().into_owned());
    std::thread::spawn(move || {
        let saved = core.save_settings(&SaveSettingsArgs { loaded, edited });
        let _ = saved_tx.send(saved.map(|_| ()));
    });
    saved_rx
        .recv_timeout(WAIT)
        .expect("the save waits for the one its own sink makes")
        .unwrap();
    let settings = run.core.settings().unwrap();
    assert_eq!(settings.max_running_jobs, 2);
    assert_eq!(settings.active_root.as_deref(), second.to_str());
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*second)));
}

#[test]
fn a_database_that_cannot_open_is_not_reported_once_the_library_is_no_longer_the_active_one() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    // The first library's database is locked by someone else, so the start's check of it waits
    // (five seconds) and then fails. The lock is a transaction in the file's old journal mode,
    // which a connection that wants WAL cannot get past.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let file = first.join(".arbor").join("arbor.db");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(file).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE; CREATE TABLE held (a);",
            )
            .unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(WAIT);
        })
    };
    locked_rx.recv_timeout(WAIT).unwrap();
    let run = setup.start();
    switch_to(&run.core, &second).unwrap();
    // The check is over once only the sign-in refresh is left.
    assert!(until(Duration::from_secs(60), || run
        .core
        .background_threads()
        <= 1));
    let _ = release_tx.send(());
    holder.join().unwrap();
    assert!(
        run.events
            .all()
            .iter()
            .all(|e| watch_error_of(e, &first).is_none()),
        "an error about a library no longer active: {:#?}",
        run.events.all()
    );
    // The log still says it.
    assert!(run.log().contains("can't be opened"), "{}", run.log());
}

// --- a sink may ask Core anything --------------------------------------------------------------------

#[test]
fn a_sink_that_asks_core_and_saves_settings_while_told_of_a_change_is_not_held_up() {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    let run = setup.start();
    let digest = run.library("elsewhere").join("d.md");
    fs::write(&digest, "# A title\n").unwrap();
    let answers = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let (core, answers) = (run.core.clone(), answers.clone());
        let (first, second, digest) = (first.clone(), second.clone(), digest.clone());
        run.events.on_event(move |event| {
            if !files_changed(event, &first) {
                return;
            }
            // What a window does when it is told: ask what is watched, read a title, switch.
            let watched = core.watched_root();
            let title = core.digest_title(&first, &digest);
            let saved = switch_to(&core, &second).is_ok();
            answers.lock().unwrap().push((watched, title, saved));
        });
    }
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*first)));
    run.watch.file_changed(&first, "a.pdf");
    assert!(
        until(WAIT, || !answers.lock().unwrap().is_empty()),
        "the sink was held up while it asked Core"
    );
    assert_eq!(
        answers.lock().unwrap().clone(),
        vec![(Some(first.clone()), Some("A title".to_string()), true)]
    );
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*second)));
}

#[test]
fn a_sink_told_of_a_job_a_raised_cap_starts_can_save_settings_in_answer() {
    // Two jobs, one place: the second waits. The stand-in worker holds a job until `go` is there.
    let worker = r#"
echo "$*" >> "$here/calls"
case "$1" in
  update|generate)
    echo '{"type":"run_started"}'
    n=0
    while [ ! -e "$here/go" ] && [ $n -lt 3000 ]; do sleep 0.02; n=$((n+1)); done
    echo '{"type":"run_done"}'
    ;;
  check-auth) echo '{"authenticated":true}' ;;
esac
"#;
    let (mut setup, root) = Setup::new().with_library("bio", true);
    setup.settings.as_mut().unwrap().max_running_jobs = 1;
    let setup = setup.with_worker(worker);
    core_support::make_repository(&root, None);
    let run = setup.start();
    let first = submit_update(&run.core, &root, "Bio", 1);
    let second = submit_update(&run.core, &root, "Chem", 2);
    let started = |id: String| move |event: &CoreEvent| matches!(event, CoreEvent::JobStarted(start) if start.job.as_str() == id);
    run.events.wait_until("the first job to start", |events| {
        events.iter().any(started(first.clone()))
    });
    assert_eq!(
        run.events.count(started(second.clone())),
        0,
        "the second job started at once"
    );

    // The app saves again when it is told the second job started, on the thread that told it.
    let saved_in_answer = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (core, saved_in_answer, is_second) = (
            run.core.clone(),
            saved_in_answer.clone(),
            started(second.clone()),
        );
        run.events.on_event(move |event| {
            if is_second(event) {
                edit(&core, |settings| settings.max_running_jobs = 3).unwrap();
                saved_in_answer.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
    }
    edit(&run.core, |settings| settings.max_running_jobs = 2).unwrap();
    assert!(
        until(WAIT, || saved_in_answer
            .load(std::sync::atomic::Ordering::SeqCst)),
        "the save that started the second job never got to tell the app"
    );
    assert_eq!(run.core.settings().unwrap().max_running_jobs, 3);
    fs::write(run.scratch.root.join("go"), "x").unwrap();
    run.events.wait_until("both jobs to end", |events| {
        job_ended(events, &first) && job_ended(events, &second)
    });
}

// --- a start with a broken part ----------------------------------------------------------------

#[test]
fn a_missing_active_library_still_starts_core_and_says_so_and_makes_nothing() {
    let (setup, gone) = Setup::new().with_library("gone", true);
    fs::remove_dir(&gone).unwrap();
    let run = setup.start();
    let text = format!("Library folder not found: {}", gone.display());
    run.events.wait_until("the watch error", |events| {
        events
            .iter()
            .any(|e| watch_error_of(e, &gone) == Some(&text))
    });
    // Nothing else is said about the folder: its database is not looked at, which would make it.
    assert!(
        !run.events.wait_for(NOTHING, |events| events
            .iter()
            .filter(|e| watch_error_of(e, &gone).is_some())
            .count()
            > 1),
        "the missing library was reported twice: {:#?}",
        run.events.all()
    );
    assert!(!gone.exists(), "the missing library was made");
    assert_eq!(run.core.watched_root(), None);
    // The thread says why it is ending just before it ends.
    assert!(until(WAIT, || run.core.watcher_threads() == 0));
    // Core runs: it answers and saves.
    assert_eq!(run.core.settings().unwrap().knowledge_roots.len(), 1);
    edit(&run.core, |settings| settings.max_running_jobs = 2).unwrap();
}

#[test]
fn a_search_database_that_cannot_open_still_starts_core_says_so_and_watches() {
    let (setup, root) = Setup::new().with_library("bio", true);
    fs::create_dir_all(root.join(".arbor")).unwrap();
    fs::write(
        root.join(".arbor").join("arbor.db"),
        "this is not a database file",
    )
    .unwrap();
    let (log, _) = capture_log();
    let expected = with_connection(&root, &log, |_| Ok(()))
        .expect_err("a file of text opened as a database")
        .message;
    let run = setup.start();
    run.events
        .wait_until("the database's watch error", |events| {
            events
                .iter()
                .any(|e| watch_error_of(e, &root) == Some(&expected))
        });
    // The folder is watched all the same.
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
}

#[test]
fn a_start_on_a_library_whose_database_files_are_links_out_writes_nothing_there_and_says_so() {
    // Core's own look at the active library's database, which no api function stands in front of.
    for at in [
        ".arbor/arbor.db",
        ".arbor/arbor.db-wal",
        ".arbor/arbor.db-shm",
        ".arbor/arbor.db-journal",
    ] {
        let (setup, root) = Setup::new().with_library("bio", true);
        let outside = common::link_out(&setup.scratch, &root, at);
        let before = common::tree_of(&outside);
        let run = setup.start();
        run.events
            .wait_until(&format!("the watch error for {at}"), |events| {
                events
                    .iter()
                    .any(|e| watch_error_of(e, &root) == Some("Invalid path"))
            });
        assert!(
            until(WAIT, || run.log().contains("can't be opened: Invalid path")),
            "{at}: the log does not say so: {}",
            run.log()
        );
        // Core still runs: it answers and saves.
        assert_eq!(run.core.settings().unwrap().knowledge_roots.len(), 1);
        edit(&run.core, |settings| settings.max_running_jobs = 2).unwrap();
        run.core.shutdown();
        assert_eq!(
            common::tree_of(&outside),
            before,
            "{at}: Core wrote outside the library"
        );
    }
}

#[test]
fn a_folder_nothing_can_be_made_in_still_starts_core_and_says_so() {
    // The folder exists but can't be opened: the database can't be made in it, and a watcher that
    // has to read it can't start where the system needs that.
    let (setup, root) = Setup::new().with_library("bio", true);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    let run = setup.start();
    let said = run.events.wait_for(WAIT, |events| {
        events.iter().any(|e| watch_error_of(e, &root).is_some())
    });
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(said, "no watch error: {:?}", run.events.all());
    assert_eq!(run.core.settings().unwrap().knowledge_roots.len(), 1);
}

#[test]
fn a_library_that_is_missing_at_start_is_not_made_and_the_others_are_looked_at() {
    let (setup, gone) = Setup::new().with_library("gone", false);
    let (setup, active) = setup.with_library("active", true);
    let (setup, other) = setup.with_library("other", false);
    for library in [&active, &other] {
        core_support::make_repository(library, None);
        let marker = jobs_running_marker_path(library).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "1").unwrap();
    }
    fs::remove_dir(&gone).unwrap();
    let run = setup.start();
    assert!(!gone.exists(), "the missing library was made");
    // The libraries on either side of the missing one had their stale marker taken away.
    for library in [&active, &other] {
        let marker = jobs_running_marker_path(library).unwrap();
        assert!(!marker.exists(), "{} was not looked at", library.display());
    }
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*active)));
    assert!(run
        .events
        .all()
        .iter()
        .all(|e| watch_error_of(e, &gone).is_none()));
}

#[test]
fn a_settings_folder_that_cannot_be_made_is_the_error_start_returns() {
    let setup = Setup::new();
    // A file where the folder's parent should be.
    fs::write(setup.scratch.root.join("config"), "in the way").unwrap();
    let folder = setup.scratch.dirs().config().to_path_buf();
    let error = match setup.try_start() {
        Ok(_) => panic!("Core started without a settings folder"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with(&format!(
            "could not make the settings folder {}: ",
            folder.display()
        )),
        "{}",
        error.message
    );
}

// --- the end ----------------------------------------------------------------------------------

/// A worker whose update waits until it is cancelled and says where it stands in a pipe.
fn waits_for_a_cancel(started: &Fifo) -> String {
    format!(
        r#"
echo "$*" >> "$here/calls"
cancel=""; prev=""
for a in "$@"; do
  if [ "$prev" = "--cancel-file" ]; then cancel=$a; fi
  prev=$a
done
case "$1" in
  update|generate)
    echo $$ > "$here/job-pid"
    printf x > '{}'
    n=0
    while [ ! -e "$cancel" ] && [ $n -lt 3000 ]; do sleep 0.02; n=$((n+1)); done
    if [ -e "$cancel" ]; then echo x > "$here/saw-cancel"; fi
    echo '{{"type":"cancelled"}}'
    ;;
  check-auth) echo '{{"authenticated":true}}' ;;
esac
"#,
        started.path().display()
    )
}

#[test]
fn shutdown_cancels_a_running_job_stops_the_watch_and_leaves_no_thread() {
    let scratch = Scratch::new();
    let started = Fifo::new(&scratch.root, "started");
    // Long enough that only a job that ends when it is asked to, and not one that is killed when
    // the time is up, lets the shutdown end sooner.
    let (setup, root) = Setup {
        scratch,
        quit_grace: Some(Duration::from_secs(10)),
        ..Setup::new()
    }
    .with_library("bio", true);
    let setup = setup.with_worker(&waits_for_a_cancel(&started));
    core_support::make_repository(&root, None);
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*root)));
    let id = submit_update(&run.core, &root, "Bio", 1);
    started.wait(WAIT);
    let begun = Instant::now();
    run.core.shutdown();
    let took = begun.elapsed();

    run.events
        .wait_until("the job's end", |events| job_ended(events, &id));
    let ended = run.events.all().into_iter().find_map(|event| match event {
        CoreEvent::JobFinished { job, status, .. } if job.as_str() == id => Some(status),
        _ => None,
    });
    assert_eq!(ended, Some(JobStatus::Cancelled));
    assert!(
        run.scratch.root.join("saw-cancel").exists(),
        "the job was not asked to cancel"
    );
    assert_eq!(run.core.watched_root(), None);
    assert_eq!(run.core.watcher_threads(), 0);
    assert_eq!(run.core.background_threads(), 0);
    let pid = pid_in(&run.scratch.root.join("job-pid")).expect("the job's worker wrote its id");
    assert!(wait_until_dead(pid, WAIT), "the job's worker still runs");
    // The job ended as soon as it was asked, so the ten seconds of grace were not used up.
    assert!(took < Duration::from_secs(4), "shutdown took {took:?}");
}

#[test]
fn shutdown_is_safe_right_after_start_twice_and_from_two_threads() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| run.core.shutdown());
        }
    });
    run.core.shutdown();
    assert_eq!(run.core.watcher_threads(), 0);
    assert_eq!(run.core.background_threads(), 0);
    assert_eq!(run.core.watched_root(), None);
    // Nothing starts again: a save after the end does not bring the watch back.
    let _ = edit(&run.core, |settings| settings.max_running_jobs = 4);
    assert_eq!(run.core.watcher_threads(), 0);
}

#[test]
fn a_core_that_is_dropped_without_shutdown_ends_its_threads() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let (_scratch, events, _secrets, core) = setup.start_unguarded().unwrap();
    assert!(until(WAIT, || core.watched_root().as_deref() == Some(&*root)));
    assert!(Arc::strong_count(&events) > 1);
    drop(core);
    // Every thread of Core let go of the sink it held, so none is left.
    assert!(
        until(WAIT, || Arc::strong_count(&events) == 1),
        "Core's threads still hold the sink: {}",
        Arc::strong_count(&events)
    );
}

// --- awkward values -----------------------------------------------------------------------

#[test]
fn awkward_paths_given_to_core_get_an_answer_or_an_error_and_make_nothing() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    // The start makes the library's own folder for its search database; what follows makes nothing.
    assert!(until(WAIT, || root.join(".arbor").is_dir()));
    let names = |dir: &std::path::Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    for value in awkward::paths() {
        let place = root.join(&value);
        let before = names(&root);
        // No library has an email here: the answer is the fallback, or git could not be run.
        match run.core.user_area(&place) {
            Ok(area) => assert_eq!(area.dirname(), "arbor@localhost", "{value:?}"),
            Err(error) => assert_eq!(error.kind, ErrorKind::Io, "{value:?}"),
        }
        assert_eq!(run.core.digest_title(&root, &place), None, "{value:?}");
        assert_eq!(names(&root), before, "{value:?} made a file");
    }
    run.scratch.assert_decoy_empty();
}

#[test]
fn awkward_numbers_in_the_settings_give_a_cap_between_one_and_six() {
    for value in awkward::NUMBERS {
        let (setup, _root) = Setup::new().with_library("bio", true);
        let mut text = serde_json::to_value(setup.settings.as_ref().unwrap()).unwrap();
        // A value that is a number in JSON is written as one, any other as a string.
        let as_json = serde_json::from_str(value).unwrap_or(serde_json::json!(value));
        text["max_running_jobs"] = as_json;
        let folder = setup.scratch.dirs().config().to_path_buf();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("settings.json"), text.to_string()).unwrap();
        let run = Setup {
            settings: None,
            ..setup
        }
        .start();
        let cap = run.core.settings().unwrap().max_running_jobs;
        assert!((1..=6).contains(&cap), "{value:?} gave {cap}");
    }
}

#[test]
fn awkward_text_in_a_digest_gives_its_first_heading_or_none() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    let digest = root.join("digest.md");
    let long = "x".repeat(10_000);
    let expected: [Option<&str>; 10] = [
        None,
        None,
        Some("a"),
        Some("tab\there"),
        Some("a\u{0}b"),
        Some("👩‍👩‍👧"),
        Some("אבג"),
        Some("<script>"),
        Some("'; --"),
        Some(&long),
    ];
    for (value, expected) in awkward::texts().iter().zip(expected) {
        fs::write(&digest, format!("# {value}\n")).unwrap();
        // Another library is named, which nothing watches, so each call reads the file.
        let title = run
            .core
            .digest_title(&library_in(&run.scratch, "elsewhere"), &digest);
        assert_eq!(title.as_deref(), expected, "{value:?}");
    }
}

#[test]
fn awkward_ids_given_as_a_provider_are_asked_of_the_worker_or_refused_with_an_error() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let run = setup.start();
    let mut ids: Vec<String> = awkward::paths();
    ids.extend(
        [
            "0",
            "-1",
            "not-a-uuid",
            "00000000-0000-0000-0000-000000000000",
            "id with space",
        ]
        .map(String::from),
    );
    for id in ids {
        run.core.key_changed(&id);
        let answer = run
            .core
            .check_sign_in(&id, arbor_core::SignInCheck::Forced)
            .expect("a forced check always runs");
        if id.contains('\0') || id.contains('\n') {
            // A name the worker can't be given.
            let _ = answer;
        } else {
            assert!(answer.is_ok(), "{id:?}: {answer:?}");
        }
    }
    run.scratch.assert_decoy_empty();
}
