//! How Core runs `git`: with prompts off, in its own session, `--` before every path or URL, and
//! killed at its deadline. Stand-ins show what `git` was given; real `git` runs only in scratch
//! repositories under the scratch `HOME`, with no system-wide configuration.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::{ApiError, ErrorKind, Git};
use common::standin::{flood_pid, pid_in, python, sh, until_written, wait_until_dead, FLOOD_BODY};
use common::{awkward, child_root, run_in_child, Scratch};

const PROMPT: Duration = Duration::from_secs(20);

/// A stand-in `git` that writes down what it was given and how it was started.
fn recording_git(dir: &Path) -> PathBuf {
    python(
        dir,
        "git",
        r#"
import json, os, stat, sys
here = os.path.dirname(os.path.abspath(__file__))
st = os.fstat(0)
note = {
    "argv": sys.argv[1:],
    "prompt": os.environ.get("GIT_TERMINAL_PROMPT"),
    "literal_pathspecs": os.environ.get("GIT_LITERAL_PATHSPECS"),
    "no_system_config": os.environ.get("GIT_CONFIG_NOSYSTEM"),
    "leads_session": os.getsid(0) == os.getpid(),
    "stdin_is_dev_null": stat.S_ISCHR(st.st_mode) and st.st_rdev == os.stat('/dev/null').st_rdev,
}
with open(os.path.join(here, "note.json"), "w") as f:
    json.dump(note, f)
sys.stdout.buffer.write(b"out\xff")
sys.stderr.buffer.write(b"err\xfe")
sys.exit(int(os.environ.get("STAND_IN_EXIT", "0")))
"#,
    )
}

fn note(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&common::read(&dir.join("note.json"))).unwrap()
}

fn os(value: &str) -> &OsStr {
    OsStr::new(value)
}

#[test]
fn git_runs_with_prompts_off_no_input_and_its_own_session_and_the_paths_follow_a_double_dash() {
    let scratch = Scratch::new();
    let program = recording_git(&scratch.root);
    let git = Git::for_test(&scratch.root, PROMPT).with_program(&program);
    let repo = scratch.root.join("repo");
    let output = git
        .run(
            Some(&repo),
            &["add", "--intent-to-add"],
            &[os("a.txt"), os("dir/b.txt")],
        )
        .unwrap();
    let seen = note(&scratch.root);
    assert_eq!(
        seen["argv"],
        serde_json::json!([
            "-C",
            repo.to_str().unwrap(),
            "add",
            "--intent-to-add",
            "--",
            "a.txt",
            "dir/b.txt"
        ])
    );
    assert_eq!(seen["prompt"], "0");
    assert_eq!(seen["literal_pathspecs"], "1");
    assert_eq!(seen["leads_session"], true);
    assert_eq!(seen["stdin_is_dev_null"], true);
    // What it wrote is kept as bytes, and read as text only when asked.
    assert_eq!(output.code, Some(0));
    assert!(output.success());
    assert_eq!(output.stdout, b"out\xff");
    assert_eq!(output.stderr, b"err\xfe");
    assert_eq!(output.stdout_lossy(), "out\u{fffd}");
    assert_eq!(output.stderr_lossy(), "err\u{fffd}");
}

/// A `{:?}` of the runner or of what a call gave back shows no value a variable holds and none of
/// what git printed.
#[test]
fn the_debug_text_of_the_runner_and_of_a_git_output_shows_no_value() {
    let scratch = Scratch::new();
    // A test runner has one variable of its own, `GIT_CONFIG_NOSYSTEM=1`.
    let git = Git::for_test(&scratch.root, PROMPT);
    let shown = format!("{git:?}");
    assert!(shown.contains("GIT_CONFIG_NOSYSTEM"), "{shown}");
    assert!(!shown.contains("\"1\""), "{shown}");
    let printing = sh(
        &scratch.root,
        "printing-git",
        "echo out-6a1b; echo err-2c3d >&2",
    );
    let output = Git::for_test(&scratch.root, PROMPT)
        .with_program(&printing)
        .run(None, &["status"], &[])
        .unwrap();
    assert_eq!(output.stdout, b"out-6a1b\n");
    let shown = format!("{output:?}");
    for hidden in ["out-6a1b", "err-2c3d"] {
        assert!(!shown.contains(hidden), "{hidden} is shown: {shown}");
    }
}

