//! What a save that takes a library out of the settings ends, with no window: its jobs (the waiting
//! ones too), its queued grades and its search connection; and what does not start for it
//! afterwards. A folder that is still listed under another name has not left, and a library that
//! is added back at once keeps what it starts then.
//!
//! The worker is a stand-in that holds a job of a library at a pipe of its own until the test lets
//! it go, and ends it cancelled when its cancel file is there by then.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use arbor_core::api::jobs::{start_study_job, StartStudyJobArgs};
use arbor_core::events::{CoreEvent, JobStatus};
use arbor_core::{ApiError, Core, Timings};
use common::fds::open_descriptors_of;
use common::standin::Fifo;
use core_support::{
    edit, job_ended, list, make_repository, submit_update, until, Running, Setup, WAIT,
};

/// Every call is written to `calls`. A job of a library waits at `started-<name>`/`go-<name>` while
/// `hold-<name>` is there (the first one only: the file is taken away), `<name>` being the last
/// part of the library's folder. A sign-in check waits at `cstarted`/`cgo` while `hold-check` is
/// there (the first one only).
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth)
    if mv "$here/hold-check" "$here/held-check" 2>/dev/null; then printf x > "PIPES/cstarted"; read -r _ < "PIPES/cgo"; fi
    echo '{"authenticated":true,"reason":""}' ;;
  update|generate)
    root=""; cancel=""; prev=""
    for a in "$@"; do
      if [ "$prev" = "--root" ]; then root="$a"; fi
      if [ "$prev" = "--cancel-file" ]; then cancel="$a"; fi
      prev="$a"
    done
    name=$(basename "$root")
    echo '{"type":"run_started"}'
    if mv "$here/hold-$name" "$here/held-$name" 2>/dev/null; then printf x > "PIPES/started-$name"; read -r _ < "PIPES/go-$name"; fi
    if [ -n "$cancel" ] && [ -e "$cancel" ]; then echo '{"type":"cancelled"}'; else echo '{"type":"run_done"}'; fi ;;
  sync) echo '{"ok":true,"action":"pushed"}' ;;
  apply-auto-names) echo '[]' ;;
esac
"#;

struct Rig {
    run: Running,
    a: PathBuf,
    b: PathBuf,
    /// The pipes a held job writes to when it has started and reads from to go on, by library.
    started: HashMap<&'static str, Fifo>,
    go: HashMap<&'static str, Fifo>,
    /// The pipes a held sign-in check writes to when it has begun and reads from to go on.
    cstarted: Fifo,
    cgo: Fifo,
}

fn make_library(root: &Path) {
    make_repository(root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join("Bio/digests/a.md"), "# Cells\n").unwrap();
}

fn start(prepare: impl FnOnce(&mut Setup, &Path, &Path)) -> Rig {
    let setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let names = ["a", "b", "a-link"];
    let started: HashMap<_, _> = names
        .iter()
        .map(|name| (*name, Fifo::new(&pipes, &format!("started-{name}"))))
        .collect();
    let go: HashMap<_, _> = names
        .iter()
        .map(|name| (*name, Fifo::new(&pipes, &format!("go-{name}"))))
        .collect();
    let (cstarted, cgo) = (Fifo::new(&pipes, "cstarted"), Fifo::new(&pipes, "cgo"));
    let (setup, a) = setup.with_library("a", true);
    let (mut setup, b) = setup.with_library("b", false);
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.timings = Some(Timings::fast());
    {
        let settings = setup.settings.as_mut().unwrap();
        settings.provider_id = "claude".into();
        settings.model_id = Some("m1".into());
    }
    make_library(&a);
    make_library(&b);
    prepare(&mut setup, &a, &b);
    let run = setup.start();
    run.events.wait_until("the first sign-in look", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AuthChanged { .. }))
    });
    Rig {
        run,
        a,
        b,
        started,
        go,
        cstarted,
        cgo,
    }
}

impl Rig {
    fn core(&self) -> &Core {
        &self.run.core
    }

    fn hold(&self, name: &str) {
        fs::write(self.run.scratch.root.join(format!("hold-{name}")), "").unwrap();
    }

    fn started(&self, name: &str) -> &Fifo {
        &self.started[name]
    }

    fn go(&self, name: &str) -> &Fifo {
        &self.go[name]
    }

    /// Takes the library at `root` out of the settings (and makes the other the active one).
    fn remove(&self, root: &Path, active: &Path) {
        let path = root.to_string_lossy().into_owned();
        let active = active.to_string_lossy().into_owned();
        edit(self.core(), |settings| {
            settings.knowledge_roots.retain(|entry| entry.path != path);
            settings.active_root = Some(active.clone());
            settings.knowledge_root = Some(active);
        })
        .unwrap();
    }

    fn add_back(&self, root: &Path) {
        edit(self.core(), |settings| list(settings, root, false)).unwrap();
    }

    /// How a job ended, once it has.
    fn status(&self, job: &str) -> JobStatus {
        self.run
            .events
            .wait_until("the job to end", |events| job_ended(events, job));
        self.run
            .events
            .all()
            .iter()
            .find_map(|event| match event {
                CoreEvent::JobFinished {
                    job: id, status, ..
                } if id.as_str() == job => Some(*status),
                _ => None,
            })
            .unwrap()
    }

