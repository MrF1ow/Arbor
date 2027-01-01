//! The sync group of the api against the real Python worker, under a scratch `HOME` with
//! stand-ins for the provider CLIs in it, on libraries of the scratch folder and a bare repository
//! of the scratch folder as their remote: what the first sync pushes and a later one pulls, a
//! conflict read, resolved each way and continued or given up, what a viewer's sync does, a remote
//! that is not there, and a text bigger than one argument can be. None starts a provider CLI,
//! which the stand-ins would show, and none leaves the scratch folder.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::sync::*;
use arbor_core::events::SyncState;
use arbor_core::python::PythonBridge;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, Core, ErrorKind, MemorySecretStore};
use common::files::test_git;
use common::real::Home;
use common::{assert_library_is_scratch, test_config};
use core_support::{Events, FakeWatch};
use serde_json::json;

const ME: &str = "me@x.org";
const LECTURE: &str = "course/digests/x.md";

fn git(home: &Home, dir: &Path, args: &[&str]) -> String {
    let out = test_git(&home.scratch)
        .run(Some(dir), args, &[])
        .expect("git runs");
    assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
    out.stdout_lossy().trim().to_string()
}

fn put(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// A library, its remote, and a Core with the real worker.
struct World {
    home: Home,
    root: PathBuf,
    remote: PathBuf,
    branch: String,
    core: Arc<Core>,
}

/// A library of the scratch folder whose first commit holds a class with a lecture, and a bare
/// repository next to it. `members` is its member list.
fn world(members: serde_json::Value) -> World {
    world_serving(members, false)
}

/// [`world`] whose worker is asked one command at a time, or by the server that stays up.
fn world_serving(members: serde_json::Value, serve: bool) -> World {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let root = library.root.clone();
    git(&home, &root, &["config", "user.email", ME]);
    git(&home, &root, &["config", "user.name", "T"]);
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
    );
    git(&home, &root, &["add", "-A"]);
    git(&home, &root, &["commit", "-q", "-m", "library"]);
    let branch = git(&home, &root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let remote = home.scratch.dir.path().join("remote.git");
    fs::create_dir_all(&remote).unwrap();
    git(&home, &remote, &["init", "--bare", "-q"]);
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    let bridge = PythonBridge::for_test(&home.home).with_env("GIT_CONFIG_NOSYSTEM", "1");
    config.python = if serve {
        bridge
    } else {
        bridge.without_serve()
    };
    config.secrets = Arc::new(MemorySecretStore::new());
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts");
    World {
        home,
        root,
        remote,
        branch,
        core,
    }
}

fn owner() -> serde_json::Value {
    json!([{"email": ME, "role": "owner"}])
}

impl World {
    fn r(&self) -> String {
        text(&self.root)
    }

    fn set_remote(&self) -> SyncRemote {
        sync_set_remote(
            &self.core,
            SyncSetRemoteArgs {
                root: self.r(),
                url: text(&self.remote),
            },
        )
        .expect("a remote")
    }

    fn now(&self) -> Result<SyncNow, ApiError> {
        sync_now(&self.core, SyncNowArgs { root: self.r() })
    }

    fn report(&self) -> SyncReport {
        match self.now().expect("a sync") {
            SyncNow::Report(report) => report,
            other => panic!("{other:?}"),
        }
    }

    fn show(&self) -> SyncShow {
        sync_show(&self.core, SyncShowArgs { root: self.r() }).expect("sync_show")
    }

    fn resolve(&self, side: &str, content: Option<&str>) -> Result<SyncResolved, ApiError> {
        sync_resolve(
            &self.core,
            SyncResolveArgs {
                root: self.r(),
                path: LECTURE.into(),
                side: side.into(),
                content: content.map(str::to_string),
            },
        )
    }

    fn cont(&self) -> Result<SyncReport, ApiError> {
        sync_continue(&self.core, SyncContinueArgs { root: self.r() })
    }

    fn abort(&self) -> Result<SyncAborted, ApiError> {
        sync_abort(&self.core, SyncAbortArgs { root: self.r() })
    }

    fn state(&self) -> SyncState {
        self.core
            .runner()
            .hub()
            .sync_states(&[self.r()])
            .into_iter()
            .find(|row| row.root == self.root)
            .map_or(SyncState::Idle, |row| row.state)
    }

    /// The remote's head on the library's branch.
    fn remote_head(&self) -> String {
        git(
            &self.home,
            &self.remote,
            &["rev-parse", &format!("refs/heads/{}", self.branch)],
        )
    }

    /// Another machine's copy of the library.
    fn clone_as(&self, name: &str) -> PathBuf {
        let copy = self.home.scratch.dir.path().join(name);
        git(
            &self.home,
            self.home.scratch.dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                &self.branch,
                &text(&self.remote),
                &text(&copy),
            ],
        );
        git(&self.home, &copy, &["config", "user.email", "o@x.org"]);
        git(&self.home, &copy, &["config", "user.name", "O"]);
        copy
    }

    /// `body` is the lecture, committed in `copy` and pushed to the remote.
    fn push_from(&self, copy: &Path, relative: &str, body: &str) {
        put(copy, relative, body);
        git(&self.home, copy, &["add", "-A"]);
        git(&self.home, copy, &["commit", "-q", "-m", "elsewhere"]);
        git(&self.home, copy, &["push", "-q", "origin", "HEAD"]);
    }

    /// The only call of a provider CLI was the sign-in check, which Core makes itself.
    fn no_provider_was_started(&self) {
        let calls = self.home.cli_calls();
        assert!(
            calls
                .iter()
                .all(|call| call.starts_with("codex login status |")),
            "a provider CLI was started: {calls:?}"
        );
    }
}