#[test]
fn a_call_with_no_paths_has_no_double_dash_and_a_failing_git_is_an_output_not_an_error() {
    let scratch = Scratch::new();
    let program = recording_git(&scratch.root);
    let git = Git::for_test(&scratch.root, PROMPT).with_program(&program);
    let output = git.run(None, &["rev-parse", "HEAD"], &[]).unwrap();
    assert_eq!(
        note(&scratch.root)["argv"],
        serde_json::json!(["rev-parse", "HEAD"])
    );
    assert!(output.success());
    // A stand-in that exits 3 gives its output with that code.
    let failing = sh(
        &scratch.root,
        "failing-git",
        "echo 'fatal: nope' >&2\nexit 3",
    );
    let git = Git::for_test(&scratch.root, PROMPT).with_program(&failing);
    let output = git.run(None, &["status"], &[]).unwrap();
    assert_eq!(output.code, Some(3));
    assert!(!output.success());
    assert_eq!(output.stderr_lossy(), "fatal: nope\n");
}

/// Every awkward path, and every URL form, goes after `--` as one argument, whatever it holds.
#[test]
fn every_awkward_path_and_every_url_form_goes_after_the_double_dash_as_one_argument() {
    let scratch = Scratch::new();
    let program = recording_git(&scratch.root);
    let git = Git::for_test(&scratch.root, PROMPT).with_program(&program);
    let urls = [
        "https://example.com/r.git",
        "ssh://git@example.com/r.git",
        "git@example.com:r.git",
        "/abs/local/repo",
        "file:///abs/local/repo",
        "-oProxyCommand=touch evil",
        "--upload-pack=touch evil",
        "ext::sh -c evil",
        "fd::3",
        " https://leading-space",
        "https://example.com/a b",
    ];
    let mut values = awkward::all();
    values.extend(awkward::NUMBERS.iter().map(|n| n.to_string()));
    values.extend(urls.iter().map(|u| u.to_string()));
    for value in values {
        let result = git.run(None, &["clone", "--quiet"], &[os(&value), os("dest")]);
        if awkward::has_nul(&value) {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Invalid, "{value:?}");
            continue;
        }
        result.unwrap_or_else(|e| panic!("{value:?}: {e}"));
        let argv = note(&scratch.root)["argv"].clone();
        let argv: Vec<&str> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert_eq!(argv.len(), 5, "{value:?}: {argv:?}");
        assert_eq!(argv[..3], ["clone", "--quiet", "--"], "{value:?}");
        assert_eq!(argv[3], value, "the path is passed as it is");
        assert_eq!(argv[4], "dest");
    }
}

