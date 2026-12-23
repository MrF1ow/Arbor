//! D32: `arbor-rune` takes Rune's headless flags and refuses any other flag with its usage and exit 2.

use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_arbor-rune"))
        .args(args)
        .output()
        .unwrap()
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
    let out = Command::new(env!("CARGO_BIN_EXE_arbor-rune"))
        .arg("--snap")
        .arg(bad)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not valid UTF-8"), "{stderr}");
    assert!(stderr.contains("usage: arbor-rune"), "{stderr}");
}
