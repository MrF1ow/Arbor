//! The `PATH` a child gets: v0.6.3's order, worked out by pure functions, and the login shell
//! that is asked for its own, which no test ever runs for real.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use arbor_core::process::path::{
    augmented_path_from, extract_login_shell_path, login_shell_path_capped, login_shell_path_with,
    login_shell_program, LoginShellPath, ToolPath, LOGIN_SHELL_LIMIT,
};
use arbor_core::process::Fleet;
use common::standin::{is_own_child, pid_in, sh, wait_until_dead};
use common::{child_root, run_in_child, Scratch};

/// Polls until `done` says so, up to `limit`.
fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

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
    let found = login_shell_path_with(&shell, Duration::from_secs(10), None);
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
    let found = login_shell_path_with(&shell, Duration::from_millis(300), None);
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
    assert_eq!(
        login_shell_path_capped(&shell, limit, 1024 * 1024, None),
        None
    );
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    let roomy = login_shell_path_capped(&shell, limit, 16 * 1024 * 1024, None).unwrap();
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
        login_shell_path_with(&failing, Duration::from_secs(10), None),
        None
    );
    let missing = scratch.root.join("no-shell");
    assert_eq!(
        login_shell_path_with(&missing, Duration::from_secs(10), None),
        None
    );
}