#[test]
fn a_double_dash_among_the_arguments_a_relative_folder_and_a_nul_byte_are_refused_before_git_starts(
) {
    let scratch = Scratch::new();
    let program = recording_git(&scratch.root);
    let git = Git::for_test(&scratch.root, PROMPT).with_program(&program);
    let error = git.run(None, &["add", "--", "x"], &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let error = git
        .run(Some(Path::new("relative/folder")), &["status"], &[])
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let error = git.run(None, &["status\0"], &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(
        !scratch.root.join("note.json").exists(),
        "git was started for a refused call"
    );
}

#[test]
fn git_past_its_deadline_is_killed_with_its_children_and_fails_as_took_too_long_with_no_password() {
    let scratch = Scratch::new();
    // The delay before the pid is written is what a busy machine does to a stand-in: a deadline
    // that is shorter than it kills the stand-in before it wrote anything.
    let slow = sh(
        &scratch.root,
        "slow-git",
        "here=\"$(dirname \"$0\")\"\nsleep 1\nsleep 30 &\necho $! > \"$here/child-pid\"\nwait",
    );
    let recorded = scratch.root.join("child-pid");
    until_written(
        Duration::from_millis(300),
        || pid_in(&recorded).is_some(),
        |deadline| {
            let _ = fs::remove_file(&recorded);
            let git = Git::for_test(&scratch.root, deadline).with_program(&slow);
            let start = Instant::now();
            let error = git
                .run(
                    None,
                    &["fetch", "--prune"],
                    &[os("https://me:hunter2@example.com/a.git")],
                )
                .unwrap_err();
            assert!(start.elapsed() < PROMPT + deadline, "{:?}", start.elapsed());
            assert_eq!(error.kind, ErrorKind::Io);
            assert_eq!(
                error.message,
                "git took too long: git fetch --prune -- https://***@example.com/a.git"
            );
            assert!(!error.message.contains("hunter2"));
        },
    );
    let child = pid_in(&recorded).expect("written before the deadline that ended the call");
    assert!(wait_until_dead(child, Duration::from_secs(10)));
}

/// What `git` prints is kept whole, so there is a limit: past it the call ends, the group is
/// killed, and the error names the command. No part of the output is given as if it were all.
#[test]
fn a_git_that_prints_past_the_limit_is_killed_and_the_error_names_the_command() {
    let scratch = Scratch::new();
    let flooding = python(&scratch.root, "flooding-git", FLOOD_BODY);
    let git = Git::for_test(&scratch.root, PROMPT)
        .with_program(&flooding)
        .with_output_limit(1024 * 1024);
    let start = Instant::now();
    let error = git
        .run(None, &["log", "--stat"], &[os("some/path")])
        .unwrap_err();
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "git printed more than 1 MiB of output: git log --stat -- some/path"
    );
    assert!(wait_until_dead(
        flood_pid(&scratch.root),
        Duration::from_secs(10)
    ));
}

#[test]
fn a_missing_git_fails_with_the_systems_own_error() {
    let scratch = Scratch::new();
    let git = Git::for_test(&scratch.root, PROMPT).with_program(scratch.root.join("no-git"));
    let error = git.run(None, &["status"], &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.starts_with("failed to run git: "), "{error}");
    assert!(
        error.message.contains("No such file or directory"),
        "{error}"
    );
}

#[test]
fn a_cancelled_token_ends_a_call_as_cancelled() {
    let scratch = Scratch::new();
    let slow = sh(&scratch.root, "slow-git", "sleep 30");
    let token = arbor_core::process::CancelToken::new();
    token.cancel();
    let git = Git::for_test(&scratch.root, PROMPT)
        .with_program(&slow)
        .with_cancel(token);
    let start = Instant::now();
    let error = git.run(None, &["pull"], &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(start.elapsed() < PROMPT);
}

// --- real git, in a scratch repository ---------------------------------------------------------

fn real_git(scratch: &Scratch) -> Git {
    Git::for_test(&scratch.root, PROMPT)
}

/// Makes a repository with an identity of its own, which is all `commit` needs.
fn scratch_repo(scratch: &Scratch) -> PathBuf {
    let git = real_git(scratch);
    let repo = scratch.root.join("work");
    fs::create_dir_all(&repo).unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "user.name", "Test"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        let out = git.run(Some(&repo), &args, &[]).unwrap();
        assert!(out.success(), "{args:?}: {}", out.stderr_lossy());
    }
    repo
}

/// Files whose names a command could take for an option or a shell could change.
#[test]
fn real_git_adds_and_lists_files_whose_names_look_like_options_or_hold_odd_characters() {
    let scratch = Scratch::new();
    let repo = scratch_repo(&scratch);
    let git = real_git(&scratch);
    let names = [
        "-rf",
        "--all",
        "a b c d.txt",
        "名前.txt",
        "a'b\"c",
        "a\nb",
        ".hidden",
        "~",
    ];
    for name in names {
        fs::write(repo.join(name), name).unwrap();
    }
    let paths: Vec<&OsStr> = names.iter().map(|n| os(n)).collect();
    let out = git.run(Some(&repo), &["add"], &paths).unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    let out = git
        .run(Some(&repo), &["commit", "--quiet", "-m", "files"], &[])
        .unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    let out = git.run(Some(&repo), &["ls-files", "-z"], &[]).unwrap();
    let mut listed: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8(n.to_vec()).unwrap())
        .collect();
    let mut expected: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    listed.sort();
    expected.sort();
    assert_eq!(listed, expected);
}