/// A library that has pushed, a copy that changed the lecture and pushed, and a change of its own
/// to the lecture: the next sync conflicts on it.
fn conflicted() -> World {
    conflicted_serving(false)
}

fn conflicted_serving(serve: bool) -> World {
    let world = world_serving(owner(), serve);
    world.set_remote();
    assert_eq!(world.report().action, "pushed");
    let other = world.clone_as("other");
    world.push_from(&other, LECTURE, "# Lecture\n\ntheirs\n");
    put(&world.root, LECTURE, "# Lecture\n\nmine\n");
    git(
        &world.home,
        &world.root,
        &["commit", "-q", "-a", "-m", "mine"],
    );
    let report = world.report();
    assert_eq!(
        (report.ok, report.action.as_str(), report.files),
        (false, "conflict", Some(vec![LECTURE.to_string()]))
    );
    assert_eq!(world.state(), SyncState::Conflict);
    world
}

#[test]
fn a_library_gets_a_remote_pushes_and_pulls_and_shows_its_sync() {
    let world = world(owner());
    let shown = world.show();
    assert_eq!(
        (shown.remote.clone(), shown.shared, shown.last_synced_at),
        (None, false, None)
    );
    assert_eq!(world.set_remote().remote, Some(text(&world.remote)));
    let shown = world.show();
    assert_eq!(shown.remote, Some(text(&world.remote)));
    assert_eq!(shown.sync_remote.as_deref(), Some("arbor"));
    assert!(
        sync_set_shared(
            &world.core,
            SyncSetSharedArgs {
                root: world.r(),
                shared: true
            }
        )
        .unwrap()
        .shared
    );
    assert!(world.show().shared);
    assert!(
        !sync_set_shared(
            &world.core,
            SyncSetSharedArgs {
                root: world.r(),
                shared: false
            }
        )
        .unwrap()
        .shared
    );

    // The first sync pushes the library's branch, and the time of it is shown.
    let pushed = world.report();
    assert_eq!((pushed.ok, pushed.action.as_str()), (true, "pushed"));
    let head = git(&world.home, &world.root, &["rev-parse", "HEAD"]);
    assert_eq!(world.remote_head(), head);
    assert!(world.show().last_synced_at.is_some());
    assert_eq!(world.state(), SyncState::Idle);

    // Nothing new: up to date.
    assert_eq!(world.report().action, "up_to_date");

    // A change on another machine arrives, and the head moves.
    let other = world.clone_as("other");
    world.push_from(&other, "course/digests/new.md", "# New\n");
    let pulled = world.report();
    assert_eq!(pulled.action, "integrated");
    assert!(pulled.head_changed);
    assert!(world.root.join("course/digests/new.md").exists());

    // A change of the library's own goes up.
    put(&world.root, "course/digests/mine.md", "# Mine\n");
    git(&world.home, &world.root, &["add", "-A"]);
    git(&world.home, &world.root, &["commit", "-q", "-m", "mine"]);
    assert_eq!(world.report().action, "pushed");
    assert_eq!(
        world.remote_head(),
        git(&world.home, &world.root, &["rev-parse", "HEAD"])
    );
    world.no_provider_was_started();
}

