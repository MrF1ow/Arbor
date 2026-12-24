//! D32: `arbor-rune` takes Rune's headless flags and refuses any other flag with its usage and exit 2.

mod common;

use common::{arbor_rune, scratch_home, KEPT};

fn run(args: &[&str]) -> std::process::Output {
    arbor_rune().args(args).output().unwrap()
}

#[test]
fn an_unknown_flag_gets_the_usage_and_exit_2() {
    let out = run(&["--import-helper"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown flag --import-helper"), "{stderr}");
    assert!(stderr.contains("usage: arbor-rune"), "{stderr}");
    assert!(
        stderr.contains("--snap OUT.png"),
        "the usage lists Rune's flags: {stderr}"
    );
}

#[test]
fn a_known_flag_without_its_value_gets_exit_2() {
    let out = run(&["--snap"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--snap needs a value"));
}

/// An argument list that isn't a headless run is refused before any window opens. The check itself is
/// judged at the function (`cli::tests::argument_lists_table`); these three are binary runs of it.
#[test]
fn an_argument_that_would_open_a_window_gets_the_usage_and_exit_2() {
    for (args, want) in [
        (&["--snap=out.png"][..], "unknown flag --snap=out.png"),
        (&["out.png"], "unexpected argument out.png"),
        (&["--theme", "dark"], "would open a window"),
    ] {
        let out = run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(want), "{args:?}: {stderr}");
        assert!(stderr.contains("usage: arbor-rune"), "{args:?}: {stderr}");
    }
}

/// An argument that isn't UTF-8 gets the usage and exit 2, not a panic (exit 101). Cargo runs this only
/// once `cli::tests::a_non_utf8_argument_is_refused_not_a_panic` has judged the check at the function.
#[test]
fn a_non_utf8_argument_gets_the_usage_and_exit_2() {
    use std::os::unix::ffi::OsStrExt;
    let bad = std::ffi::OsStr::from_bytes(b"\xff.png");
    let out = arbor_rune().arg("--snap").arg(bad).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not valid UTF-8"), "{stderr}");
    assert!(stderr.contains("usage: arbor-rune"), "{stderr}");
}

/// The program is a normal build: with the owner's `HOME` it would find their settings and Keychain.
#[test]
fn the_program_gets_a_scratch_home_and_none_of_the_owner_s_variables() {
    let command = arbor_rune();
    let set: Vec<_> = command
        .get_envs()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect();
    let home = scratch_home();
    assert_eq!(set, [("HOME".as_ref(), home.as_os_str())]);
    assert_ne!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
    let removed: Vec<_> = command
        .get_envs()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| name)
        .collect();
    let mut left = Vec::new();
    for (name, _) in std::env::vars_os() {
        let kept = name == "HOME" || KEPT.iter().any(|kept| name == *kept);
        if !kept && !removed.contains(&name.as_os_str()) {
            left.push(name);
        }
    }
    assert!(left.is_empty(), "the program would still get {left:?}");
    assert_eq!(
        KEPT,
        ["PATH", "TMPDIR", "USER", "LOGNAME", "SHELL", "LANG", "CI"],
        "a variable that leads to files or keys must not be kept"
    );
}

#[test]
fn only_the_common_helper_starts_the_program() {
    // Put together here, so that this file doesn't hold the name it looks for.
    let name = ["CARGO_BIN", "EXE"].join("_");
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut named = Vec::new();
    let mut folders = vec![tests.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs")
                && std::fs::read_to_string(&path).unwrap().contains(&name)
            {
                named.push(path.strip_prefix(&tests).unwrap().to_path_buf());
            }
        }
    }
    assert_eq!(named, [std::path::Path::new("common/mod.rs")]);
}