#[test]
fn real_git_takes_a_url_that_looks_like_an_option_as_a_repository_and_runs_nothing() {
    let scratch = Scratch::new();
    let git = real_git(&scratch);
    let marker = scratch.root.join("pwned");
    let evil = format!("--upload-pack=touch {}", marker.display());
    let out = git.run(None, &["ls-remote"], &[os(&evil)]).unwrap();
    assert!(!out.success());
    assert!(
        out.stderr_lossy()
            .contains("does not appear to be a git repository")
            || out.stderr_lossy().contains("not a git repository")
            || out.stderr_lossy().contains("fatal"),
        "{}",
        out.stderr_lossy()
    );
    assert!(!marker.exists(), "an option was run as a command");
}

/// A path is a plain name to git, never a pattern: `:(exclude)a` and `*.md` are file names here.
#[test]
fn real_git_takes_every_path_as_a_plain_name_and_never_as_a_pattern() {
    // (the files, the path given to `add`, the files that were added)
    let table: [(&[&str], &str, &[&str]); 3] = [
        (&[":(exclude)a", "b"], ":(exclude)a", &[":(exclude)a"]),
        (&["*.md", "x.md"], "*.md", &["*.md"]),
        (&["a1", "a2", "a[12]"], "a[12]", &["a[12]"]),
    ];
    for (files, given, added) in table {
        let scratch = Scratch::new();
        let repo = scratch_repo(&scratch);
        let git = real_git(&scratch);
        for file in files {
            fs::write(repo.join(file), file).unwrap();
        }
        let out = git.run(Some(&repo), &["add"], &[os(given)]).unwrap();
        assert!(out.success(), "{given}: {}", out.stderr_lossy());
        let out = git.run(Some(&repo), &["ls-files", "-z"], &[]).unwrap();
        let mut listed: Vec<String> = out
            .stdout
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| String::from_utf8(n.to_vec()).unwrap())
            .collect();
        listed.sort();
        assert_eq!(listed, added, "{given} among {files:?}");
    }
}

/// In a child whose environment points git at other repositories, as a shell inside a hook or a
/// worktree does: the call is still about the folder it was given.
#[test]
fn scenario_git_variables_that_point_elsewhere() {
    let Some(root) = child_root() else { return };
    for name in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        assert!(std::env::var_os(name).is_some(), "{name} is set here");
    }
    let git = Git::for_test(&root, PROMPT);
    let repo = root.join("work");
    let mut seen = String::new();
    for (args, paths) in [
        (vec!["rev-parse", "--show-toplevel"], vec![]),
        (vec!["add"], vec!["f.txt"]),
        (vec!["ls-files"], vec![]),
    ] {
        let paths: Vec<&OsStr> = paths.into_iter().map(os).collect();
        let out = git.run(Some(&repo), &args, &paths).unwrap();
        assert!(out.success(), "{args:?}: {}", out.stderr_lossy());
        seen.push_str(&out.stdout_lossy());
    }
    fs::write(root.join("seen"), seen).unwrap();
}

