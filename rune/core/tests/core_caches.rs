//! Core's caches: the git email of each library and the digest titles. Each is kept until the
//! thing that makes it stale happens, and that thing, and nothing else, drops it.
//!
//! A digest title is read from a file of a library that is not the one watched, so a change to the
//! file is seen by no one: the title the test gets is the cached one until something drops the
//! cache, and a new one after. What drops it is then made to happen in the watched library (the
//! test tells the watch what the system would report), or through the runner.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arbor_core::chat_threads::ChatThreads;
use arbor_core::job_hub::ManualSync;
use arbor_core::job_scheduler::SyncOutcome;
use arbor_core::library_paths::UserNames;
use arbor_core::reading_state::ReadingState;
use arbor_core::SystemClock;
use common::library_in;
use common::standin::{is_in_group, is_own_child, pid_in, sh, wait_until_dead};
use core_support::{
    edit, files_changed, hold_the_watch_thread_of, job_ended, make_repository, set_email,
    submit_update, switch_to, until, Running, Setup, NOTHING, WAIT,
};

/// Two libraries (the first watched), and a digest in a third that nothing watches, whose title
/// is "One".
struct Titles {
    run: Running,
    watched: PathBuf,
    other: PathBuf,
    digest: PathBuf,
}

fn titles() -> Titles {
    titles_with(None)
}

/// As `titles`, with the stand-in the worker runs as when it is not the usual one.
fn titles_with(worker: Option<&str>) -> Titles {
    let (setup, watched) = Setup::new().with_library("watched", true);
    let (mut setup, other) = setup.with_library("other", false);
    if let Some(body) = worker {
        setup = setup.with_worker(body);
    }
    // What the watched library holds when the watch starts, so no folder is made while a test
    // reads titles: a new folder may hold digests, and drops them.
    make_repository(&watched, None);
    fs::create_dir_all(watched.join("Bio").join("digests")).unwrap();
    let run = setup.start();
    assert!(until(WAIT, || run.core.watched_root().as_deref()
        == Some(&*watched)));
    let place = library_in(&run.scratch, "unwatched");
    let digest = place.join("digest.md");
    fs::write(&digest, "# One\n").unwrap();
    Titles {
        run,
        watched,
        other,
        digest,
    }
}

impl Titles {
    fn title(&self) -> Option<String> {
        self.run.core.digest_title(&self.watched, &self.digest)
    }

    /// Reads the title once, so it is kept, then changes the file to "Two" where nothing sees it.
    fn keep_one_and_change_the_file(&self) {
        assert_eq!(self.title().as_deref(), Some("One"));
        fs::write(&self.digest, "# Two\n").unwrap();
        assert_eq!(
            self.title().as_deref(),
            Some("One"),
            "the title was read again without a reason"
        );
    }

    fn is_two(&self) -> bool {
        self.title().as_deref() == Some("Two")
    }
}

#[test]
fn a_file_that_is_no_digest_and_is_not_reported_leaves_the_titles_alone() {
    let t = titles();
    t.keep_one_and_change_the_file();
    // A file that is no Markdown, and one in git's own folder: neither is a digest, and neither is
    // reported.
    t.run
        .write_and_report(&t.watched, ".git/notes.md", "# Git\n");
    t.run.write_and_report(&t.watched, "notes.txt", "text");
    assert!(
        !until(NOTHING, || t.is_two()),
        "a file that is no digest dropped the titles"
    );
    assert_eq!(t.run.events.count(|e| files_changed(e, &t.watched)), 0);
    // The watch was listening all along: a digest's change drops them.
    t.run.write_and_report(&t.watched, "d.md", "# Changed\n");
    assert!(
        until(WAIT, || t.is_two()),
        "the watch never looked at the digest"
    );
}

