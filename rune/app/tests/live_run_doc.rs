//! Lines of `rune/LIVE-RUN.md`, taken out of the doc and run as they are written (bash 3.2 and zsh):
//! `$!` of a command under `"${LIVE[@]}"` is the process itself, a missing `claude` leaves nothing
//! that would run a command outside the scratch environment, and the teardown stops every PID the
//! run recorded, in zsh too, which doesn't split a string variable into words. The pre-check runs with
//! a fake `claude`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const DOC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../LIVE-RUN.md");

/// The `sh` blocks of the doc's section `number`, in order.
fn blocks(number: &str) -> Vec<String> {
    let doc = fs::read_to_string(DOC).unwrap();
    let section = doc
        .split("\n## ")
        .find(|s| s.starts_with(&format!("{number}. ")))
        .unwrap_or_else(|| panic!("section {number}"));
    section
        .split("```sh\n")
        .skip(1)
        .map(|block| block.split("\n```").next().unwrap().to_string())
        .collect()
}

/// The first `sh` block of the doc's section 2.
fn section_two() -> String {
    blocks("2").remove(0)
}

/// The lines of the doc's section `number` blocks that start with `start`, as the doc writes them.
fn doc_lines(number: &str, start: &str) -> Vec<String> {
    let lines: Vec<String> = blocks(number)
        .iter()
        .flat_map(|block| block.lines().map(str::to_string).collect::<Vec<_>>())
        .filter(|line| line.starts_with(start))
        .collect();
    assert!(
        !lines.is_empty(),
        "section {number} has no line starting {start}"
    );
    lines
}

struct Scratch(PathBuf);

/// Tests run on threads of one process, so the folder name needs more than the process id: every
/// call gets a folder of its own, and none can delete another's files.
static CALLS: AtomicUsize = AtomicUsize::new(0);