#[test]
fn a_conflict_is_read_and_resolved_each_way_and_continued() {
    for (side, content, kept) in [
        ("mine", None, "# Lecture\n\nmine\n"),
        ("theirs", None, "# Lecture\n\ntheirs\n"),
        ("edit", Some("# Lecture\n\nboth\n"), "# Lecture\n\nboth\n"),
    ] {
        let world = conflicted();
        let session = read_sync_conflict(&world.core, ReadSyncConflictArgs { root: world.r() })
            .expect("the session");
        assert_eq!(session.files.len(), 1);
        assert_eq!(session.files[0].path, LECTURE);
        assert!(!session.files[0].binary);
        assert!(session.files[0].mine.as_deref().unwrap().contains("mine"));
        assert!(session.files[0]
            .theirs
            .as_deref()
            .unwrap()
            .contains("theirs"));

        // Nothing is chosen yet: the worker says which file has no choice, and the library stays
        // held.
        let error = world.cont().unwrap_err();
        assert!(error.message.contains(LECTURE), "{error}");
        assert_eq!(world.state(), SyncState::Conflict);
        // A sync on a held library waits for the conflict.
        assert_eq!(world.now().unwrap_err().kind, ErrorKind::Busy);

        let resolved = world.resolve(side, content).expect("a choice");
        assert_eq!((resolved.ok, resolved.path.as_str()), (true, LECTURE));
        let report = world.cont().expect("the sync goes on");
        assert_eq!((report.ok, report.action.as_str()), (true, "integrated"));
        assert_eq!(world.state(), SyncState::Idle, "{side}");
        assert_eq!(
            fs::read_to_string(world.root.join(LECTURE)).unwrap(),
            kept,
            "{side}"
        );
        assert_eq!(
            world.remote_head(),
            git(&world.home, &world.root, &["rev-parse", "HEAD"]),
            "{side}"
        );
        assert!(!world.root.join(".arbor/sync-conflict.json").exists());
        world.no_provider_was_started();
    }
}

#[test]
fn a_conflict_given_up_leaves_the_librarys_own_commit_and_frees_the_library() {
    let world = conflicted();
    let mine = git(&world.home, &world.root, &["rev-parse", "HEAD"]);
    let aborted = world.abort().expect("an abort");
    assert!(aborted.ok);
    assert!(aborted.had_conflict);
    assert_eq!(world.state(), SyncState::Idle);
    assert_eq!(git(&world.home, &world.root, &["rev-parse", "HEAD"]), mine);
    assert!(!world.root.join(".arbor/sync-conflict.json").exists());
    assert_eq!(
        fs::read_to_string(world.root.join(LECTURE)).unwrap(),
        "# Lecture\n\nmine\n"
    );
    // With no conflict any more, there is nothing to continue or give up.
    assert_eq!(world.cont().unwrap_err().kind, ErrorKind::Busy);
    assert_eq!(world.abort().unwrap_err().kind, ErrorKind::Busy);
    world.no_provider_was_started();
}

#[test]
fn a_viewers_sync_pulls_and_only_its_push_is_refused() {
    let world = world(json!([
        {"email": "o@x.org", "role": "owner"},
        {"email": ME, "role": "viewer"},
    ]));
    world.set_remote();
    // The remote has nothing, so the sync would push the viewer's own commit: refused with the
    // viewer's text, and the library is not left held.
    let error = world.now().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.message.ends_with(VIEWER_WRITE_DENIED), "{error}");
    assert_eq!(world.state(), SyncState::Idle);
    assert!(git(&world.home, &world.remote, &["for-each-ref"]).is_empty());

    // The owner's copy has put the library there: the viewer pulls it, and pushes nothing.
    git(
        &world.home,
        &world.root,
        &["push", "-q", &text(&world.remote), "HEAD"],
    );
    let other = world.clone_as("other");
    world.push_from(&other, "course/digests/new.md", "# New\n");
    let remote_head = world.remote_head();
    let pulled = world.report();
    assert_eq!(pulled.action, "integrated");
    assert!(world.root.join("course/digests/new.md").exists());
    assert_eq!(world.remote_head(), remote_head);
    world.no_provider_was_started();
}

#[test]
fn a_remote_that_is_not_there_is_an_io_error_and_leaves_the_library_free() {
    let world = world(owner());
    world.set_remote();
    fs::remove_dir_all(&world.remote).unwrap();
    let error = world.now().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io, "{error}");
    assert!(
        error
            .message
            .contains("does not appear to be a git repository"),
        "{error}"
    );
    assert_eq!(world.state(), SyncState::Idle);
    // A sync with no remote at all is the worker's own text.
    git(&world.home, &world.root, &["remote", "remove", "arbor"]);
    let error = world.now().unwrap_err();
    assert!(
        error
            .message
            .contains("No arbor remote is configured for this Knowledge root."),
        "{error}"
    );
    assert_eq!(world.state(), SyncState::Idle);
    world.no_provider_was_started();
}