#[test]
fn a_markdown_file_that_changes_in_the_library_drops_the_titles_even_in_a_folder_of_arbor() {
    let t = titles();
    t.keep_one_and_change_the_file();
    // The folder of digests is no part of the report: only the digest's own change can drop them.
    t.run
        .write_and_report(&t.watched, "Bio/digests/d.md", "# Changed\n");
    assert!(
        until(WAIT, || t.is_two()),
        "the titles were not dropped by a digest"
    );
    assert!(
        !t.run.events.wait_for(NOTHING, |events| events
            .iter()
            .any(|e| files_changed(e, &t.watched))),
        "a file in a folder of Arbor was reported"
    );
}

#[test]
fn titles_are_dropped_when_files_are_reported_changed() {
    let t = titles();
    t.keep_one_and_change_the_file();
    t.run.watch.file_changed(&t.watched, "a.pdf");
    t.run.events.wait_until("the report of the PDF", |events| {
        events.iter().any(|e| files_changed(e, &t.watched))
    });
    // The drop came before the report was announced: no wait is needed.
    assert!(t.is_two(), "the titles were kept after a report");
}

#[test]
fn titles_are_dropped_when_a_job_ends() {
    // A job that fails commits nothing, so no change of files comes with its end: only the end
    // itself can drop the titles.
    let t = titles_with(Some(
        "echo \"$*\" >> \"$here/calls\"\ncase \"$1\" in\n  update|generate) echo 'no model' >&2; exit 3 ;;\n  check-auth) echo '{\"authenticated\":true}' ;;\nesac",
    ));
    t.keep_one_and_change_the_file();
    let id = submit_update(&t.run.core, &t.watched, "Bio", 1);
    t.run
        .events
        .wait_until("the job's end", |events| job_ended(events, &id));
    // The drop came before the end was announced: no wait is needed.
    assert!(t.is_two());
}

#[test]
fn titles_are_dropped_when_a_sync_ends_or_stops_on_a_conflict_and_not_when_it_starts() {
    let t = titles();
    t.keep_one_and_change_the_file();
    let hub = t.run.core.runner().hub();
    let root = t.watched.to_string_lossy().into_owned();
    assert!(matches!(hub.begin_manual_sync(&root), ManualSync::Begun));
    assert_eq!(
        t.title().as_deref(),
        Some("One"),
        "the start of a sync dropped the titles"
    );
    hub.sync_done(&root, SyncOutcome::Ok);
    // The drop came before the end was announced: no wait is needed.
    assert!(t.is_two());

    // A sync that stops on a conflict drops them as well.
    fs::write(&t.digest, "# Three\n").unwrap();
    assert!(t.is_two());
    hub.hold_for_conflict(&root);
    assert_eq!(t.title().as_deref(), Some("Three"));
}

#[test]
fn titles_are_dropped_when_the_active_library_is_switched_and_not_by_another_save() {
    let t = titles();
    t.keep_one_and_change_the_file();
    edit(&t.run.core, |settings| settings.max_running_jobs = 4).unwrap();
    assert_eq!(
        t.title().as_deref(),
        Some("One"),
        "a save that switched nothing dropped them"
    );

    switch_to(&t.run.core, &t.other).unwrap();
    // Asked for the library now active: the title kept while the other library was active is gone.
    assert_eq!(
        t.run.core.digest_title(&t.other, &t.digest).as_deref(),
        Some("Two"),
        "the switch did not drop the titles"
    );
    // The old library is no longer watched, so nothing is kept for it: each call reads the file.
    // (Another digest: the one above was kept for the library now watched.)
    let second = t.digest.with_file_name("second.md");
    fs::write(&second, "# Three\n").unwrap();
    assert_eq!(
        t.run.core.digest_title(&t.watched, &second).as_deref(),
        Some("Three")
    );
    fs::write(&second, "# Four\n").unwrap();
    assert_eq!(
        t.run.core.digest_title(&t.watched, &second).as_deref(),
        Some("Four"),
        "a title was kept for a library that is no longer watched"
    );
}

