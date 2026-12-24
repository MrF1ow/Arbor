//! The `PATH` a child gets: v0.6.3's order, worked out by pure functions, and the login shell
//! that is asked for its own, which no test ever runs for real.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use arbor_core::process::path::{
    augmented_path_from, extract_login_shell_path, login_shell_path_capped, login_shell_path_with,
    ToolPath, LOGIN_SHELL_LIMIT,
};
use common::standin::sh;
use common::{child_root, run_in_child, Scratch};

fn text(path: std::ffi::OsString) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn augmented_path_puts_homebrew_ahead_of_usr_bin() {
    let path = text(augmented_path_from(
        Some(Path::new("/home/ada")),
        None,
        Some("/usr/bin:/bin"),
    ));
    let brew = path.find("/opt/homebrew/bin").expect("homebrew");
    let usr = path.find("/usr/bin").expect("usr");
    assert!(brew < usr);
    assert!(path.contains("/home/ada/.local/bin"));
}

#[test]
fn augmented_path_prefers_login_shell_and_dedupes() {
    let path = text(augmented_path_from(
        Some(Path::new("/home/ada")),
        Some("/custom/bin:/opt/homebrew/bin"),
        Some("/usr/bin:/custom/bin"),
    ));
    let parts: Vec<&str> = path.split(':').collect();
    assert_eq!(parts[0], "/custom/bin");
    assert_eq!(parts.iter().filter(|p| **p == "/custom/bin").count(), 1);
    let brew = parts
        .iter()
        .position(|p| *p == "/opt/homebrew/bin")
        .unwrap();
    let usr = parts.iter().position(|p| *p == "/usr/bin").unwrap();
    assert!(brew < usr);
}

#[test]
fn augmented_path_handles_empty_optional_inputs() {
    let path = text(augmented_path_from(None, None, None));
    assert!(path.contains("/opt/homebrew/bin"));
    assert!(path.contains("/usr/local/bin"));
    let empty = text(augmented_path_from(None, Some(""), Some("")));
    assert_eq!(empty, "/opt/homebrew/bin:/usr/local/bin");
}

/// v0.6.3's whole order, in one line.
#[test]
fn the_order_is_login_shell_then_the_home_tool_folders_then_homebrew_then_the_apps_own() {
    let path = text(augmented_path_from(
        Some(Path::new("/h")),
        Some("/login/a:/login/b"),
        Some("/app/a:/app/b"),
    ));
    assert_eq!(
        path,
        "/login/a:/login/b:/h/.local/bin:/h/.grok/bin:/h/.claude/local:/h/.npm-global/bin:/h/.bun/bin:/h/.volta/bin:/h/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/app/a:/app/b"
    );
}

#[test]
fn extract_login_shell_path_parses_markers() {
    assert_eq!(
        extract_login_shell_path("noise __ARBOR_PATH__/a:/b__ARBOR_PATH__ tail"),
        Some("/a:/b".to_string())
    );
    assert_eq!(
        extract_login_shell_path("__ARBOR_PATH____ARBOR_PATH__"),
        None
    );
    assert_eq!(extract_login_shell_path("no marks at all"), None);
    assert_eq!(
        extract_login_shell_path("__ARBOR_PATH__/only-one-mark"),
        None
    );
}

#[test]
fn the_login_shell_gets_three_seconds() {
    assert_eq!(LOGIN_SHELL_LIMIT, Duration::from_secs(3));
}

#[test]
fn a_login_shell_that_prints_its_path_is_asked_as_an_interactive_login_shell_with_no_input() {
    let scratch = Scratch::new();
    let shell = sh(
        &scratch.root,
        "fake-shell",
        "here=\"$(dirname \"$0\")\"\necho \"$@\" > \"$here/args\"\ncat > \"$here/stdin-seen\"\nprintf 'motd\\n__ARBOR_PATH__/stand/in:/bin__ARBOR_PATH__'",
    );
    let found = login_shell_path_with(&shell, Duration::from_secs(10));
    assert_eq!(found.as_deref(), Some("/stand/in:/bin"));
    let args = common::read(&scratch.root.join("args"));
    assert!(args.starts_with("-ilc printf"), "{args}");
    assert_eq!(
        common::read(&scratch.root.join("stdin-seen")),
        "",
        "stdin is /dev/null"
    );
}

