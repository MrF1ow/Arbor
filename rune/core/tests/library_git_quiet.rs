//! What a commit in a library a test made starts: after `git commit`, git starts `git maintenance
//! run --auto --detach`, which makes and removes files in `.git` while a test reads the tree, so a
//! test that compares trees could fail by chance. The libraries the tests make say in their own
//! git config that it does not: one made as a bare skeleton (`make_repository`), one made with
//! `git init` for the files tests (`Lib`) and one the real worker runs on (`real::Library`). Core's
//! own libraries are not these, and nothing here changes how Core runs git.

mod common;
mod core_support;

use std::fs;
use std::path::Path;

use arbor_core::Git;
use common::files::{test_git, Lib};
use common::real::Home;
use common::Scratch;
use core_support::make_repository;

/// What git's trace says after a commit made in `root`, with `GIT_TRACE` going to a file of the
/// scratch folder.
fn trace_of_a_commit(scratch: &Scratch, git: Git, root: &Path) -> String {
    let trace = scratch.dir.path().join("git-trace");
    let _ = fs::remove_file(&trace);
    let git = git.with_env("GIT_TRACE", &trace);
    let out = git
        .run(
            Some(root),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "a commit",
            ],
            &[],
        )
        .unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    fs::read_to_string(&trace).unwrap_or_default()
}

fn assert_quiet(kind: &str, trace: &str) {
    assert!(
        trace.contains("commit"),
        "{kind}: the trace is of no commit: {trace}"
    );
    assert!(
        !trace.contains("maintenance"),
        "{kind}: a commit started maintenance:\n{trace}"
    );
}

#[test]
fn a_commit_in_a_skeleton_library_starts_no_maintenance() {
    let scratch = Scratch::new();
    let root = common::library_in(&scratch, "skeleton");
    make_repository(&root, Some("member@example.com"));
    assert_quiet(
        "a skeleton",
        &trace_of_a_commit(&scratch, test_git(&scratch), &root),
    );
}

#[test]
fn a_commit_in_a_library_of_the_files_tests_starts_no_maintenance() {
    let scratch = Scratch::new();
    let root = common::library_in(&scratch, "files");
    let lib = Lib::init(scratch, root);
    let git = test_git(&lib.scratch);
    assert_quiet(
        "a files library",
        &trace_of_a_commit(&lib.scratch, git, &lib.root),
    );
}

#[test]
fn a_commit_in_a_library_the_real_worker_runs_on_starts_no_maintenance() {
    let home = Home::new();
    let library = home.library();
    let git = test_git(&home.scratch);
    assert_quiet(
        "a worker library",
        &trace_of_a_commit(&home.scratch, git, &library.root),
    );
}
