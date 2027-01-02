//! The remote guard against the real Python worker (`uv run --project python arbor-worker`),
//! offline: a library with `sync_after_commit` on commits what a grade wrote and then tries to
//! sync, as the worker does after every commit of its own. Its remote is a bare repository in the
//! scratch folder, so what reached it can be read.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use arbor_core::python::PythonBridge;
use common::real::{Home, Library, COURSE};

const PROMPT: Duration = Duration::from_secs(120);
/// The two ways a call can reach the worker: a one-shot process, or the persistent server.
const WAYS: [bool; 2] = [false, true];

fn git(dir: &Path, parts: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(parts)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {parts:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn bridge(home: &Home, serve: bool) -> PythonBridge {
    let bridge = PythonBridge::for_test(&home.home).with_env("GIT_CONFIG_NOSYSTEM", "1");
    if serve {
        bridge
    } else {
        bridge.without_serve()
    }
}

/// An empty bare repository named `name` next to the libraries.
fn bare(home: &Home, name: &str) -> PathBuf {
    let path = home.scratch.dir.path().join(name);
    fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "--bare", "-q"]);
    path
}

/// What the bare repository holds: its branches, one per line.
fn branches(bare: &Path) -> String {
    git(bare, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

/// A library that syncs after every commit, with `address` as its sync remote. `remote` is the
/// bare repository the address names (or would name, were it not relative): it gets the library's
/// first commit, so a fetch finds something there. Returns that commit.
fn syncing_library(library: &Library, address: &str, remote: &Path) -> String {
    fs::create_dir_all(library.root.join(".arbor")).unwrap();
    fs::write(
        library.root.join(".arbor/settings.json"),
        r#"{"sync_after_commit": true}"#,
    )
    .unwrap();
    git(&library.root, &["add", "--", COURSE]);
    git(
        &library.root,
        &[
            "-c",
            "user.name=Seed",
            "-c",
            "user.email=seed@example.com",
            "commit",
            "-q",
            "-m",
            "first",
        ],
    );
    git(
        &library.root,
        &["push", "-q", remote.to_str().unwrap(), "HEAD"],
    );
    git(&library.root, &["config", "remote.arbor.url", address]);
    head(library)
}

/// What the bare repository holds when it has only `commit` on the library's branch.
fn only(library: &Library, commit: &str) -> String {
    let branch = git(&library.root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    format!("refs/heads/{} {commit}\n", branch.trim())
}

fn grade(bridge: &PythonBridge, library: &Library, card: &str) {
    let root = library.root();
    let args: Vec<String> = [
        "study-progress",
        "--root",
        &root,
        "--course",
        COURSE,
        "grade",
        "--id",
        card,
        "--result",
        "mastered",
    ]
    .iter()
    .map(|part| part.to_string())
    .collect();
    bridge
        .run_json(&args, PROMPT)
        .unwrap_or_else(|e| panic!("grade {card}: {e}"));
}

fn head(library: &Library) -> String {
    git(&library.root, &["rev-parse", "HEAD"])
        .trim()
        .to_string()
}

fn assert_saved_and_committed(library: &Library, home: &Home) {
    assert!(!library.history().is_empty(), "the grade was recorded");
    let committed = git(&library.root, &["log", "--format=%s"]);
    assert!(
        committed.lines().any(|subject| !subject.is_empty()),
        "the grade was committed: {committed:?}"
    );
    assert!(home.cli_calls().is_empty(), "no provider CLI was started");
}

#[test]
fn a_grade_for_a_refused_remote_is_saved_and_committed_and_nothing_reaches_the_remote() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        let remote = bare(&home, "remote.git");
        // A relative path is refused. It is a real repository all the same: the control below
        // reads it with git.
        let first = syncing_library(&library, "../remote.git", &remote);
        assert!(git(&library.root, &["ls-remote", "arbor"]).contains(&first));
        grade(&bridge(&home, serve), &library, "c1");
        assert_saved_and_committed(&library, &home);
        assert_ne!(head(&library), first, "the grade was committed");
        assert_eq!(branches(&remote), only(&library, &first), "serve: {serve}");
    }
}

#[test]
fn the_same_grade_for_a_good_local_bare_repository_does_push() {
    for serve in WAYS {
        let home = Home::new();
        let library = home.library();
        let remote = bare(&home, "remote.git");
        let first = syncing_library(&library, remote.to_str().unwrap(), &remote);
        grade(&bridge(&home, serve), &library, "c1");
        assert_saved_and_committed(&library, &home);
        assert_ne!(head(&library), first, "the grade was committed");
        assert_eq!(
            branches(&remote),
            only(&library, &head(&library)),
            "serve: {serve}"
        );
    }
}

#[test]
fn the_server_does_not_keep_the_closed_protocols_for_the_next_library() {
    // One server answers every call; `a` is refused and `b` is good, in both orders.
    for refused_first in [true, false] {
        let home = Home::new();
        let a = home.library_named("a");
        let b = home.library_named("b");
        let remote_a = bare(&home, "remote-a.git");
        let remote_b = bare(&home, "remote-b.git");
        let first_a = syncing_library(&a, "../remote-a.git", &remote_a);
        syncing_library(&b, remote_b.to_str().unwrap(), &remote_b);
        let bridge = bridge(&home, true);
        if refused_first {
            grade(&bridge, &a, "c1");
            grade(&bridge, &b, "c1");
        } else {
            grade(&bridge, &b, "c1");
            grade(&bridge, &a, "c1");
        }
        // And once more each, so a variable left in the server by either would be there now.
        grade(&bridge, &b, "c2");
        grade(&bridge, &a, "c2");
        assert!(bridge.has_serve_worker());
        assert_eq!(
            branches(&remote_a),
            only(&a, &first_a),
            "refused first: {refused_first}"
        );
        assert_eq!(
            branches(&remote_b),
            only(&b, &head(&b)),
            "refused first: {refused_first}"
        );
        assert_saved_and_committed(&a, &home);
        assert_saved_and_committed(&b, &home);
    }
}