#[test]
fn the_variables_that_point_git_at_another_repository_are_cleared_and_the_folder_given_is_used() {
    let scratch = Scratch::new();
    let repo = scratch_repo(&scratch);
    fs::write(repo.join("f.txt"), "one").unwrap();
    // What a parent that is itself inside a git hook or another work tree would hand down.
    let decoy = scratch.root.join("decoy-git-dir");
    let decoy_index = scratch.root.join("decoy-index");
    let decoy_tree = scratch.root.join("decoy-tree");
    fs::create_dir_all(&decoy).unwrap();
    fs::create_dir_all(&decoy_tree).unwrap();
    let out = run_in_child(
        "scenario_git_variables_that_point_elsewhere",
        &scratch,
        &[
            ("GIT_DIR", decoy.to_str().unwrap()),
            ("GIT_INDEX_FILE", decoy_index.to_str().unwrap()),
            ("GIT_WORK_TREE", decoy_tree.to_str().unwrap()),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = common::read(&scratch.root.join("seen"));
    let top = fs::canonicalize(&repo).unwrap();
    assert_eq!(
        seen,
        format!("{}\nf.txt\n", top.display()),
        "the folder given was used"
    );
    assert!(!decoy_index.exists(), "the decoy index was written");
    assert_eq!(fs::read_dir(&decoy).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&decoy_tree).unwrap().count(), 0);
}

/// Compared with what the installed git lists, so a name spelled wrong is found. Another version of
/// git may know one more or one less, so only the names every version has must be on both sides.
#[test]
fn the_cleared_variables_are_ones_git_lists_and_never_the_two_that_carry_settings() {
    let scratch = Scratch::new();
    let out = real_git(&scratch)
        .run(None, &["rev-parse", "--local-env-vars"], &[])
        .unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    let text = out.stdout_lossy();
    let listed: Vec<&str> = text.split_whitespace().collect();
    let ours = arbor_core::git::REPOSITORY_ENV_VARS;
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        assert!(listed.contains(&name), "git doesn't list {name}");
        assert!(ours.contains(&name), "{name} is not cleared");
    }
    for name in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
        assert!(!ours.contains(&name), "{name} carries a user's settings");
    }
    let unknown = ours.iter().filter(|name| !listed.contains(name)).count();
    assert!(
        unknown <= 2,
        "{unknown} of our names are not git's: {listed:?}"
    );
}