/// In a child whose `SHELL` is a recording stand-in: asks for a test path.
#[test]
fn scenario_tool_path_without_a_login_shell() {
    let Some(root) = child_root() else { return };
    let home = root.join("tool-home");
    let value = ToolPath::without_login_shell(home.clone()).value(None);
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

/// A stand-in shell that records each time it is asked and prints `path`.
fn recording_shell(scratch: &Scratch, name: &str, path: &str) -> std::path::PathBuf {
    sh(
        &scratch.root,
        name,
        &format!(
            "echo asked >> \"$(dirname \"$0\")/{name}-asked\"\nprintf '__ARBOR_PATH__{path}__ARBOR_PATH__'"
        ),
    )
}

/// The app's path starts with what the login shell says, and the shell is asked once for the whole
/// run, whoever asks again and whatever shell they name. The shell is a stand-in: the app's own
/// `ToolPath` is never asked its `value()` here, since that asks the owner's login shell.
#[test]
fn the_apps_path_starts_with_what_the_login_shell_says_and_asks_it_once() {
    let scratch = Scratch::new();
    let shell = recording_shell(&scratch, "login-shell", "/from/login:/usr/bin");
    let other = recording_shell(&scratch, "other-shell", "/from/another");
    let asked = LoginShellPath::new();
    let first = asked.get(&shell, Duration::from_secs(10), Some(&Fleet::new()));
    let second = asked.get(&other, Duration::from_secs(10), None);
    assert_eq!(first.as_deref(), Some("/from/login:/usr/bin"));
    assert_eq!(second, first, "the answer is the run's");
    let path = text(augmented_path_from(
        Some(&scratch.root.join("app-home")),
        first.as_deref(),
        Some("/usr/bin"),
    ));
    assert!(path.starts_with("/from/login:/usr/bin:"), "{path}");
    assert_eq!(
        common::read(&scratch.root.join("login-shell-asked"))
            .lines()
            .count(),
        1
    );
    assert!(!scratch.root.join("other-shell-asked").exists());
}

#[test]
fn a_login_shell_that_failed_by_itself_is_kept_as_the_answer_and_not_asked_again() {
    let scratch = Scratch::new();
    let failing = sh(
        &scratch.root,
        "failing-shell",
        "echo asked >> \"$(dirname \"$0\")/asked\"\nexit 1",
    );
    let good = recording_shell(&scratch, "good-shell", "/from/login");
    let asked = LoginShellPath::new();
    assert_eq!(asked.get(&failing, Duration::from_secs(10), None), None);
    assert_eq!(asked.get(&good, Duration::from_secs(10), None), None);
    assert!(!scratch.root.join("good-shell-asked").exists());
}

/// A stand-in shell that writes its own id and then waits.
fn waiting_shell(scratch: &Scratch) -> std::path::PathBuf {
    sh(
        &scratch.root,
        "waiting-shell",
        "echo $$ > \"$(dirname \"$0\")/shell-pid\"\nsleep 120",
    )
}

/// Starts the question to `shell` on a thread, in `fleet`, and returns the thread and the id of the
/// shell, which is checked to be this test's own child.
fn ask_in_the_background(
    asked: &std::sync::Arc<LoginShellPath>,
    shell: &Path,
    fleet: &Fleet,
    scratch: &Scratch,
) -> (std::thread::JoinHandle<Option<String>>, u32) {
    let (asked, shell, fleet) = (asked.clone(), shell.to_path_buf(), fleet.clone());
    let thread =
        std::thread::spawn(move || asked.get(&shell, Duration::from_secs(3600), Some(&fleet)));
    let file = scratch.root.join("shell-pid");
    assert!(until(Duration::from_secs(60), || pid_in(&file).is_some()));
    let pid = pid_in(&file).unwrap();
    assert!(is_own_child(pid), "{pid} is not a child of this test");
    (thread, pid)
}

#[test]
fn a_login_shell_that_is_being_asked_is_in_the_fleet_and_a_close_ends_it_with_no_answer_kept() {
    let scratch = Scratch::new();
    let waiting = waiting_shell(&scratch);
    let good = recording_shell(&scratch, "good-shell", "/from/login:/usr/bin");
    let asked = std::sync::Arc::new(LoginShellPath::new());
    let fleet = Fleet::new();
    let _ends_children = common::standin::KillFleetOnDrop(fleet.clone());
    let (thread, pid) = ask_in_the_background(&asked, &waiting, &fleet, &scratch);
    // Entered, not spared: a quit ends it with the rest.
    assert_eq!(fleet.counts(), (1, 0));
    assert!(fleet.close(Duration::from_secs(5)));
    assert_eq!(thread.join().unwrap(), None);
    assert!(
        wait_until_dead(pid, Duration::from_secs(60)),
        "the shell outlived the close"
    );
    assert_eq!(fleet.counts(), (0, 0));
    // The question was cut short: that is not the shell's answer. The next one, in a fleet that
    // is open, asks the shell again and gets its path.
    let found = asked.get(&good, Duration::from_secs(10), Some(&Fleet::new()));
    assert_eq!(found.as_deref(), Some("/from/login:/usr/bin"));
}

#[test]
fn a_login_shell_asked_after_the_fleet_closed_is_not_started_and_the_refusal_is_not_kept() {
    let scratch = Scratch::new();
    let good = recording_shell(&scratch, "good-shell", "/from/login");
    let asked = LoginShellPath::new();
    let closed = Fleet::new();
    assert!(closed.close(Duration::from_secs(1)));
    assert_eq!(
        asked.get(&good, Duration::from_secs(10), Some(&closed)),
        None
    );
    assert!(
        !scratch.root.join("good-shell-asked").exists(),
        "a shell was started after the quit"
    );
    let found = asked.get(&good, Duration::from_secs(10), Some(&Fleet::new()));
    assert_eq!(found.as_deref(), Some("/from/login"));
}

#[test]
fn the_login_shell_is_the_one_the_shell_variable_names_or_zsh() {
    use std::ffi::OsString;
    use std::path::PathBuf;
    assert_eq!(
        login_shell_program(Some(OsString::from("/opt/homebrew/bin/fish"))),
        PathBuf::from("/opt/homebrew/bin/fish")
    );
    assert_eq!(login_shell_program(None), PathBuf::from("/bin/zsh"));
    assert_eq!(
        login_shell_program(Some(OsString::new())),
        PathBuf::from("/bin/zsh")
    );
}
