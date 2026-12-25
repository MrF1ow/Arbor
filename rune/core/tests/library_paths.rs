//! The resolvers every library file goes through, the user's folder, and the checks of what a
//! chat may be called. Every library is made with `library_in`.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::time::Duration;

use arbor_core::library_paths::{
    git_user_dirname, resolve_entry, resolve_for_write, resolve_in_root, UserArea,
};
use arbor_core::names::{
    is_course_dir_name, validate_chat_course, validate_chat_line_role, validate_chat_mode,
    validate_library_chat_scope, LIBRARY_CHAT_SCOPE,
};
use arbor_core::{ErrorKind, Git};
use common::files::{self, test_git, Lib};
use common::standin::sh;
use common::{library_in, spelled, Scratch};
use serde_json::json;

fn lib() -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    Lib::init(scratch, root)
}

fn outside(lib: &Lib, name: &str) -> std::path::PathBuf {
    let path = lib.scratch.dir.path().join(name);
    fs::create_dir_all(&path).unwrap();
    path
}

fn refused(result: Result<std::path::PathBuf, arbor_core::ApiError>) {
    let error = result.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
}

// ---- read_markdown's four tests, against the resolver -------------------------------------

#[test]
fn read_markdown_rejects_absolute_path() {
    let lib = lib();
    let error = resolve_in_root(&lib.root, files::ABSOLUTE_FILE).unwrap_err();
    assert_eq!(error.message, "Invalid path");
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn read_markdown_rejects_parent_segments() {
    let lib = lib();
    let error = resolve_in_root(&lib.root, files::UP_DEEP).unwrap_err();
    assert_eq!(error.message, "Invalid path");
}

#[test]
fn read_markdown_rejects_symlink_escape() {
    let lib = lib();
    let elsewhere = outside(&lib, "elsewhere");
    let secret = elsewhere.join("secret.md");
    fs::write(&secret, "secret").unwrap();
    symlink(&secret, lib.root.join("leak.md")).unwrap();
    let error = resolve_in_root(&lib.root, "leak.md").unwrap_err();
    assert_eq!(error.message, "Invalid path");
}

#[test]
fn read_markdown_reads_nested_file() {
    let lib = lib();
    let dir = lib.root.join("Biology").join("digests");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("note.md"), "hello").unwrap();
    let path = resolve_in_root(&lib.root, "Biology/digests/note.md").unwrap();
    assert!(path.is_file());
    assert_eq!(fs::read_to_string(path).unwrap(), "hello");
    let missing = resolve_in_root(&lib.root, "Biology/digests/missing.md").unwrap_err();
    assert_eq!(
        missing.message,
        "File not found: Biology/digests/missing.md"
    );
    assert_eq!(missing.kind, ErrorKind::NotFound);
}

// ---- the resolvers ------------------------------------------------------------------------

#[test]
fn a_library_reached_through_a_link_or_a_trailing_slash_is_still_that_library() {
    let lib = lib();
    fs::write(lib.root.join("a.md"), "a").unwrap();
    let link = lib.scratch.dir.path().join("via-link");
    symlink(&lib.root, &link).unwrap();
    assert!(resolve_in_root(&link, "a.md").unwrap().is_file());
    assert!(resolve_in_root(&spelled(&lib.root, "/"), "a.md")
        .unwrap()
        .is_file());
    assert!(resolve_for_write(&link, ".arbor/users/x/new.json")
        .unwrap()
        .ends_with("new.json"));
}

#[test]
fn a_path_that_is_not_one_plain_relative_name_is_refused_by_all_the_resolvers() {
    let lib = lib();
    for bad in [
        files::ABSOLUTE,
        files::UP_INSIDE,
        files::UP_FILE,
        ".",
        "./a",
        files::UP_AT_END,
    ] {
        refused(resolve_in_root(&lib.root, bad));
        refused(resolve_for_write(&lib.root, bad));
        refused(resolve_entry(&lib.root, bad));
    }
    // Nothing to write to, or to remove: the library folder itself is no file.
    refused(resolve_for_write(&lib.root, ""));
    refused(resolve_entry(&lib.root, ""));
    // As v0.6.3: reading "nothing" leads to the library folder, which the caller finds no file.
    assert!(resolve_in_root(&lib.root, "").unwrap().is_dir());
}

#[test]
fn a_file_that_does_not_exist_yet_is_resolved_by_its_nearest_folder() {
    let lib = lib();
    fs::create_dir_all(lib.root.join(".arbor")).unwrap();
    let at = resolve_for_write(&lib.root, ".arbor/users/a@b/chat/Bio/index.json").unwrap();
    assert!(at.starts_with(lib.root.canonicalize().unwrap()));
    assert!(at.ends_with(".arbor/users/a@b/chat/Bio/index.json"));
    assert!(
        !lib.root.join(".arbor/users").exists(),
        "nothing is made by resolving"
    );
}