/// A conflict file that no sync of this library wrote. One that comes in with a pull is taken out
/// again by the worker, and the library is not held. With one that is there all the same, a sync
/// does not go on, and an abort drops it and lets the library go.
#[test]
fn a_conflict_file_no_sync_wrote_is_dropped_when_pulled_and_refused_when_it_is_there() {
    let world = world(owner());
    world.set_remote();
    assert_eq!(world.report().action, "pushed");
    let other = world.clone_as("other");
    let file = ".arbor/sync-conflict.json";
    let session = json!({"strategy": "rebase", "upstream": "elsewhere/main", "branch": "main",
        "files": []});
    put(&other, file, &session.to_string());
    git(&world.home, &other, &["add", "-f", file]);
    git(&world.home, &other, &["commit", "-q", "-m", "a file"]);
    git(&world.home, &other, &["push", "-q", "origin", "HEAD"]);
    assert!(world.report().ok);
    let pulled = git(&world.home, &other, &["rev-parse", "HEAD"]);
    git(
        &world.home,
        &world.root,
        &["merge-base", "--is-ancestor", pulled.trim(), "HEAD"],
    );
    assert!(!world.root.join(file).exists());
    assert_eq!(git(&world.home, &world.root, &["ls-files", file]), "");
    assert_eq!(world.state(), SyncState::Idle);

    put(&world.root, file, &session.to_string());
    let head = git(&world.home, &world.root, &["rev-parse", "HEAD"]);
    let error = world.cont().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    assert_eq!(git(&world.home, &world.root, &["rev-parse", "HEAD"]), head);
    assert!(world.abort().unwrap().had_conflict);
    assert!(!world.root.join(file).exists());
    assert_eq!(world.state(), SyncState::Idle);
}

/// A `sync_resolve` text is one argument of the worker's command line, as v0.6.3 sent it. A text
/// the system can pass is kept whole, with its line ends. A text bigger than the system passes
/// is not sent: the call fails with the system's text, and the choice is not made.
#[test]
fn a_text_bigger_than_one_argument_can_be_is_refused_by_the_system_and_the_session_is_kept() {
    for serve in [false, true] {
        let world = conflicted_serving(serve);
        let session_file = world.root.join(".arbor/sync-conflict.json");
        let session = fs::read_to_string(&session_file).unwrap();

        // 50 000 characters go through, with every kind of line end.
        let big = format!(
            "# Lecture\r\n{}\n\tlast",
            "line with ünïcode\n".repeat(2_500)
        );
        world.resolve("edit", Some(&big)).expect("a big text");
        let after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&session_file).unwrap()).unwrap();
        assert_eq!(after["files"][0]["edit_content"], big, "serve {serve}");
        let session_after_edit = fs::read_to_string(&session_file).unwrap();
        assert_ne!(session_after_edit, session);

        // 4 MiB are more than any system takes in a command line.
        let huge = "x".repeat(4 * 1024 * 1024);
        let answer = world.resolve("edit", Some(&huge));
        eprintln!("serve {serve}, a text of 4 MiB: {answer:?}");
        let error = answer.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "serve {serve}: {error}");
        assert!(
            error
                .message
                .ends_with("Argument list too long (os error 7)"),
            "serve {serve}: {error}"
        );
        assert_eq!(
            fs::read_to_string(&session_file).unwrap(),
            session_after_edit,
            "serve {serve}: the choice was made"
        );
        assert_eq!(world.state(), SyncState::Conflict);
        // The library is not harmed: the earlier choice still goes on.
        let report = world.cont().expect("the sync goes on");
        assert!(report.ok);
        assert_eq!(fs::read_to_string(world.root.join(LECTURE)).unwrap(), big);
    }
}

/// The worker's parser takes a value that starts with `-` for an option and has no space for one
/// in the next argument, so a text a person edits (front matter starts with `---`) is sent in one
/// argument with its option: `--content=<text>`. Each text arrives whole, an empty one too.
#[test]
fn an_edited_text_that_starts_with_a_dash_or_is_empty_is_recorded_whole() {
    let world = conflicted();
    let session_file = world.root.join(".arbor/sync-conflict.json");
    for text in ["---\ntitle:x\n---\nbody\n", "-x", "--path=other", "--", ""] {
        world.resolve("edit", Some(text)).expect("a recorded text");
        let session: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&session_file).unwrap()).unwrap();
        assert_eq!(session["files"][0]["choice"], "edit", "{text:?}");
        assert_eq!(session["files"][0]["edit_content"], text, "{text:?}");
    }
    // The text goes in and the library goes on with it.
    world
        .resolve("edit", Some("---\ntitle:x\n---\nbody\n"))
        .unwrap();
    assert!(world.cont().unwrap().ok);
    assert_eq!(
        fs::read_to_string(world.root.join(LECTURE)).unwrap(),
        "---\ntitle:x\n---\nbody\n"
    );
}