/// A server that answers every request with "401, ask for a password", so git would ask.
struct AskForPassword {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AskForPassword {
    fn start() -> AskForPassword {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        AskForPassword {
            port,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/repo.git", self.port)
    }
}

impl Drop for AskForPassword {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn real_git_that_needs_a_password_fails_at_once_instead_of_asking() {
    let scratch = Scratch::new();
    let server = AskForPassword::start();
    let git = real_git(&scratch);
    let start = Instant::now();
    let out = git.run(None, &["ls-remote"], &[os(&server.url())]).unwrap();
    assert!(start.elapsed() < PROMPT);
    assert!(!out.success());
    assert!(
        out.stderr_lossy().contains("terminal prompts disabled"),
        "{}",
        out.stderr_lossy()
    );
}

/// In a child whose `GIT_ASKPASS` is a program that never answers: the user's own setup is kept,
/// so git waits for it, and the deadline ends the call.
#[test]
fn scenario_an_askpass_that_never_answers() {
    let Some(root) = child_root() else { return };
    let server = AskForPassword::start();
    let millis: u64 = std::env::var("GIT_TEST_DEADLINE_MS")
        .expect("the parent says how long")
        .parse()
        .unwrap();
    let git = Git::for_test(&root, Duration::from_millis(millis));
    let start = Instant::now();
    let result = git.run(None, &["ls-remote"], &[os(&server.url())]);
    fs::write(
        root.join("result"),
        match &result {
            Ok(out) => format!("exited {:?}: {}", out.code, out.stderr_lossy()),
            Err(ApiError { message, .. }) => message.clone(),
        },
    )
    .unwrap();
    fs::write(
        root.join("took-ms"),
        start.elapsed().as_millis().to_string(),
    )
    .unwrap();
}

#[test]
fn a_user_askpass_that_waits_is_kept_and_the_deadline_ends_the_call() {
    let scratch = Scratch::new();
    let asker = sh(
        &scratch.root,
        "askpass",
        "echo asked >> \"$(dirname \"$0\")/asked\"\nsleep 30",
    );
    let asked = scratch.root.join("asked");
    // Git is only waiting for the program once it has started it, and how soon that is depends on
    // the machine: a deadline that passes first ends the call before the program was started.
    until_written(
        Duration::from_millis(1500),
        || asked.exists(),
        |deadline| {
            let _ = fs::remove_file(&asked);
            let millis = deadline.as_millis().to_string();
            let out = run_in_child(
                "scenario_an_askpass_that_never_answers",
                &scratch,
                &[
                    ("GIT_ASKPASS", asker.to_str().unwrap()),
                    ("GIT_TEST_DEADLINE_MS", &millis),
                ],
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        },
    );
    let result = common::read(&scratch.root.join("result"));
    assert!(
        result.starts_with("git took too long: git ls-remote -- http://127.0.0.1:"),
        "{result}"
    );
}

#[test]
fn real_git_that_needs_an_editor_a_hook_input_or_a_pager_never_waits_for_one() {
    let scratch = Scratch::new();
    let repo = scratch_repo(&scratch);
    let git = Git::for_test(&scratch.root, Duration::from_secs(20));
    // A pager that would hang, set where git reads it.
    let out = git
        .run(Some(&repo), &["config", "core.pager", "sleep 30"], &[])
        .unwrap();
    assert!(out.success());
    fs::write(repo.join("f.txt"), "one").unwrap();
    git.run(Some(&repo), &["add"], &[os("f.txt")]).unwrap();
    // A hook that reads the terminal and then its input: both are closed, so it moves on.
    let hook = repo.join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    sh(
        hook.parent().unwrap(),
        "pre-commit",
        "read answer < /dev/tty 2>/dev/null && echo tty > \"$(dirname \"$0\")/hook-tty\"\nread line && echo input > \"$(dirname \"$0\")/hook-input\"\nexit 0",
    );
    let start = Instant::now();
    let out = git
        .run(Some(&repo), &["commit", "--quiet", "-m", "one"], &[])
        .unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    assert!(!repo.join(".git/hooks/hook-tty").exists());
    assert!(!repo.join(".git/hooks/hook-input").exists());
    // A command that opens an editor (no message given) fails or ends; it never stays.
    git.run(Some(&repo), &["commit", "--allow-empty", "--quiet"], &[])
        .map(|out| assert!(!out.success(), "an editor ran with nobody there"))
        .unwrap_or_else(|e| assert!(e.message.starts_with("git took too long"), "{e}"));
    // The pager command is never started: output goes to a pipe.
    let log = git.run(Some(&repo), &["log", "--oneline"], &[]).unwrap();
    assert!(log.success());
    assert!(log.stdout_lossy().contains("one"));
    assert!(start.elapsed() < Duration::from_secs(40));
}

// --- git stopped in the middle of a write leaves no lock behind ----------------------------------
//
// Killed outright, `git add` can't remove `.git/index.lock`, and then every later call fails, the
// other app's and the user's own too. A stop of `git` (its deadline, a cancel, a quit) asks it to
// stop first, and kills the group only after that.

/// A repository with `files` small files in 100 folders, so that `add -A` takes a while.
fn busy_repo(scratch: &Scratch, files: usize) -> PathBuf {
    let repo = scratch_repo(scratch);
    for i in 0..files {
        let folder = repo.join(format!("d{}", i % 100));
        if i < 100 {
            fs::create_dir_all(&folder).unwrap();
        }
        fs::write(
            folder.join(format!("f{i}.md")),
            format!("note {i}\n").repeat(20),
        )
        .unwrap();
    }
    repo
}

/// How long a whole `add -A` of the repository takes, from a cold index. The index is removed
/// again, so each stop that follows starts from nothing.
fn time_full_add(git: &Git, repo: &Path) -> Duration {
    let begun = Instant::now();
    let out = git.run(Some(repo), &["add", "-A"], &[]).unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    let took = begun.elapsed();
    fs::remove_file(repo.join(".git/index")).unwrap();
    took
}

/// How long the machine takes to start `git` and see it end, when it does next to nothing.
fn time_start(git: &Git) -> Duration {
    let begun = Instant::now();
    assert!(git.run(None, &["--version"], &[]).unwrap().success());
    begun.elapsed()
}

/// Where in an `add -A` that takes `full` the stops are made.
fn stop_points(full: Duration) -> Vec<Duration> {
    [8u32, 4, 3, 2]
        .into_iter()
        .map(|part| (full / part).max(Duration::from_millis(5)))
        .collect()
}

/// After a stop: no lock is left, and the next call works.
fn assert_clean(git: &Git, repo: &Path, what: &str) {
    assert!(
        !repo.join(".git/index.lock").exists(),
        "{what}: .git/index.lock was left behind"
    );
    let out = git.run(Some(repo), &["add", "-A"], &[]).unwrap();
    assert!(
        out.success(),
        "{what}: the next call failed: {}",
        out.stderr_lossy()
    );
    fs::remove_file(repo.join(".git/index")).unwrap();
}

#[test]
fn real_git_stopped_in_the_middle_of_add_by_its_deadline_leaves_no_index_lock_and_the_next_call_works(
) {
    let scratch = Scratch::new();
    let repo = busy_repo(&scratch, 6000);
    let long = Git::for_test(&scratch.root, Duration::from_secs(120));
    // The first run reads every file from the disk; the time that matters is a warm one.
    time_full_add(&long, &repo);
    // A deadline counts from when `git` has started, so its start is no part of the time here.
    let full = time_full_add(&long, &repo).saturating_sub(time_start(&long));
    let mut stopped = 0;
    for at in stop_points(full) {
        let git = Git::for_test(&scratch.root, at);
        let what = format!("deadline {at:?} of {full:?}");
        match git.run(Some(&repo), &["add", "-A"], &[]) {
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::Io, "{what}");
                assert_eq!(error.message, "git took too long: git add -A", "{what}");
                stopped += 1;
            }
            Ok(out) => assert!(out.success(), "{what}"),
        }
        assert_clean(&long, &repo, &what);
    }
    assert!(
        stopped >= 1,
        "no stop caught `add -A` ({full:?}) while it ran"
    );
}

#[test]
fn real_git_stopped_in_the_middle_of_add_by_a_cancel_leaves_no_index_lock_and_the_next_call_works()
{
    let scratch = Scratch::new();
    let repo = busy_repo(&scratch, 6000);
    let long = Git::for_test(&scratch.root, Duration::from_secs(120));
    // The first run reads every file from the disk; the time that matters is a warm one.
    time_full_add(&long, &repo);
    let full = time_full_add(&long, &repo);
    let mut stopped = 0;
    for at in stop_points(full) {
        let token = arbor_core::process::CancelToken::new();
        let git = Git::for_test(&scratch.root, Duration::from_secs(120)).with_cancel(token.clone());
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(at);
            token.cancel();
        });
        let what = format!("cancel after {at:?} of {full:?}");
        match git.run(Some(&repo), &["add", "-A"], &[]) {
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::Cancelled, "{what}");
                assert_eq!(error.message, "git was cancelled: git add -A", "{what}");
                stopped += 1;
            }
            Ok(out) => assert!(out.success(), "{what}"),
        }
        canceller.join().unwrap();
        assert_clean(&long, &repo, &what);
    }
    assert!(
        stopped >= 1,
        "no cancel caught `add -A` ({full:?}) while it ran"
    );
}