#[test]
fn a_login_shell_that_takes_longer_than_the_limit_is_killed_and_no_path_is_used() {
    let scratch = Scratch::new();
    let shell = sh(&scratch.root, "slow-shell", "sleep 30");
    let start = Instant::now();
    let found = login_shell_path_with(&shell, Duration::from_millis(300));
    assert_eq!(found, None);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

/// A shell that prints without end is killed at the limit, and what it printed is not taken for a
/// `PATH`: with room enough the same shell answers.
#[test]
fn a_login_shell_that_prints_past_the_output_limit_is_killed_and_no_path_is_used() {
    let scratch = Scratch::new();
    let shell = sh(
        &scratch.root,
        "chatty-shell",
        "printf '__ARBOR_PATH__/stand/in:/bin'\nyes x | head -c 5000000 | tr -d '\\n'\nprintf '__ARBOR_PATH__'",
    );
    let limit = Duration::from_secs(10);
    let start = Instant::now();
    assert_eq!(login_shell_path_capped(&shell, limit, 1024 * 1024), None);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    let roomy = login_shell_path_capped(&shell, limit, 16 * 1024 * 1024).unwrap();
    assert!(roomy.starts_with("/stand/in:/bin"), "{}", &roomy[..20]);
    assert_eq!(roomy.len(), "/stand/in:/bin".len() + 5_000_000 / 2);
}

#[test]
fn a_login_shell_that_fails_or_is_missing_gives_no_path() {
    let scratch = Scratch::new();
    let failing = sh(
        &scratch.root,
        "failing-shell",
        "printf '__ARBOR_PATH__/x__ARBOR_PATH__'\nexit 1",
    );
    assert_eq!(
        login_shell_path_with(&failing, Duration::from_secs(10)),
        None
    );
    let missing = scratch.root.join("no-shell");
    assert_eq!(
        login_shell_path_with(&missing, Duration::from_secs(10)),
        None
    );
}

/// In a child whose `SHELL` is a recording stand-in: asks for a test path.
#[test]
fn scenario_tool_path_without_a_login_shell() {
    let Some(root) = child_root() else { return };
    let home = root.join("tool-home");
    let value = ToolPath::without_login_shell(home.clone()).value();
    std::fs::write(root.join("value"), value.to_string_lossy().as_bytes()).unwrap();
}

#[test]
fn a_path_for_tests_starts_with_the_scratch_homes_folders_and_never_runs_the_login_shell() {
    let scratch = Scratch::new();
    let recorder = sh(
        &scratch.root,
        "recording-shell",
        "echo asked >> \"$(dirname \"$0\")/asked\"\nexit 1",
    );
    let out = run_in_child(
        "scenario_tool_path_without_a_login_shell",
        &scratch,
        &[("SHELL", recorder.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = common::read(&scratch.root.join("value"));
    let home = scratch.root.join("tool-home");
    assert!(
        value.starts_with(&format!("{}/.local/bin:", home.display())),
        "{value}"
    );
    assert!(
        !scratch.root.join("asked").exists(),
        "the login shell was run"
    );
}

/// In a child whose `SHELL` prints a known path: the app's tool path asks it, once.
#[cfg(target_os = "macos")]
#[test]
fn scenario_tool_path_for_the_app() {
    let Some(root) = child_root() else { return };
    let path = ToolPath::app(Some(root.join("app-home")));
    let first = path.value();
    let second = path.value();
    assert_eq!(first, second);
    std::fs::write(root.join("value"), first.to_string_lossy().as_bytes()).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn the_apps_path_starts_with_what_the_login_shell_says_and_asks_it_once() {
    let scratch = Scratch::new();
    let shell = sh(
        &scratch.root,
        "login-shell",
        "echo asked >> \"$(dirname \"$0\")/asked\"\nprintf '__ARBOR_PATH__/from/login:/usr/bin__ARBOR_PATH__'",
    );
    let out = run_in_child(
        "scenario_tool_path_for_the_app",
        &scratch,
        &[("SHELL", shell.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = common::read(&scratch.root.join("value"));
    assert!(value.starts_with("/from/login:/usr/bin:"), "{value}");
    let asked = common::read(&scratch.root.join("asked"));
    assert_eq!(asked.lines().count(), 1, "asked once: {asked}");
}
