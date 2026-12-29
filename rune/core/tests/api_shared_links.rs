//! A link that leaves the library at each place the worker reads or writes for the three
//! shared-library commands that work in a library (`library-create`, `library-members` and
//! `library-provider`) is "Invalid path", the worker is not asked and nothing outside the library
//! changes; a link at a place a command does not look at is no refusal, and the command is asked.
//! What git brings in with a clone for `join_library` is git's to place, and is not looked at: the
//! folder is made by the clone itself.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use api_support::{put, text};
use arbor_core::api::sync::*;
use arbor_core::{ApiError, ErrorKind};
use common::{library_in, tree_of};
use core_support::{make_repository, Running, Setup};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true}' ;;
  library-create|library-members|library-provider) echo '{"name":"S","created_by":"me@x.org","members":[{"email":"me@x.org","role":"owner"}]}' ;;
esac
"#;

const MARKER: &str = "kept-outside-marker";

#[derive(Clone, Copy, Debug)]
enum Function {
    Create,
    Members,
    Provider,
}

const FUNCTIONS: [Function; 3] = [Function::Create, Function::Members, Function::Provider];

/// Each place a link can stand, whether it is a folder, and the functions that look there.
const PLACES: [(&str, bool, &[Function]); 11] = [
    (
        ".arbor",
        true,
        &[Function::Create, Function::Members, Function::Provider],
    ),
    (
        ".arbor/library.json",
        false,
        &[Function::Create, Function::Members, Function::Provider],
    ),
    (".arbor/sync.json", false, &[Function::Create]),
    (
        ".git/arbor-locks",
        true,
        &[Function::Create, Function::Members, Function::Provider],
    ),
    (
        ".git/arbor-locks/git.lock",
        false,
        &[Function::Create, Function::Members, Function::Provider],
    ),
    (".arbor/settings.json", false, &[]),
    (".arbor/courses.json", false, &[]),
    (".gitignore", false, &[]),
    (".git/info/exclude", false, &[]),
    (".git/arbor-locks/sync-owed", false, &[]),
    ("Bio", true, &[]),
];

fn library(run: &Running) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/a.md", "# Cells\n");
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "me@x.org", "members": [
            {"email": "me@x.org", "role": "owner"}]})
        .to_string(),
    );
    for file in [
        ".arbor/sync.json",
        ".arbor/settings.json",
        ".arbor/courses.json",
        ".gitignore",
        ".git/info/exclude",
        ".git/arbor-locks/git.lock",
        ".git/arbor-locks/sync-owed",
    ] {
        put(&root, file, "{}");
    }
    root
}

/// Replaces `place` of the library with a link to something outside it that holds the marker.
fn linked_out(run: &Running, root: &Path, place: &str, folder: bool) -> PathBuf {
    let outside = run.scratch.dir.path().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    let target = if folder {
        put(&outside, "library.json", MARKER);
        put(&outside, "git.lock", MARKER);
        outside.clone()
    } else {
        let file = outside.join("file");
        fs::write(&file, MARKER).unwrap();
        file
    };
    let at = root.join(place);
    if at.is_dir() {
        fs::remove_dir_all(&at).unwrap();
    } else {
        fs::remove_file(&at).unwrap();
    }
    symlink(&target, &at).unwrap();
    outside
}

fn call(run: &Running, root: &Path, function: Function) -> Result<(), ApiError> {
    let r = text(root);
    match function {
        Function::Create => create_shared_library(
            &run.core,
            CreateSharedLibraryArgs {
                root: r,
                name: None,
            },
        )
        .map(drop),
        Function::Members => library_set_members(
            &run.core,
            LibrarySetMembersArgs {
                root: r,
                members: vec![arbor_core::api::library::Member {
                    email: "me@x.org".into(),
                    role: "owner".into(),
                }],
            },
        )
        .map(drop),
        Function::Provider => library_set_provider(
            &run.core,
            LibrarySetProviderArgs {
                root: r,
                id: Some("claude".into()),
                model: Some("m".into()),
                clear: false,
            },
        )
        .map(drop),
    }
}

fn asked(run: &Running) -> usize {
    run.calls()
        .iter()
        .filter(|call| !call.starts_with("check-auth"))
        .count()
}

#[test]
fn a_link_out_of_the_library_is_invalid_path_where_each_command_looks_and_nothing_is_asked_or_changed_outside(
) {
    for (place, folder, refusing) in PLACES {
        for function in FUNCTIONS {
            let run = Setup::new().with_worker(WORKER).start();
            let root = library(&run);
            let outside = linked_out(&run, &root, place, folder);
            let before = tree_of(&outside);
            let asked_before = asked(&run);

            let answer = call(&run, &root, function);

            let label = format!("{function:?} / {place}");
            assert_eq!(tree_of(&outside), before, "{label}: the outside changed");
            assert!(
                fs::symlink_metadata(root.join(place))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{label}: the link is gone"
            );
            let shown = format!("{answer:?}");
            assert!(!shown.contains(MARKER), "{label}: {shown}");
            if refusing
                .iter()
                .any(|f| format!("{f:?}") == format!("{function:?}"))
            {
                let error = answer.expect_err(&label);
                assert_eq!(
                    (error.kind, error.message.as_str()),
                    (ErrorKind::Invalid, "Invalid path"),
                    "{label}"
                );
                assert_eq!(asked(&run), asked_before, "{label}: the worker was asked");
            } else {
                answer.unwrap_or_else(|error| panic!("{label}: {error:?}"));
                assert_eq!(asked(&run), asked_before + 1, "{label}");
            }
        }
    }
}

/// A member file that is a link to nothing is not there to read, but the worker writes through
/// the link: the file it would make is out of the library, so it is refused as well, and nothing is
/// made out there.
#[test]
fn a_member_file_that_is_a_link_to_nothing_is_refused_for_each_command_and_nothing_is_made_outside()
{
    for function in FUNCTIONS {
        let run = Setup::new().with_worker(WORKER).start();
        let root = library(&run);
        let outside = run.scratch.dir.path().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let at = root.join(".arbor/library.json");
        fs::remove_file(&at).unwrap();
        symlink(outside.join("missing"), &at).unwrap();
        let before = tree_of(&outside);
        let asked_before = asked(&run);

        let error = call(&run, &root, function).unwrap_err();

        let label = format!("{function:?}");
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{label}"
        );
        assert_eq!(asked(&run), asked_before, "{label}: the worker was asked");
        assert_eq!(tree_of(&outside), before, "{label}");
        assert!(!outside.join("missing").exists(), "{label}");
    }
}