/// A `git` that is cancelled before it starts is never started: it can't be stopped in the middle
/// of anything.
#[test]
fn a_git_whose_token_is_already_cancelled_is_never_started() {
    let scratch = Scratch::new();
    let starts = scratch.root.join("starts");
    let stand_in = sh(
        &scratch.root,
        "git-that-counts",
        &format!("echo started >> '{}'\nsleep 1", starts.display()),
    );
    let token = arbor_core::process::CancelToken::new();
    token.cancel();
    let git = Git::for_test(&scratch.root, PROMPT)
        .with_program(&stand_in)
        .with_cancel(token);
    for _ in 0..20 {
        let error = git.run(None, &["status"], &[]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.message, "git was cancelled: git status");
    }
    let started = fs::read_to_string(&starts).map_or(0, |text| text.lines().count());
    assert_eq!(started, 0, "git was started for a cancelled call");
}

// --- a quit: which `git` is let finish -----------------------------------------------------------

#[test]
fn only_a_git_that_changes_the_library_is_one_a_quit_lets_finish() {
    use arbor_core::git::changes_the_library;
    for changing in [
        "add",
        "am",
        "checkout",
        "cherry-pick",
        "commit",
        "fetch",
        "merge",
        "pull",
        "push",
        "rebase",
        "reset",
        "restore",
        "revert",
        "rm",
        "stash",
        "switch",
    ] {
        assert!(changes_the_library(&[changing, "-x"]), "{changing}");
    }
    for reading in [
        "config",
        "rev-parse",
        "status",
        "log",
        "diff",
        "show",
        "ls-files",
        "remote",
        "branch",
        "init",
        "",
    ] {
        assert!(!changes_the_library(&[reading]), "{reading}");
    }
    assert!(!changes_the_library(&[]));
}