impl Scratch {
    fn new(label: &str) -> Scratch {
        let call = CALLS.fetch_add(1, Ordering::SeqCst);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("livedoc-{label}-{}-{call}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs section 2 and then `after` in `shell`, with `claude` on PATH or not.
fn run(shell: &str, with_claude: bool, after: &str) -> Output {
    let scratch = Scratch::new(shell.rsplit('/').next().unwrap());
    let bin = scratch.0.join("bin");
    let mut path = "/usr/bin:/bin".to_string();
    if with_claude {
        fs::write(bin.join("claude"), "#!/bin/sh\n").unwrap();
        Command::new("/bin/chmod")
            .arg("755")
            .arg(bin.join("claude"))
            .status()
            .unwrap();
        path = format!("{}:{path}", bin.display());
    } else {
        // A machine can have a `claude` in /usr/bin, so only the tools the section uses are there.
        for tool in ["dirname", "env", "id"] {
            symlink(Path::new("/usr/bin").join(tool), bin.join(tool)).unwrap();
        }
        path = bin.display().to_string();
    }
    let script = format!(
        "LIVE_HOME={home}\nGIT_CONFIG_GLOBAL={home}/gitconfig\n{}\n{after}\n",
        section_two(),
        home = scratch.0.display()
    );
    let mut command = Command::new(shell);
    if shell.ends_with("zsh") {
        command.arg("-f");
    }
    command
        .arg("-c")
        .arg(script)
        .env_clear()
        .env("PATH", path)
        .env("HOME", &scratch.0)
        .output()
        .unwrap()
}

fn shells() -> Vec<&'static str> {
    ["/bin/bash", "/bin/zsh"]
        .into_iter()
        .filter(|s| Path::new(s).exists())
        .collect()
}

#[test]
fn bang_of_a_command_under_live_is_the_process_itself() {
    for shell in shells() {
        let out = run(
            shell,
            true,
            r#""${LIVE[@]}" /bin/sleep 20 &
pid=$!
# `env` hands over to the command a moment after the fork
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  cmd=$(ps -p $pid -o command=)
  [ "$cmd" = "/bin/sleep 20" ] && break
  sleep 0.1
done
echo "cmd=$cmd"
kill $pid"#,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "cmd=/bin/sleep 20",
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_missing_claude_stops_the_section_and_leaves_nothing_to_run_outside_the_scratch_environment() {
    for shell in shells() {
        let out = run(shell, false, r#"echo "reached: ${LIVE[*]}""#);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{shell}: it went on");
        assert!(
            stderr.contains("claude is not installed"),
            "{shell}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{shell}: {:?}", out.stdout);
    }
}

/// The pre-check is the one command that uses the normal `HOME`. It must run `claude` alone, in an
/// empty folder, without the variables of the session it is started from.
#[test]
fn the_pre_check_uses_the_normal_home_and_nothing_else_of_the_session() {
    for shell in shells() {
        let scratch = Scratch::new("precheck");
        let bin = scratch.0.join("bin");
        fs::write(
            bin.join("claude"),
            "#!/bin/sh\n{ echo \"args=$*\"; echo \"files=$(ls -A)\"; IFS= read -r line; echo \"stdin=$line\"; env; } > \"$HOME/seen\"\necho '{\"is_error\":false,\"result\":\"ok\"}'\n",
        )
        .unwrap();
        Command::new("/bin/chmod")
            .arg("755")
            .arg(bin.join("claude"))
            .status()
            .unwrap();
        let mut command = Command::new(shell);
        if shell.ends_with("zsh") {
            command.arg("-f");
        }
        // The shell's own stdin is a pipe with a marker in it, closed after the marker, so a `claude`
        // that reads stdin gets the marker and then the end of the file: it can't hang the test.
        let mut child = command
            .arg("-c")
            .arg(blocks("4").remove(0))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &scratch.0)
            .env("SCRATCH", &scratch.0)
            .env("CLAUDE_DIR", &bin)
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_SESSION", "leak")
            .env("ANTHROPIC_API_KEY", "leak")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(b"MARKER-FROM-THE-SESSION\n");
        }
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            r#""is_error":false"#,
            "{shell}: {stderr}"
        );
        let seen = fs::read_to_string(scratch.0.join("seen")).unwrap();
        let has = |line: &str| seen.lines().any(|l| l == line);
        assert!(has("args=-p ok --output-format json"), "{shell}: {seen}");
        assert!(has("files="), "{shell}: not an empty folder: {seen}");
        assert!(
            has("stdin=") && !seen.contains("MARKER-FROM-THE-SESSION"),
            "{shell}: claude read the session's stdin: {seen}"
        );
        assert!(
            has(&format!("HOME={}", scratch.0.display())),
            "{shell}: {seen}"
        );
        assert!(
            !seen.contains("CLAUDECODE") && !seen.contains("leak"),
            "{shell}: {seen}"
        );
    }
}

/// Stops the processes a teardown test started, whatever the test did. It owns the scratch folder,
/// so the file with their PIDs is still there when it runs.
struct Sleepers(Scratch);

impl Sleepers {
    fn pidfile(&self) -> PathBuf {
        self.0 .0.join("pids")
    }
}

impl Drop for Sleepers {
    fn drop(&mut self) {
        for pid in recorded(&self.pidfile()) {
            let _ = Command::new("/bin/kill")
                .args(["-9", &pid])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// The PIDs the script wrote to `file`, one per line.
fn recorded(file: &Path) -> Vec<String> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn is_running(pid: &str) -> bool {
    Command::new("/bin/kill")
        .arg("-0")
        .arg(pid)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Runs the doc's lines for recording a PID and for the teardown in `shell` with `count` processes,
/// with `set -u` when `strict`. Returns what the teardown printed, the PIDs it was asked to stop and
/// the guard that kills whatever the teardown left running once the caller has looked.
fn teardown(shell: &str, count: usize, strict: bool) -> (Output, Vec<String>, Sleepers) {
    let sleepers = Sleepers(Scratch::new("teardown"));
    let pidfile = sleepers.pidfile();
    let init = doc_lines("1", "APP_PIDS=").remove(0);
    let record = doc_lines("5", "APP_PIDS").remove(0);
    // the teardown block, without the line that lists every `arbor-rune` on the machine
    let stop: Vec<String> = blocks("6")
        .remove(0)
        .lines()
        .filter(|line| !line.contains("pgrep"))
        .map(str::to_string)
        .collect();
    let mut script = String::new();
    if strict {
        script.push_str("set -u\n");
    }
    script.push_str(&init);
    script.push('\n');
    for _ in 0..count {
        script.push_str(&format!(
            "/bin/sleep 60 </dev/null >/dev/null 2>&1 &\n{record}\necho \"$!\" >> '{}'\n",
            pidfile.display()
        ));
    }
    script.push_str(&stop.join("\n"));
    script.push('\n');
    let mut command = Command::new(shell);
    if shell.ends_with("zsh") {
        command.arg("-f");
    }
    let out = command
        .arg("-c")
        .arg(script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &sleepers.0 .0)
        .output()
        .unwrap();
    (out, recorded(&pidfile), sleepers)
}

/// A stopped process may stay listed for a moment until its parent is told.
fn is_gone(pid: &str) -> bool {
    (0..50).any(|_| {
        let gone = !is_running(pid);
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        gone
    })
}

#[test]
fn the_teardown_stops_every_recorded_pid_in_bash_and_zsh() {
    for shell in shells() {
        for strict in [false, true] {
            for count in [0, 2] {
                let (out, pids, _guard) = teardown(shell, count, strict);
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let what = format!("{shell}, set -u {strict}, {count} processes: {stdout}{stderr}");
                assert_eq!(pids.len(), count, "{what}");
                assert!(!stdout.contains("still running"), "{what}");
                // a shell tells of a stopped job ("Terminated"); anything else is an error in the doc's lines
                assert!(
                    stderr.lines().all(|line| line.contains("Terminated")),
                    "{what}"
                );
                assert_eq!(stdout.trim(), "", "{what}");
                for pid in &pids {
                    assert!(is_gone(pid), "{what}: {pid} survived the teardown");
                }
            }
        }
    }
}

#[test]
fn two_scratch_folders_with_one_label_do_not_share_files() {
    let first = Scratch::new("bash");
    fs::write(first.0.join("bin/claude"), "first").unwrap();
    let second = Scratch::new("bash");
    assert_ne!(first.0, second.0);
    assert_eq!(
        fs::read_to_string(first.0.join("bin/claude")).unwrap(),
        "first",
        "making the second folder emptied the first"
    );
}

#[test]
fn the_guard_stops_sleepers_that_a_broken_teardown_left_running() {
    let guard = Sleepers(Scratch::new("guard"));
    let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    fs::write(guard.pidfile(), format!("{}\n", child.id())).unwrap();
    drop(guard);
    let left = child.try_wait().unwrap().is_none() && {
        std::thread::sleep(std::time::Duration::from_secs(1));
        child.try_wait().unwrap().is_none()
    };
    let _ = child.kill();
    let _ = child.wait();
    assert!(!left, "the sleeper outlived its guard");
}