    fn calls_in(&self, command: &str, root: &Path) -> usize {
        self.run
            .calls_to(command)
            .iter()
            .filter(|call| call.contains(root.to_str().unwrap()))
            .count()
    }
}

#[test]
fn a_save_that_drops_a_library_cancels_its_waiting_and_its_running_jobs_and_no_other() {
    let rig = start(|_, _, _| {});
    rig.hold("a");
    rig.hold("b");
    let (running, waiting, theirs) = (
        submit_update(rig.core(), &rig.a, "Bio", 1),
        submit_update(rig.core(), &rig.a, "Bio", 2),
        submit_update(rig.core(), &rig.b, "Bio", 3),
    );
    rig.started("a").wait(WAIT);
    rig.started("b").wait(WAIT);
    rig.remove(&rig.a, &rig.b);
    // The job that waited ends cancelled at once, without a worker; the one that runs is told to
    // stop and ends when its worker does.
    assert_eq!(rig.status(&waiting), JobStatus::Cancelled);
    assert!(!job_ended(&rig.run.events.all(), &running));
    rig.go("a").signal(WAIT);
    assert_eq!(rig.status(&running), JobStatus::Cancelled);
    assert_eq!(
        rig.calls_in("update", &rig.a),
        1,
        "the waiting job never reached the worker"
    );
    // The other library's job goes on, and is not told to stop.
    assert!(!job_ended(&rig.run.events.all(), &theirs));
    rig.go("b").signal(WAIT);
    assert_eq!(rig.status(&theirs), JobStatus::Succeeded);
}

#[test]
fn nothing_starts_for_a_library_that_left_neither_a_released_job_nor_an_owed_sync() {
    let rig = start(|_, _, _| {});
    // An owed sync is run for a library that is listed: both libraries owe one when their job
    // ends, and only the listed one has it run.
    rig.hold("a");
    rig.hold("b");
    let (job_a, job_b) = (
        submit_update(rig.core(), &rig.a, "Bio", 1),
        submit_update(rig.core(), &rig.b, "Bio", 2),
    );
    rig.started("a").wait(WAIT);
    rig.started("b").wait(WAIT);
    rig.core()
        .runner()
        .hub()
        .note_commit(rig.a.to_str().unwrap());
    rig.core()
        .runner()
        .hub()
        .note_commit(rig.b.to_str().unwrap());
    rig.remove(&rig.a, &rig.b);
    rig.go("a").signal(WAIT);
    rig.go("b").signal(WAIT);
    rig.status(&job_a);
    rig.status(&job_b);
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(rig.calls_in("sync", &rig.b), 1, "a listed library syncs");
    assert_eq!(
        rig.calls_in("sync", &rig.a),
        0,
        "the library that left does not"
    );
    // A job the hub releases for it afterwards ends cancelled without a worker.
    let later = submit_update(rig.core(), &rig.a, "Bio", 4);
    assert_eq!(rig.status(&later), JobStatus::Cancelled);
    assert_eq!(
        rig.calls_in("update", &rig.a),
        1,
        "only the first job of it ran"
    );
}

#[test]
fn a_folder_still_listed_under_another_name_keeps_its_jobs() {
    let rig = start(|setup, a, _| {
        // A link to the library, listed as a library of its own.
        let link = a.parent().unwrap().join("a-link");
        symlink(a, &link).unwrap();
        list(setup.settings.as_mut().unwrap(), &link, false);
    });
    let link = rig.a.parent().unwrap().join("a-link");
    rig.hold("a");
    let job = submit_update(rig.core(), &rig.a, "Bio", 1);
    rig.started("a").wait(WAIT);
    // The entry the job goes by is taken out; the link to the same folder stays listed.
    rig.remove(&rig.a, &link);
    rig.go("a").signal(WAIT);
    assert_eq!(
        rig.status(&job),
        JobStatus::Succeeded,
        "the folder is still in the settings under its other name"
    );
}