#[test]
fn a_write_through_a_link_that_leaves_the_library_is_refused_at_every_level() {
    let lib = lib();
    let elsewhere = outside(&lib, "elsewhere");
    // `.arbor` itself, the user's folder, the chat folder, a legacy file, and the file.
    fs::create_dir_all(lib.root.join("real")).unwrap();
    symlink(&elsewhere, lib.root.join(".arbor")).unwrap();
    refused(resolve_for_write(
        &lib.root,
        ".arbor/users/x/chat/Bio/index.json",
    ));
    fs::remove_file(lib.root.join(".arbor")).unwrap();

    fs::create_dir_all(lib.root.join(".arbor/users")).unwrap();
    symlink(&elsewhere, lib.root.join(".arbor/users/x")).unwrap();
    refused(resolve_for_write(
        &lib.root,
        ".arbor/users/x/chat/Bio/index.json",
    ));
    refused(resolve_entry(
        &lib.root,
        ".arbor/users/x/chat/Bio/index.json",
    ));

    fs::create_dir_all(lib.root.join(".arbor/users/y/chat")).unwrap();
    symlink(&elsewhere, lib.root.join(".arbor/users/y/chat/Bio")).unwrap();
    refused(resolve_for_write(
        &lib.root,
        ".arbor/users/y/chat/Bio/index.json",
    ));

    fs::create_dir_all(lib.root.join(".arbor/chat")).unwrap();
    symlink(
        elsewhere.join("legacy.jsonl"),
        lib.root.join(".arbor/chat/Bio.jsonl"),
    )
    .unwrap();
    refused(resolve_for_write(&lib.root, ".arbor/chat/Bio.jsonl"));

    fs::write(elsewhere.join("target.json"), "x").unwrap();
    symlink(
        elsewhere.join("target.json"),
        lib.root.join(".arbor/users/y/index.json"),
    )
    .unwrap();
    refused(resolve_for_write(&lib.root, ".arbor/users/y/index.json"));
    // What is renamed or deleted is the link itself, which is in the library.
    assert_eq!(
        resolve_entry(&lib.root, ".arbor/users/y/index.json").unwrap(),
        lib.root
            .canonicalize()
            .unwrap()
            .join(".arbor/users/y/index.json")
    );
    assert_eq!(
        fs::read_to_string(elsewhere.join("target.json")).unwrap(),
        "x"
    );
}

#[test]
fn a_link_inside_the_library_may_lead_to_another_place_inside_it_and_an_entry_stays_the_link() {
    let lib = lib();
    fs::create_dir_all(lib.root.join("a")).unwrap();
    fs::write(lib.root.join("a/real.md"), "r").unwrap();
    symlink(lib.root.join("a/real.md"), lib.root.join("a/link.md")).unwrap();
    let canon = lib.root.canonicalize().unwrap();
    assert_eq!(
        resolve_in_root(&lib.root, "a/link.md").unwrap(),
        canon.join("a/real.md")
    );
    assert_eq!(
        resolve_for_write(&lib.root, "a/link.md").unwrap(),
        canon.join("a/real.md")
    );
    assert_eq!(
        resolve_entry(&lib.root, "a/link.md").unwrap(),
        canon.join("a/link.md")
    );
}

#[test]
fn a_name_that_is_a_link_to_nothing_is_refused_for_writes_and_reads() {
    let lib = lib();
    symlink(lib.root.join("nowhere"), lib.root.join("dangling")).unwrap();
    refused(resolve_for_write(&lib.root, "dangling"));
    refused(resolve_for_write(&lib.root, "dangling/inside.json"));
    refused(resolve_in_root(&lib.root, "dangling"));
    refused(resolve_entry(&lib.root, "dangling/inside.json"));
    assert!(
        resolve_entry(&lib.root, "dangling").is_ok(),
        "a link can go"
    );
}

#[test]
fn a_library_that_does_not_exist_is_refused() {
    let lib = lib();
    refused(resolve_for_write(&lib.root.join("gone"), "a.json"));
    refused(resolve_in_root(&lib.root.join("gone"), "a.json"));
}

// ---- the user's folder --------------------------------------------------------------------

#[test]
fn git_user_dirname_uses_effective_global_email() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "global");
    let global = scratch.decoy_home.join("global-gitconfig");
    fs::write(&global, "[user]\n\temail = global-only@example.com\n").unwrap();
    let git = Git::for_test(&scratch.decoy_home, Duration::from_secs(60))
        .with_env("GIT_CONFIG_GLOBAL", &global);
    assert!(git
        .run(Some(&root), &["init", "-q"], &[])
        .unwrap()
        .success());
    assert_eq!(
        git_user_dirname(&git, &root).unwrap(),
        "global-only@example.com"
    );
    // The library's own identity comes before the global one.
    git.run(
        Some(&root),
        &["config", "user.email", "own@example.com"],
        &[],
    )
    .unwrap();
    assert_eq!(git_user_dirname(&git, &root).unwrap(), "own@example.com");
}