#[test]
fn nothing_is_kept_for_a_library_that_is_not_watched() {
    let t = titles();
    assert_eq!(
        t.run.core.digest_title(&t.other, &t.digest).as_deref(),
        Some("One")
    );
    fs::write(&t.digest, "# Two\n").unwrap();
    assert_eq!(
        t.run.core.digest_title(&t.other, &t.digest).as_deref(),
        Some("Two")
    );
}

#[test]
fn a_title_read_while_the_active_library_is_switched_is_not_served_for_the_library_left() {
    // Readers ask for the title of a digest of the library being left, as fast as they can, while
    // the active library is switched. The watch thread of the library left is held in the sink,
    // so the drop it makes when it ends can't come: only the switch can clear what a reader kept.
    // Whatever the readers and the switch do to each other, the title asked for afterwards is the
    // file's.
    for round in 0..60 {
        let (setup, left) = Setup::new().with_library("left", true);
        let (setup, next) = setup.with_library("next", false);
        let run = setup.start();
        assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*left)));
        let digest = left.join("digest.md");
        fs::write(&digest, "# One\n").unwrap();
        let release = hold_the_watch_thread_of(&run, &left);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = run.core.digest_title(&left, &digest);
                    }
                });
            }
            switch_to(&run.core, &next).unwrap();
            assert!(until(WAIT, || run.core.watched_root().as_deref() == Some(&*next)));
            stop.store(true, Ordering::SeqCst);
        });
        fs::write(&digest, "# Two\n").unwrap();
        assert_eq!(
            run.core.digest_title(&left, &digest).as_deref(),
            Some("Two"),
            "round {round}: a title read while the library was left is still served"
        );
        release.send(()).unwrap();
    }
}

// --- the git email --------------------------------------------------------------------------------

fn dirname(run: &Running, root: &Path) -> String {
    run.core.user_area(root).unwrap().dirname().to_string()
}

#[test]
fn the_git_email_is_asked_once_for_each_library_and_dropped_by_a_save_or_a_switch() {
    let (setup, first) = Setup::new().with_library("first", true);
    let (setup, second) = setup.with_library("second", false);
    make_repository(&first, Some("one@example.com"));
    make_repository(&second, Some("two@example.com"));
    let run = setup.start();
    assert_eq!(dirname(&run, &first), "one@example.com");
    assert_eq!(dirname(&run, &second), "two@example.com");

    // A change made outside the app is not seen until something drops the cache.
    set_email(&first, Some("changed@example.com"));
    set_email(&second, Some("also-changed@example.com"));
    assert_eq!(dirname(&run, &first), "one@example.com");
    assert_eq!(dirname(&run, &second), "two@example.com");

    // Any save drops them, a switch too.
    edit(&run.core, |settings| settings.max_running_jobs = 5).unwrap();
    assert_eq!(dirname(&run, &first), "changed@example.com");
    set_email(&first, Some("again@example.com"));
    assert_eq!(dirname(&run, &first), "changed@example.com");
    switch_to(&run.core, &second).unwrap();
    assert_eq!(dirname(&run, &first), "again@example.com");
    assert_eq!(dirname(&run, &second), "also-changed@example.com");
}

#[test]
fn a_library_with_no_git_email_gets_the_fallback_and_keeps_it_until_a_save() {
    let (setup, bare) = Setup::new().with_library("bare", true);
    make_repository(&bare, None);
    let run = setup.start();
    assert_eq!(dirname(&run, &bare), "arbor@localhost");
    set_email(&bare, Some("late@example.com"));
    assert_eq!(dirname(&run, &bare), "arbor@localhost");
    edit(&run.core, |settings| settings.max_running_jobs = 2).unwrap();
    assert_eq!(dirname(&run, &bare), "late@example.com");
}

/// How many files lie under `dir`, at any depth.
fn files_under(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path)
            } else {
                1
            }
        })
        .sum()
}