#[test]
fn a_job_that_goes_by_another_name_of_the_folder_that_left_is_cancelled_too() {
    let rig = start(|_, a, _| {
        // A link to the library that no entry of the settings names.
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    rig.hold("a-link");
    let job = submit_update(rig.core(), &link, "Bio", 1);
    rig.started("a-link").wait(WAIT);
    rig.remove(&rig.a, &rig.b);
    rig.go("a-link").signal(WAIT);
    assert_eq!(rig.status(&job), JobStatus::Cancelled);
}

#[test]
fn a_library_removed_and_added_back_at_once_loses_its_old_job_and_not_the_new_one() {
    let rig = start(|_, _, _| {});
    rig.hold("a");
    let old = submit_update(rig.core(), &rig.a, "Bio", 1);
    rig.started("a").wait(WAIT);
    rig.remove(&rig.a, &rig.b);
    rig.add_back(&rig.a);
    // The new job waits behind the old one, which is still ending.
    let new = submit_update(rig.core(), &rig.a, "Bio", 2);
    rig.go("a").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    assert_eq!(rig.status(&new), JobStatus::Succeeded);
    assert_eq!(rig.calls_in("update", &rig.a), 2);
}

#[test]
fn once_its_jobs_have_ended_no_descriptor_to_the_library_s_database_is_open() {
    let rig = start(|_, _, _| {});
    rig.hold("a");
    let job = submit_update(rig.core(), &rig.a, "Bio", 1);
    rig.started("a").wait(WAIT);
    let database = rig.a.join(".arbor/arbor.db");
    assert!(database.exists(), "the job's row is in the database");
    rig.remove(&rig.a, &rig.b);
    rig.go("a").signal(WAIT);
    rig.status(&job);
    assert!(rig.core().runner().wait_idle(WAIT));
    assert!(
        until(WAIT, || open_descriptors_of(&database) == 0),
        "a connection to the library's database is still open"
    );
}

// --- a library the settings spell another way than its jobs do -----------------------------------

/// A rig whose settings list library `a` with a trailing slash, as a hand-edited file may, while
/// the jobs of it go by the name without one.
fn start_with_a_listed_with_a_slash() -> (Rig, String) {
    let rig = start(|setup, a, _| {
        let settings = setup.settings.as_mut().unwrap();
        let plain = a.to_string_lossy().into_owned();
        let slashed = format!("{plain}/");
        for entry in &mut settings.knowledge_roots {
            if entry.path == plain {
                entry.path = slashed.clone();
            }
        }
        settings.active_root = Some(slashed.clone());
        settings.knowledge_root = Some(slashed);
    });
    let slashed = format!("{}/", rig.a.to_string_lossy());
    (rig, slashed)
}

impl Rig {
    /// Takes the entry of the settings that is spelled `listed` out of them, and makes `active`
    /// the active library.
    fn remove_listed(&self, listed: &str, active: &Path) {
        let active = active.to_string_lossy().into_owned();
        edit(self.core(), |settings| {
            settings
                .knowledge_roots
                .retain(|entry| entry.path != listed);
            settings.active_root = Some(active.clone());
            settings.knowledge_root = Some(active);
        })
        .unwrap();
    }

    fn add_back_listed(&self, listed: &str) {
        edit(self.core(), |settings| {
            list(settings, listed.as_ref(), false)
        })
        .unwrap();
    }

    fn note_commit(&self, root: &Path) {
        self.core()
            .runner()
            .hub()
            .note_commit(root.to_str().unwrap());
    }
}

#[test]
fn a_library_listed_with_a_trailing_slash_that_is_removed_and_added_back_runs_its_new_job_and_its_owed_sync(
) {
    let (rig, slashed) = start_with_a_listed_with_a_slash();
    rig.hold("a");
    let old = submit_update(rig.core(), &rig.a, "Bio", 1);
    rig.started("a").wait(WAIT);
    rig.remove_listed(&slashed, &rig.b);
    rig.add_back_listed(&slashed);
    // The new job waits behind the old one, which is still ending.
    let new = submit_update(rig.core(), &rig.a, "Bio", 2);
    rig.note_commit(&rig.a);
    rig.go("a").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    assert_eq!(
        rig.status(&new),
        JobStatus::Succeeded,
        "the library is listed again"
    );
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(rig.calls_in("update", &rig.a), 2);
    assert_eq!(rig.calls_in("sync", &rig.a), 1, "its owed sync runs");
}

#[test]
fn a_library_listed_with_a_trailing_slash_that_stays_removed_starts_no_job_and_no_sync() {
    let (rig, slashed) = start_with_a_listed_with_a_slash();
    rig.hold("a");
    let old = submit_update(rig.core(), &rig.a, "Bio", 1);
    rig.started("a").wait(WAIT);
    rig.note_commit(&rig.a);
    rig.remove_listed(&slashed, &rig.b);
    // A save that has nothing to do with it does not give the library back.
    edit(rig.core(), |_| {}).unwrap();
    rig.go("a").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    let later = submit_update(rig.core(), &rig.a, "Bio", 2);
    assert_eq!(rig.status(&later), JobStatus::Cancelled);
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(rig.calls_in("update", &rig.a), 1, "only the first job ran");
    assert_eq!(rig.calls_in("sync", &rig.a), 0);
}

#[test]
fn a_job_that_goes_by_an_unlisted_link_is_given_back_when_the_library_is_added_back() {
    let rig = start(|_, a, _| {
        // A link to the library that no entry of the settings names.
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    let listed = rig.a.to_string_lossy().into_owned();
    rig.hold("a-link");
    let old = submit_update(rig.core(), &link, "Bio", 1);
    rig.started("a-link").wait(WAIT);
    rig.remove_listed(&listed, &rig.b);
    rig.add_back_listed(&listed);
    let new = submit_update(rig.core(), &link, "Bio", 2);
    rig.note_commit(&link);
    rig.go("a-link").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    assert_eq!(
        rig.status(&new),
        JobStatus::Succeeded,
        "the folder is listed again, and its link's job with it"
    );
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(rig.calls_in("sync", &link), 1, "its owed sync runs");
}

#[test]
fn a_job_that_goes_by_an_unlisted_link_of_a_library_that_stays_removed_starts_nothing() {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    let listed = rig.a.to_string_lossy().into_owned();
    rig.hold("a-link");
    let old = submit_update(rig.core(), &link, "Bio", 1);
    rig.started("a-link").wait(WAIT);
    rig.note_commit(&link);
    rig.remove_listed(&listed, &rig.b);
    // A save that has nothing to do with it does not give the library back.
    edit(rig.core(), |_| {}).unwrap();
    rig.go("a-link").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    let later = submit_update(rig.core(), &link, "Bio", 2);
    assert_eq!(rig.status(&later), JobStatus::Cancelled);
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(rig.calls_in("update", &link), 1);
    assert_eq!(rig.calls_in("sync", &link), 0);
}

#[test]
fn a_job_that_goes_by_an_unlisted_link_is_given_back_when_the_folder_is_listed_by_that_link() {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    let listed = rig.a.to_string_lossy().into_owned();
    rig.hold("a-link");
    let old = submit_update(rig.core(), &link, "Bio", 1);
    rig.started("a-link").wait(WAIT);
    rig.remove_listed(&listed, &rig.b);
    // The folder comes back under the name the job goes by, not the one that left.
    rig.add_back_listed(&link.to_string_lossy());
    let new = submit_update(rig.core(), &link, "Bio", 2);
    rig.go("a-link").signal(WAIT);
    assert_eq!(rig.status(&old), JobStatus::Cancelled);
    assert_eq!(rig.status(&new), JobStatus::Succeeded);
}

// --- a start that is between its last look and its job when the library leaves -------------------

impl Rig {
    /// The calls of `command` that name exactly the folder `root`: a link's calls name it as a
    /// longer path, which `calls_in` counts too.
    fn calls_by(&self, command: &str, root: &Path) -> usize {
        let name = root.to_str().unwrap();
        self.run
            .calls_to(command)
            .iter()
            .filter(|call| call.split(' ').any(|part| part == name))
            .count()
    }

    /// The user's own start of Bio's flashcards in the library at `root`, as the screen makes it.
    /// It runs on a thread of its own: the start waits for its sign-in check.
    fn start_flashcards(&self, root: &Path) -> std::thread::JoinHandle<Result<String, ApiError>> {
        let core = self.run.core.clone();
        let args = StartStudyJobArgs {
            root: root.to_string_lossy().into_owned(),
            course: "Bio".into(),
            skill: "flashcards".into(),
            force: None,
            model: Some("m1".into()),
            provider: None,
            digests: None,
            from_text: None,
            thorough: None,
        };
        std::thread::spawn(move || start_study_job(&core, args))
    }

    /// Makes the first sign-in check from now on wait at its pipe.
    fn hold_the_sign_in_check(&self) {
        fs::write(self.run.scratch.root.join("hold-check"), "").unwrap();
    }

    /// Holds a job of the library named `name` at its pipe, lets a commit of it be noted while it
    /// runs, and lets it go: it must succeed, and the sync that commit owes must be run.
    fn run_a_job_and_its_owed_sync(&self, name: &str, root: &Path, at: u128) {
        self.hold(name);
        let job = submit_update(self.core(), root, "Bio", at);
        self.started(name).wait(WAIT);
        self.note_commit(root);
        self.go(name).signal(WAIT);
        assert_eq!(
            self.status(&job),
            JobStatus::Succeeded,
            "the job of {} was cancelled",
            root.display()
        );
        assert!(self.core().runner().wait_idle(WAIT));
        assert_eq!(
            self.calls_by("sync", root),
            1,
            "the sync a commit of {} owes was not run",
            root.display()
        );
    }
}

/// The start the user made while the library left the settings: its job is made, and ends cancelled
/// before any worker is asked for it.
fn assert_the_start_made_a_job_that_ended_cancelled(rig: &Rig, started: Result<String, ApiError>) {
    let job = started.expect("the start was refused instead of made and cancelled");
    assert_eq!(rig.status(&job), JobStatus::Cancelled);
    assert!(rig.core().runner().wait_idle(WAIT));
    assert_eq!(
        rig.run.calls_to("generate"),
        Vec::<String>::new(),
        "the worker was asked for a study job of a library that had left"
    );
}

#[test]
fn a_study_job_the_user_starts_while_its_library_is_removed_is_made_and_ends_cancelled_unrun() {
    let rig = start(|_, _, _| {});
    rig.hold_the_sign_in_check();
    let start = rig.start_flashcards(&rig.a);
    // The start has passed every look it makes of the library and waits for the sign-in check.
    rig.cstarted.wait(WAIT);
    rig.remove(&rig.a, &rig.b);
    rig.cgo.signal(WAIT);
    assert_the_start_made_a_job_that_ended_cancelled(&rig, start.join().unwrap());
}

#[test]
fn a_study_job_the_user_starts_by_the_folder_of_a_library_listed_by_a_link_is_cancelled_when_the_link_is_removed(
) {
    let (rig, link) = start_listed_by_a_link();
    rig.hold_the_sign_in_check();
    // The start names the folder as the disk resolves it, not as the settings spell it.
    let folder = fs::canonicalize(&rig.a).unwrap();
    let start = rig.start_flashcards(&folder);
    rig.cstarted.wait(WAIT);
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    rig.cgo.signal(WAIT);
    assert_the_start_made_a_job_that_ended_cancelled(&rig, start.join().unwrap());
}

/// A rig whose settings list library `a` only as a link to it, `a-link`, which is the active one.
fn start_listed_by_a_link() -> (Rig, PathBuf) {
    let rig = start(|setup, a, _| {
        let link = a.parent().unwrap().join("a-link");
        symlink(a, &link).unwrap();
        let (plain, linked) = (
            a.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
        );
        let settings = setup.settings.as_mut().unwrap();
        for entry in &mut settings.knowledge_roots {
            if entry.path == plain {
                entry.path = linked.clone();
            }
        }
        settings.active_root = Some(linked.clone());
        settings.knowledge_root = Some(linked);
    });
    let link = rig.a.parent().unwrap().join("a-link");
    (rig, link)
}

// --- a library that is removed with no job and listed again under another name -------------------

#[test]
fn a_library_removed_by_its_own_name_and_listed_by_a_link_runs_a_job_and_an_owed_sync_by_either() {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    // Nothing of the library runs when it leaves: no job holds it, so there is nothing to end.
    rig.remove(&rig.a, &rig.b);
    rig.add_back_listed(&link.to_string_lossy());
    rig.run_a_job_and_its_owed_sync("a-link", &link, 1);
    rig.run_a_job_and_its_owed_sync("a", &rig.a, 2);
    // And the folder under the name the disk gives it.
    let job = submit_update(rig.core(), &fs::canonicalize(&rig.a).unwrap(), "Bio", 3);
    assert_eq!(rig.status(&job), JobStatus::Succeeded);
}

#[test]
fn a_library_removed_by_a_link_and_listed_by_its_own_name_runs_a_job_and_an_owed_sync_by_either() {
    let (rig, link) = start_listed_by_a_link();
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    rig.add_back_listed(&rig.a.to_string_lossy());
    rig.run_a_job_and_its_owed_sync("a-link", &link, 1);
    rig.run_a_job_and_its_owed_sync("a", &rig.a, 2);
    let job = submit_update(rig.core(), &fs::canonicalize(&rig.a).unwrap(), "Bio", 3);
    assert_eq!(rig.status(&job), JobStatus::Succeeded);
}

#[test]
fn a_library_removed_with_no_job_and_listed_again_by_the_same_name_runs_its_next_job_and_sync() {
    let rig = start(|_, _, _| {});
    rig.remove(&rig.a, &rig.b);
    rig.add_back(&rig.a);
    rig.run_a_job_and_its_owed_sync("a", &rig.a, 1);
}

#[test]
fn a_library_that_stays_removed_with_no_job_starts_no_job_by_the_name_the_settings_gave_or_the_disk_gives(
) {
    let rig = start(|_, _, _| {});
    rig.remove(&rig.a, &rig.b);
    // A save that has nothing to do with it gives nothing back.
    edit(rig.core(), |_| {}).unwrap();
    for (at, name) in [(1, rig.a.clone()), (2, fs::canonicalize(&rig.a).unwrap())] {
        let job = submit_update(rig.core(), &name, "Bio", at);
        assert_eq!(
            rig.status(&job),
            JobStatus::Cancelled,
            "a job of {} ran",
            name.display()
        );
    }
    assert_eq!(rig.run.calls_to("update"), Vec::<String>::new());
}

// --- a save that drops a library again right after the one that listed it ------------------------

#[test]
fn a_library_removed_by_its_link_in_the_save_after_the_one_that_listed_it_stays_removed_whichever_marks_first(
) {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    let folder = fs::canonicalize(&rig.a).unwrap();
    rig.remove(&rig.a, &rig.b);
    // The save that lists the folder by its link asks the disk for the folder's own name, to give
    // back what left under it. That look is held, and the link is removed again meanwhile: the
    // later save marks the library first, and the first save's step then takes those marks back.
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let listing = Arc::new(Mutex::new(None::<std::thread::ThreadId>));
    let held = Arc::new(AtomicBool::new(false));
    let (is_listing, was_held, the_link) = (listing.clone(), held.clone(), link.clone());
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            let mine = *is_listing.lock().unwrap() == Some(std::thread::current().id());
            if mine && path == the_link && !was_held.swap(true, Ordering::SeqCst) {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    let (core, listed) = (rig.run.core.clone(), link.clone());
    let first = std::thread::spawn(move || {
        *listing.lock().unwrap() = Some(std::thread::current().id());
        edit(&core, |settings| list(settings, &listed, false)).unwrap();
    });
    entered_rx
        .recv_timeout(WAIT)
        .expect("the listing save never asked the disk");
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    release.send(()).unwrap();
    first.join().unwrap();
    // The folder is listed under no name now, and no job of it starts by the names that save knew.
    for (at, name) in [(1, link), (2, folder)] {
        let job = submit_update(rig.core(), &name, "Bio", at);
        assert_eq!(
            rig.status(&job),
            JobStatus::Cancelled,
            "a job of {} ran",
            name.display()
        );
    }
    assert_eq!(rig.run.calls_to("update"), Vec::<String>::new());
}

#[test]
fn a_save_held_at_its_look_at_the_disk_after_the_settings_lock_holds_up_no_part_of_a_quit() {
    let rig = start(|_, _, _| {});
    // The save that removes the library has changed the settings and let the lock go; its look at
    // the disk, to mark the library as left, never answers.
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let dropping = Arc::new(Mutex::new(None::<std::thread::ThreadId>));
    let held = Arc::new(AtomicBool::new(false));
    let (is_dropping, was_held, the_library) = (dropping.clone(), held.clone(), rig.a.clone());
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            let mine = *is_dropping.lock().unwrap() == Some(std::thread::current().id());
            if mine && path == the_library && !was_held.swap(true, Ordering::SeqCst) {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    let (core, a, b) = (rig.run.core.clone(), rig.a.clone(), rig.b.clone());
    let saving = std::thread::spawn(move || {
        *dropping.lock().unwrap() = Some(std::thread::current().id());
        let (a, b) = (
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        );
        edit(&core, |settings| {
            settings.knowledge_roots.retain(|entry| entry.path != a);
            settings.active_root = Some(b.clone());
            settings.knowledge_root = Some(b);
        })
        .unwrap();
    });
    entered_rx
        .recv_timeout(WAIT)
        .expect("the removal never asked the disk");
    // None of the three waits for that save: the first two return at once, and the shutdown by the
    // deadline of a quit, which is the ceiling and two seconds of waiting for threads.
    let began = std::time::Instant::now();
    rig.core().begin_quit();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    let began = std::time::Instant::now();
    rig.core().quit_now();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    let began = std::time::Instant::now();
    rig.core().shutdown();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "shutdown took {:?}",
        began.elapsed()
    );
    release.send(()).unwrap();
    saving.join().unwrap();
}

#[test]
fn a_library_listed_again_by_the_save_that_lands_while_its_removal_is_marking_runs_its_next_job() {
    let rig = start(|_, _, _| {});
    // The saving call that drops the library is held at its first look at the disk, with the
    // settings already changed and before anything is marked. A save that lists the library again
    // lands meanwhile.
    let (entered, entered_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let dropping = Arc::new(Mutex::new(None::<std::thread::ThreadId>));
    let held = Arc::new(AtomicBool::new(false));
    let (is_dropping, was_held, the_library) = (dropping.clone(), held.clone(), rig.a.clone());
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            let mine = *is_dropping.lock().unwrap() == Some(std::thread::current().id());
            if mine && path == the_library && !was_held.swap(true, Ordering::SeqCst) {
                let _ = entered.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    let (core, a, b) = (rig.run.core.clone(), rig.a.clone(), rig.b.clone());
    let dropped = std::thread::spawn(move || {
        *dropping.lock().unwrap() = Some(std::thread::current().id());
        let (a, b) = (
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        );
        edit(&core, |settings| {
            settings.knowledge_roots.retain(|entry| entry.path != a);
            settings.active_root = Some(b.clone());
            settings.knowledge_root = Some(b);
        })
        .unwrap();
    });
    entered_rx
        .recv_timeout(WAIT)
        .expect("the removal never asked the disk");
    rig.add_back(&rig.a);
    release.send(()).unwrap();
    dropped.join().unwrap();
    rig.run_a_job_and_its_owed_sync("a", &rig.a, 1);
}

#[test]
fn a_library_listed_by_its_link_and_removed_again_in_the_next_save_stays_removed() {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    let folder = fs::canonicalize(&rig.a).unwrap();
    rig.remove(&rig.a, &rig.b);
    rig.add_back_listed(&link.to_string_lossy());
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    for (at, name) in [(1, link), (2, folder)] {
        let job = submit_update(rig.core(), &name, "Bio", at);
        assert_eq!(
            rig.status(&job),
            JobStatus::Cancelled,
            "a job of {} ran",
            name.display()
        );
    }
    assert_eq!(rig.run.calls_to("update"), Vec::<String>::new());
}

#[test]
fn a_save_that_lists_a_library_asks_the_disk_about_it_only_while_a_library_is_marked_as_left() {
    let rig = start(|_, _, _| {});
    let asked = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let log = asked.clone();
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |path: &Path| {
            log.lock().unwrap().push(path.to_path_buf());
        })));
    let (first, second) = (
        common::library_in(&rig.run.scratch, "first"),
        common::library_in(&rig.run.scratch, "second"),
    );
    make_library(&first);
    make_library(&second);
    // Nothing has left: listing a library asks the disk nothing about it.
    rig.add_back_listed(&first.to_string_lossy());
    assert_eq!(*asked.lock().unwrap(), Vec::<PathBuf>::new());
    // A library that has left is marked: the next one listed is looked at, and only it.
    rig.remove(&rig.b, &rig.a);
    asked.lock().unwrap().clear();
    rig.add_back_listed(&second.to_string_lossy());
    assert_eq!(*asked.lock().unwrap(), vec![second]);
    // A save that lists nothing new asks the disk nothing.
    asked.lock().unwrap().clear();
    edit(rig.core(), |_| {}).unwrap();
    assert_eq!(*asked.lock().unwrap(), Vec::<PathBuf>::new());
}

// --- saves that land one after the other while an older one is still marking ---------------------

/// A thread of a test that waits at some of the looks Core takes at the disk for one path, the
/// ones `holds` name (1 is the first look that thread takes at `at`).
struct Gate {
    who: Mutex<Option<std::thread::ThreadId>>,
    at: PathBuf,
    holds: Vec<usize>,
    looks: Mutex<usize>,
    entered: mpsc::Sender<usize>,
    release: Mutex<mpsc::Receiver<()>>,
}

/// What the test keeps of a [`Gate`]: the numbers of the looks the thread is held at, as it gets
/// to them, and the way to let it go on from the one it waits at.
struct Held {
    gate: Arc<Gate>,
    entered: mpsc::Receiver<usize>,
    release: mpsc::Sender<()>,
}

impl Gate {
    fn look(&self, path: &Path) {
        if *self.who.lock().unwrap() != Some(std::thread::current().id()) || path != self.at {
            return;
        }
        let number = {
            let mut looks = self.looks.lock().unwrap();
            *looks += 1;
            *looks
        };
        if self.holds.contains(&number) {
            let _ = self.entered.send(number);
            let _ = self.release.lock().unwrap().recv();
        }
    }
}

impl Held {
    /// Waits for the thread to be held at the look numbered `number`.
    fn at(&self, number: usize, what: &str) {
        assert_eq!(
            self.entered
                .recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("{what}: never held")),
            number,
            "{what}"
        );
    }

    fn go_on(&self) {
        self.release.send(()).unwrap();
    }

    /// Makes the thread the one that runs `body` the one this gate holds.
    fn thread<T: Send + 'static>(
        &self,
        body: impl FnOnce() -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        let gate = self.gate.clone();
        std::thread::spawn(move || {
            *gate.who.lock().unwrap() = Some(std::thread::current().id());
            body()
        })
    }
}

fn gate(at: &Path, holds: &[usize]) -> Held {
    let (entered, entered_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    Held {
        gate: Arc::new(Gate {
            who: Mutex::new(None),
            at: at.to_path_buf(),
            holds: holds.to_vec(),
            looks: Mutex::new(0),
            entered,
            release: Mutex::new(release_rx),
        }),
        entered: entered_rx,
        release,
    }
}

impl Rig {
    /// Puts the gates in place of Core's look at the disk.
    fn hold_looks_at(&self, held: &[&Held]) {
        let gates: Vec<Arc<Gate>> = held.iter().map(|held| held.gate.clone()).collect();
        self.core()
            .set_library_look_hook(Some(Arc::new(move |path: &Path| {
                for gate in &gates {
                    gate.look(path);
                }
            })));
    }

    /// The same save as [`Rig::remove_listed`], on the thread of `held`.
    fn remove_listed_on(&self, held: &Held, listed: &Path) -> std::thread::JoinHandle<()> {
        let (core, listed, active) = (
            self.run.core.clone(),
            listed.to_string_lossy().into_owned(),
            self.b.to_string_lossy().into_owned(),
        );
        held.thread(move || {
            edit(&core, |settings| {
                settings
                    .knowledge_roots
                    .retain(|entry| entry.path != listed);
                settings.active_root = Some(active.clone());
                settings.knowledge_root = Some(active);
            })
            .unwrap();
        })
    }

    fn add_back_listed_on(&self, held: &Held, listed: &Path) -> std::thread::JoinHandle<()> {
        let (core, listed) = (self.run.core.clone(), listed.to_path_buf());
        held.thread(move || {
            edit(&core, |settings| list(settings, &listed, false)).unwrap();
        })
    }

    /// Asserts that a job by each of `names` ends cancelled and the worker is never asked.
    fn assert_no_job_runs_by(&self, names: &[&Path]) {
        for (at, name) in names.iter().enumerate() {
            let job = submit_update(self.core(), name, "Bio", 100 + at as u128);
            assert_eq!(
                self.status(&job),
                JobStatus::Cancelled,
                "a job of the library that left ran by {}",
                name.display()
            );
        }
    }
}

#[test]
fn a_folder_listed_by_its_own_name_while_its_link_is_being_removed_runs_its_next_job() {
    let (rig, link) = start_listed_by_a_link();
    let folder = fs::canonicalize(&rig.a).unwrap();
    // The removal of the link is held at its first look at the disk, with the link already out of
    // the settings and nothing marked; the save that lists the folder lands meanwhile.
    let removal = gate(&link, &[1]);
    rig.hold_looks_at(&[&removal]);
    let removing = rig.remove_listed_on(&removal, &link);
    removal.at(1, "the removal's first look");
    rig.add_back_listed(&folder.to_string_lossy());
    removal.go_on();
    removing.join().unwrap();
    let job = submit_update(rig.core(), &folder, "Bio", 1);
    assert_eq!(
        rig.status(&job),
        JobStatus::Succeeded,
        "a job of the listed folder was cancelled"
    );
}

#[test]
fn a_start_released_after_an_older_save_has_listed_a_library_that_a_newer_save_dropped_is_cancelled(
) {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let link = rig.a.parent().unwrap().join("a-link");
    // A mark exists, so a save that lists a library looks at the disk for it.
    rig.remove(&rig.a, &rig.b);
    // The older save is held at its first look, and at a second one if it takes one.
    let listing = gate(&link, &[1, 2]);
    rig.hold_looks_at(&[&listing]);
    // The older save lists the link and is held in its look; a start by the link passes every
    // look and waits at its sign-in check; a newer save drops the link; the older save goes on.
    let first = rig.add_back_listed_on(&listing, &link);
    listing.at(1, "the older save's look");
    rig.hold_the_sign_in_check();
    let start = rig.start_flashcards(&link);
    rig.cstarted.wait(WAIT);
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    listing.go_on();
    // The older save has ended, or is held again where it would mark what it took back.
    let mut held_again = false;
    assert!(
        until(WAIT, || {
            held_again = held_again || listing.entered.try_recv().is_ok();
            held_again || first.is_finished()
        }),
        "the older save neither ended nor looked again"
    );
    // The start is let go while the older save is where it is.
    rig.cgo.signal(WAIT);
    let started = start.join().unwrap();
    if held_again {
        listing.go_on();
    }
    first.join().unwrap();
    assert_the_start_made_a_job_that_ended_cancelled(&rig, started);
}

#[test]
fn an_older_save_that_marks_late_does_not_put_its_mark_over_a_newer_save_s() {
    let (rig, link) = start_listed_by_a_link();
    // A mark exists (a library that was listed and dropped), so a save that lists a library looks
    // at the disk for it.
    let other = common::library_in(&rig.run.scratch, "c");
    make_library(&other);
    rig.add_back_listed(&other.to_string_lossy());
    rig.remove_listed(&other.to_string_lossy(), &rig.b);
    let (first, second) = (gate(&link, &[1]), gate(&link, &[1]));
    rig.hold_looks_at(&[&first, &second]);
    // Save 1 drops the link and is held before it marks. Save 2 lists it again and is held in its
    // late step. Save 3 drops it, marks it and is done. Then save 1 marks, then save 2's late step
    // takes back what saves before it marked.
    let one = rig.remove_listed_on(&first, &link);
    first.at(1, "the first save's look");
    let two = rig.add_back_listed_on(&second, &link);
    second.at(1, "the second save's look");
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    first.go_on();
    one.join().unwrap();
    second.go_on();
    two.join().unwrap();
    rig.assert_no_job_runs_by(&[&link, &fs::canonicalize(&rig.a).unwrap()]);
    assert_eq!(rig.run.calls_to("update"), Vec::<String>::new());
}

/// A rig whose settings list the folder of library `a` by its own resolved name and `b`, with a
/// link `a-link` to the folder beside them that no entry names. Returns the rig, the folder and
/// the link.
fn start_with_the_folder_listed_by_its_resolved_name() -> (Rig, PathBuf, PathBuf) {
    let rig = start(|_, a, _| {
        symlink(a, a.parent().unwrap().join("a-link")).unwrap();
    });
    let folder = fs::canonicalize(&rig.a).unwrap();
    assert_ne!(
        folder, rig.a,
        "the temp folder has no link in its path, so the folder has one name only"
    );
    let link = rig.a.parent().unwrap().join("a-link");
    // The folder is listed by its resolved name only.
    rig.add_back_listed(&folder.to_string_lossy());
    rig.remove_listed(&rig.a.to_string_lossy(), &rig.b);
    (rig, folder, link)
}

#[test]
fn an_older_save_that_finds_the_folder_listed_again_does_not_take_back_what_a_newer_save_marked() {
    let (rig, folder, link) = start_with_the_folder_listed_by_its_resolved_name();
    // Save 1 drops the folder and is held at its first and at its second look at the disk (before
    // and after it marks). Save 2 lists the link, which is the same folder, while save 1 is held
    // at the first. Save 3 drops the link and marks it while save 1 is held at the second.
    let one_looks = gate(&folder, &[1, 2]);
    rig.hold_looks_at(&[&one_looks]);
    let one = rig.remove_listed_on(&one_looks, &folder);
    one_looks.at(1, "the first save's first look");
    rig.add_back_listed(&link.to_string_lossy());
    one_looks.go_on();
    one_looks.at(2, "the first save's look after its marks");
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    one_looks.go_on();
    one.join().unwrap();
    rig.assert_no_job_runs_by(&[&link, &folder]);
    assert_eq!(rig.run.calls_to("update"), Vec::<String>::new());
}

#[test]
fn an_older_save_that_looks_again_before_it_cancels_does_not_take_back_what_a_newer_save_marked() {
    let (rig, folder, link) = start_with_the_folder_listed_by_its_resolved_name();
    // A job of the folder runs, so the save that drops the folder has a job to cancel.
    rig.hold("a");
    let running = submit_update(rig.core(), &folder, "Bio", 1);
    rig.started("a").wait(WAIT);
    // Save 1 drops the folder: held at its first look, and at the look it takes before it cancels
    // the job (the third). Save 2 lists the link while it is held at the first; save 3 drops the
    // link while it is held at the third.
    let one_looks = gate(&folder, &[1, 3]);
    rig.hold_looks_at(&[&one_looks]);
    let one = rig.remove_listed_on(&one_looks, &folder);
    one_looks.at(1, "the first save's first look");
    rig.add_back_listed(&link.to_string_lossy());
    one_looks.go_on();
    one_looks.at(3, "the first save's look before it cancels");
    rig.remove_listed(&link.to_string_lossy(), &rig.b);
    one_looks.go_on();
    one.join().unwrap();
    rig.go("a").signal(WAIT);
    assert_eq!(rig.status(&running), JobStatus::Cancelled);
    rig.assert_no_job_runs_by(&[&link, &folder]);
    assert_eq!(rig.calls_in("update", &folder), 1, "only the job that ran");
}