#[test]
fn with_no_email_anywhere_the_folder_is_the_fallback() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "none");
    let lib = Lib::init_without_identity(scratch, root);
    assert_eq!(
        git_user_dirname(&lib.git, &lib.root).unwrap(),
        "arbor@localhost"
    );
    // Not a repository at all: git config reads the (empty) global file and says nothing.
    let plain = outside(&lib, "plain");
    assert_eq!(
        git_user_dirname(&lib.git, &plain).unwrap(),
        "arbor@localhost"
    );
}

#[test]
fn an_email_that_is_not_one_plain_name_is_the_fallback() {
    let lib = lib();
    for unsafe_email in [
        "a/b@x",
        files::UP,
        "a\\b@x",
        "a..b@x",
        ".",
        "",
        files::UP_TWO,
    ] {
        lib.git(&["config", "user.email", unsafe_email]);
        assert_eq!(
            git_user_dirname(&lib.git, &lib.root).unwrap(),
            "arbor@localhost",
            "{unsafe_email:?}"
        );
    }
    lib.git(&["config", "user.email", "  spaced@example.com  "]);
    assert_eq!(
        git_user_dirname(&lib.git, &lib.root).unwrap(),
        "spaced@example.com"
    );
}

#[test]
fn the_owners_own_git_config_is_never_read() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "hidden");
    // No identity in the library; the runner of a test reads the empty global file only.
    let git = test_git(&scratch);
    assert!(git
        .run(Some(&root), &["init", "-q"], &[])
        .unwrap()
        .success());
    let listed = git
        .run(Some(&root), &["config", "--show-origin", "--list"], &[])
        .unwrap()
        .stdout_lossy();
    assert!(!listed.contains("user.email"), "{listed}");
    assert_eq!(git_user_dirname(&git, &root).unwrap(), "arbor@localhost");
}

#[test]
fn git_that_cannot_run_or_takes_too_long_is_an_error_not_the_fallback() {
    let lib = lib();
    let missing = Git::for_test(&lib.scratch.decoy_home, Duration::from_secs(5))
        .with_program(lib.scratch.dir.path().join("no-such-git"));
    let error = git_user_dirname(&missing, &lib.root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("failed to run git: "),
        "{}",
        error.message
    );

    let slow = sh(&lib.scratch.root, "slow-git", "sleep 30");
    let git =
        Git::for_test(&lib.scratch.decoy_home, Duration::from_millis(300)).with_program(&slow);
    let error = UserArea::open(&git, &lib.root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "git took too long: git config --get user.email"
    );
}

#[test]
fn the_user_area_names_the_folder_once_and_builds_paths_in_it() {
    let lib = lib();
    let area = UserArea::open(&lib.git, &lib.root).unwrap();
    assert_eq!(area.dirname(), common::files::EMAIL);
    assert_eq!(
        area.relative("local/reading.json"),
        files::as_path(".arbor/users/member@example.com/local/reading.json")
    );
}

// ---- what a chat may be called ------------------------------------------------------------

#[test]
fn validate_chat_mode_rejects_quiz() {
    assert!(validate_chat_mode("ask").is_ok());
    assert!(validate_chat_mode("explain").is_ok());
    let error = validate_chat_mode("quiz").unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid chat mode: quiz")
    );
}

#[test]
fn library_chat_scope_is_a_valid_chat_course_but_no_class_name() {
    assert!(validate_chat_course(LIBRARY_CHAT_SCOPE).is_ok());
    assert!(!is_course_dir_name(LIBRARY_CHAT_SCOPE));
    assert!(validate_chat_course(files::UP).is_err());
    assert!(validate_chat_course("chat").is_err());
    assert_eq!(
        validate_chat_course("study").unwrap_err().message,
        "study is a reserved name and cannot be used as a class"
    );
    assert!(
        is_course_dir_name("Biology")
            && !is_course_dir_name("")
            && !is_course_dir_name("_arbor_cache")
    );
}

#[test]
fn library_chat_scope_refuses_lectures_and_passages() {
    let lectures = ["Bio/digests/intro.md".to_string()];
    assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, None, false).is_ok());
    assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, Some(&[]), false).is_ok());
    assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, Some(&lectures), false).is_err());
    assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, None, true).is_err());
    assert!(validate_library_chat_scope("Bio", Some(&lectures), true).is_ok());
}

#[test]
fn a_chat_line_needs_the_role_of_the_user_or_the_assistant() {
    assert!(validate_chat_line_role(&json!({"role": "user"})).is_ok());
    assert!(validate_chat_line_role(&json!({"role": "assistant"})).is_ok());
    assert_eq!(
        validate_chat_line_role(&json!({"role": "system"}))
            .unwrap_err()
            .message,
        "Invalid chat line role: system"
    );
    assert_eq!(
        validate_chat_line_role(&json!({"role": 3}))
            .unwrap_err()
            .message,
        "Chat line must have a role"
    );
}