#[test]
fn a_quit_ends_a_git_that_only_reads_and_lets_a_commit_run_and_refuses_the_next_one() {
    use arbor_core::process::Fleet;
    let scratch = Scratch::new();
    let program = sh(
        &scratch.root,
        "waiting-git",
        // `-C <repo> <subcommand> …`: writes the subcommand's own file and waits.
        "echo $$ > \"$(dirname \"$0\")/$3.pid\"\nsleep 120",
    );
    let fleet = Fleet::new();
    let _ends_children = common::standin::KillFleetOnDrop(fleet.clone());
    let git = Git::for_test(&scratch.root, Duration::from_secs(60))
        .with_program(&program)
        .with_fleet(fleet.clone());
    let repo = scratch.root.join("repo");
    let (commit, status) = (git.clone(), git.clone());
    let (commit_repo, status_repo) = (repo.clone(), repo.clone());
    let committing = std::thread::spawn(move || commit.run(Some(&commit_repo), &["commit"], &[]));
    let reading = std::thread::spawn(move || status.run(Some(&status_repo), &["status"], &[]));
    let pid_of = |name: &str| {
        let path = scratch.root.join(format!("{name}.pid"));
        let end = Instant::now() + Duration::from_secs(60);
        while Instant::now() < end {
            if let Some(pid) = pid_in(&path) {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{name} never started");
    };
    let (commit_pid, status_pid) = (pid_of("commit"), pid_of("status"));
    assert!(common::standin::is_own_child(commit_pid));
    assert!(common::standin::is_own_child(status_pid));
    assert_eq!(fleet.counts(), (2, 1));

    assert!(fleet.close(Duration::from_secs(5)));
    assert!(wait_until_dead(status_pid, Duration::from_secs(60)));
    assert!(!wait_until_dead(commit_pid, Duration::from_millis(100)));
    let _ = reading.join().unwrap();
    // No `git` of any kind starts after the close.
    let late = git.run(Some(&repo), &["commit"], &[]).unwrap_err();
    assert_eq!(late, ApiError::busy("Arbor is quitting."));

    fleet.kill_all();
    assert!(wait_until_dead(commit_pid, Duration::from_secs(60)));
    let _ = committing.join().unwrap();
}