#[test]
fn a_chat_and_the_reading_state_use_the_email_core_remembers_until_a_save() {
    let (setup, root) = Setup::new().with_library("bio", true);
    make_repository(&root, Some("one@example.com"));
    let run = setup.start();
    let names = run.core.user_names();
    let clock = SystemClock;
    let chats = ChatThreads {
        names: &names,
        clock: &clock,
    };
    let reading = ReadingState {
        names: &names,
        clock: &clock,
    };
    let folder = |email: &str| root.join(".arbor").join("users").join(email);

    reading.write(&root, "Bio/digests/a.md", 0.5).unwrap();
    assert_eq!(files_under(&folder("one@example.com")), 1);

    // The email changes where nothing sees it. A chat and a reading-state write start no git:
    // they go to the folder of the email Core remembers.
    set_email(&root, Some("two@example.com"));
    chats.create(&root, "Bio", "ask").unwrap();
    reading.write(&root, "Bio/digests/b.md", 0.5).unwrap();
    assert!(
        !folder("two@example.com").exists(),
        "git was asked again: {:?}",
        fs::read_dir(root.join(".arbor").join("users")).map(|d| d.count())
    );
    assert!(files_under(&folder("one@example.com")) >= 2);

    // A save drops what Core remembers: the next call asks git once, and the next only that.
    edit(&run.core, |settings| settings.max_running_jobs = 3).unwrap();
    reading.write(&root, "Bio/digests/c.md", 0.5).unwrap();
    assert_eq!(files_under(&folder("two@example.com")), 1);
    set_email(&root, Some("three@example.com"));
    chats.create(&root, "Bio", "ask").unwrap();
    assert!(!folder("three@example.com").exists(), "git was asked again");
    assert!(files_under(&folder("two@example.com")) >= 2);
}

/// A `git` standing in for the real one in the scratch home, where the `PATH` Core gives its
/// children looks first: it writes its id and its own child's id, and neither ends by itself.
fn a_git_that_hangs(setup: &Setup) {
    let root = &setup.scratch.root;
    sh(
        &setup.scratch.decoy_home.join(".local/bin"),
        "git",
        &format!(
            "echo $$ > '{root}/git-pid'\ntrap '' TERM\n( trap '' TERM; sleep 300 ) &\necho $! > '{root}/git-child'\nwhile true; do sleep 0.05; done",
            root = root.display()
        ),
    );
}

#[test]
fn quit_now_ends_a_git_that_core_started_and_the_process_it_made() {
    let setup = Setup::new();
    a_git_that_hangs(&setup);
    let root = setup.scratch.root.clone();
    let library = library_in(&setup.scratch, "bio");
    fs::create_dir_all(&library).unwrap();
    let run = setup.start();
    // Core asks `git` for the library's user folder, on a thread of the test's.
    let asking = {
        let core = run.core.clone();
        std::thread::spawn(move || core.user_names().dirname(&library))
    };
    let (pid, child) = {
        let wait = |name: &str| {
            let path = root.join(name);
            assert!(
                until(WAIT, || pid_in(&path).is_some()),
                "{name} never wrote"
            );
            pid_in(&path).unwrap()
        };
        (wait("git-pid"), wait("git-child"))
    };
    assert!(is_own_child(pid), "{pid} is not a child of this test");
    assert!(is_in_group(child, pid), "{child} is not in {pid}'s group");
    // Entered in the fleet just after the process is made: the stand-in can be a moment ahead. The
    // group is its own, so it is this `git` that is entered, whatever else Core has running.
    assert!(
        until(WAIT, || run.core.fleet().groups().contains(&pid)),
        "the git was not entered in Core's fleet"
    );

    let begun = Instant::now();
    run.core.quit_now();
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "{:?}",
        begun.elapsed()
    );
    assert!(
        wait_until_dead(pid, WAIT),
        "the git Core started outlived quit_now"
    );
    assert!(
        wait_until_dead(child, WAIT),
        "the process that git made outlived quit_now"
    );
    // The entry goes when the thread that waits for the process has seen it end.
    assert!(until(WAIT, || run.core.fleet().counts() == (0, 0)));
    // The question ends, whatever it answers: a git that was killed has no email to give.
    let _ = asking.join().unwrap();
}
