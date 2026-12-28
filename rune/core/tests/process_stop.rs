//! How a call is stopped: a cancel is honoured at every moment, a call whose token is already
//! cancelled starts nothing, a child given the gentle stop is asked before it is killed, and no
//! descriptor of ours reaches a child.

mod common;

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use arbor_core::process::{run, CancelToken, Command, End, RunOptions};
use common::standin::{is_reaped, pid_exists, pid_in, python, sh, wait_until_dead, Starts};
use common::Scratch;

/// A generous bound for calls that must not wait for their child's own long sleep.
const PROMPT: Duration = Duration::from_secs(10);

/// How long a call may go on after its token was cancelled: a quit must be back within two
/// seconds, and a call looks at its token every few milliseconds.
const BACK_AT_ONCE: Duration = Duration::from_secs(1);

/// How long a call that must end at once may take before its test gives up on it.
const GIVE_UP: Duration = Duration::from_secs(40);

/// Runs `f` on a thread and waits for it, so a call that never ends fails its test instead of
/// hanging it.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(GIVE_UP)
        .unwrap_or_else(|_| panic!("{what}: the call was still running after {GIVE_UP:?}"))
}

/// Waits, up to `GIVE_UP`, until `path` exists.
fn wait_for_file(path: &Path) {
    let begun = Instant::now();
    while !path.exists() {
        assert!(
            begun.elapsed() < GIVE_UP,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A stand-in that writes down each time it is started.
fn recorder(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let starts = dir.join("starts");
    let script = sh(
        dir,
        "recorder.sh",
        &format!("echo started >> '{}'\nsleep 5", starts.display()),
    );
    (script, starts)
}

fn started(starts: &Path) -> usize {
    fs::read_to_string(starts).map_or(0, |text| text.lines().count())
}

// --- a call whose token is already cancelled starts nothing --------------------------------------

#[test]
fn a_call_whose_token_is_already_cancelled_starts_no_child_and_ends_as_cancelled() {
    let scratch = Scratch::new();
    let (script, starts) = recorder(&scratch.root);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let idle = CancelToken::new();
    // Each way a call is made: with and without a deadline, a line callback, and a second token
    // that is not cancelled.
    for round in 0..20 {
        let mut lines = 0usize;
        let mut on_line = |_: &[u8]| lines += 1;
        let options = match round % 4 {
            0 => RunOptions::new().cancel(&cancelled),
            1 => RunOptions::new().deadline(PROMPT).cancel(&cancelled),
            2 => RunOptions::new().cancel(&idle).cancel(&cancelled),
            _ => RunOptions::new().cancel(&cancelled).on_line(&mut on_line),
        };
        let begun = Instant::now();
        let finished = run(Command::new(&script), options).unwrap();
        assert_eq!(finished.end, End::Cancelled, "round {round}");
        assert!(
            finished.stdout.is_empty() && finished.stderr.is_empty(),
            "round {round}"
        );
        assert!(begun.elapsed() < PROMPT, "round {round}");
        assert_eq!(lines, 0, "round {round}");
    }
    // The stand-in writes its line as the first thing it does; a child that was started and killed
    // a moment later has written it by now, or is waited for and gone.
    assert_eq!(started(&starts), 0, "a child was started");
}

// --- a cancel is honoured at every moment --------------------------------------------------------

/// The child wrote 60 KB of two-byte lines and ended; they wait in the pipe, and the callback takes
/// 200 microseconds for each. A cancel that comes after the child's end, between those lines, ends
/// the call as cancelled at once, and the lines that were left are not passed.
#[test]
fn a_cancel_between_the_lines_an_ended_child_left_ends_the_call_as_cancelled_at_once() {
    let scratch = Scratch::new();
    let done = scratch.root.join("done");
    let script = sh(
        &scratch.root,
        "writes-then-ends.sh",
        &format!(
            "echo first\nsleep 0.3\nawk 'BEGIN {{ for (i = 0; i < 30000; i++) print \"a\" }}'\n: > '{}'\nexit 0",
            done.display()
        ),
    );
    let token = CancelToken::new();
    let cancelled_at = std::sync::Arc::new(std::sync::Mutex::new(None));
    let watcher = {
        let (token, done, at) = (token.clone(), done.clone(), cancelled_at.clone());
        std::thread::spawn(move || {
            wait_for_file(&done);
            // The child has ended; its lines are being passed.
            std::thread::sleep(Duration::from_millis(150));
            token.cancel();
            *at.lock().unwrap() = Some(Instant::now());
        })
    };
    let (finished, lines, back) = within("a cancel between the lines", {
        let (token, done) = (token.clone(), done.clone());
        move || {
            let mut lines = 0usize;
            let mut on_line = |_: &[u8]| {
                lines += 1;
                if lines == 1 {
                    // The first line is passed while the child still runs; the child's end comes
                    // while this callback waits for it.
                    wait_for_file(&done);
                    std::thread::sleep(Duration::from_millis(50));
                } else {
                    std::thread::sleep(Duration::from_micros(200));
                }
            };
            let finished = run(
                Command::new(script),
                RunOptions::new().cancel(&token).on_line(&mut on_line),
            )
            .unwrap();
            (finished, lines, Instant::now())
        }
    });
    watcher.join().unwrap();
    let at = cancelled_at.lock().unwrap().expect("the cancel was made");
    assert_eq!(finished.end, End::Cancelled, "{lines} lines were passed");
    assert!(
        back.saturating_duration_since(at) < BACK_AT_ONCE,
        "back {:?} after the cancel, {lines} lines passed",
        back.saturating_duration_since(at)
    );
    assert!(lines < 30001, "every line was passed");
    assert!(is_reaped(finished.pid.unwrap()));
}

/// The child ended and a process it left behind holds the pipe open without a word: the call is in
/// its drain grace. A cancel then ends it as cancelled at once instead of after the grace, and no
/// signal is sent to the group (the leader was waited for, so its number is no longer ours): what
/// the child left behind is still running afterwards.
#[test]
fn a_cancel_during_the_drain_grace_ends_the_call_as_cancelled_at_once_and_signals_nothing() {
    let scratch = Scratch::new();
    let script = sh(
        &scratch.root,
        "leaves-a-straggler.sh",
        "echo done\nsleep 30 &\necho $! > straggler-pid\nexit 0",
    );
    let token = CancelToken::new();
    let canceller = {
        let (token, written) = (token.clone(), scratch.root.join("straggler-pid"));
        std::thread::spawn(move || {
            // The child writes the straggler's id as its last act before it ends, so the call is
            // in its grace shortly after this file is there.
            wait_for_file(&written);
            std::thread::sleep(Duration::from_millis(300));
            token.cancel();
        })
    };
    let (finished, took) = within("a cancel during the grace", {
        let (root, token) = (scratch.root.clone(), token.clone());
        move || {
            let begun = Instant::now();
            let finished = run(
                Command::new(script).current_dir(&root),
                RunOptions::new()
                    .drain_grace(Duration::from_secs(20))
                    .cancel(&token),
            )
            .unwrap();
            (finished, begun.elapsed())
        }
    });
    canceller.join().unwrap();
    assert_eq!(finished.end, End::Cancelled);
    assert_eq!(finished.stdout, b"done\n", "what the child wrote is kept");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let straggler = pid_in(&scratch.root.join("straggler-pid")).expect("the straggler started");
    assert!(
        pid_exists(straggler) && !wait_until_dead(straggler, Duration::from_millis(300)),
        "the straggler was signalled after its group's leader was waited for"
    );
    // The test started this process through the spawner, so the test ends it.
    // SAFETY: the process was started by this test, and its id was just read from its own file.
    unsafe { libc::kill(straggler as libc::pid_t, libc::SIGKILL) };
    assert!(wait_until_dead(straggler, Duration::from_secs(10)));
}

// --- the gentle stop -----------------------------------------------------------------------------

/// How long the gentle stop gives the leader to end after the first signal.
const GENTLE_GRACE: Duration = Duration::from_millis(500);

/// A leader that leaves `terms` when it is asked to stop, ends by itself and leaves `exits` as it
/// does (a leader that is killed leaves neither), and a child that ignores the request. It
/// writes its child's id to `child-pid` and says `ready`. It is a Python program, not a shell
/// script: a shell runs the trap of a signal only after the command it is running has ended (a
/// loop of `sleep`s starts one program each time round, which a busy machine delays past the
/// grace) or, in `wait`, can miss a signal that arrives as it begins to wait, and the stop of
/// this test arrives the moment `ready` is read. Python runs its handler as soon as it is
/// scheduled and looks for a signal every few milliseconds.
const OBEYS_CHILD_IGNORES: &str = r#"
import os, signal, subprocess, sys, time
here = os.path.dirname(os.path.abspath(sys.argv[0]))
def mark(name, text):
    with open(os.path.join(here, name), "a") as f:
        f.write(text + "\n")
def asked(*_):
    mark("terms", "term")
    mark("exits", "exited")
    os._exit(0)
signal.signal(signal.SIGTERM, asked)
child = subprocess.Popen(
    ["sleep", "30"], preexec_fn=lambda: signal.signal(signal.SIGTERM, signal.SIG_IGN)
)
with open(os.path.join(here, "child-pid"), "w") as f:
    f.write(str(child.pid) + "\n")
print("ready", flush=True)
while True:
    time.sleep(0.005)
"#;

/// A leader and a child that both ignore the request to stop.
const IGNORES_ALL: &str = r#"here="$(dirname "$0")"
trap '' TERM
sleep 30 &
echo $! > "$here/child-pid"
echo ready
while :; do sleep 0.05; done"#;

/// How many times the leader left its `exits` mark: it ended by itself.
fn exits(root: &Path) -> usize {
    fs::read_to_string(root.join("exits")).map_or(0, |text| text.lines().count())
}

/// How many times a stop is tried when what is claimed is that it did not wait for the grace. A
/// stop that waits for the grace takes the grace every time, and a busy machine only ever adds to
/// a time, so the least of the tries is the one that shows whether it waited.
const TRIES: usize = 3;

fn terms(root: &Path) -> usize {
    fs::read_to_string(root.join("terms")).map_or(0, |text| text.lines().count())
}

/// What [`stop_with`] saw.
struct Stopped {
    end: End,
    /// How long the call took past the moment it was to stop: at least this long...
    at_least: Duration,
    /// ...and at most this long. A deadline counts from the child's start, which the test sees a
    /// moment late and which ends some time after the call began, so neither is the time itself.
    at_most: Duration,
    /// The id of the child the stand-in left.
    child: Option<u32>,
}

/// How far below the grace a stop that did not wait for it must be: more than [`Starts`] is late.
const MARGIN: Duration = Duration::from_millis(50);

/// A stand-in is started and ended by a deadline of `deadline`, or by a cancel once it says
/// `ready`.
fn stop_with(
    root: &Path,
    script: &Path,
    gentle: bool,
    by_cancel: bool,
    deadline: Duration,
) -> Stopped {
    let _ = fs::remove_file(root.join("child-pid"));
    let _ = fs::remove_file(root.join("terms"));
    let _ = fs::remove_file(root.join("exits"));
    let token = CancelToken::new();
    let cancelled_at = std::cell::Cell::new(None);
    let mut on_line = |line: &[u8]| {
        if by_cancel && line == b"ready" {
            cancelled_at.set(Some(Instant::now()));
            token.cancel();
        }
    };
    let starts = Starts::new();
    let mut options = RunOptions::new().on_line(&mut on_line);
    options = if by_cancel {
        options.cancel(&token)
    } else {
        options.deadline(deadline)
    };
    if gentle {
        options = options.stop_gently();
    }
    let begun = Instant::now();
    let command = Command::new(script)
        .current_dir(root)
        .in_fleet(starts.fleet(), false);
    let finished = run(command, options).unwrap();
    let back = Instant::now();
    let (at_least, at_most) = match cancelled_at.get() {
        Some(at) => (back - at, back - at),
        None => {
            let started = finished.pid.and_then(|pid| starts.of(pid)).unwrap_or(begun);
            (
                (back - started).saturating_sub(deadline),
                (back - begun).saturating_sub(deadline),
            )
        }
    };
    Stopped {
        end: finished.end,
        at_least,
        at_most,
        child: pid_in(&root.join("child-pid")),
    }
}

#[test]
fn a_gentle_stop_asks_the_group_first_and_a_leader_that_obeys_ends_at_once_and_its_child_is_killed_all_the_same(
) {
    for by_cancel in [false, true] {
        let what = if by_cancel { "a cancel" } else { "a deadline" };
        let mut least = Duration::MAX;
        for _ in 0..TRIES {
            let scratch = Scratch::new();
            let script = python(&scratch.root, "obeys.py", OBEYS_CHILD_IGNORES);
            let stopped = common::standin::until_written(
                Duration::from_millis(800),
                || pid_in(&scratch.root.join("child-pid")).is_some(),
                |deadline| stop_with(&scratch.root, &script, true, by_cancel, deadline),
            );
            assert_eq!(
                stopped.end,
                if by_cancel {
                    End::Cancelled
                } else {
                    End::Deadline
                },
                "{what}"
            );
            // In order: the leader was asked to stop, and it ended by its own exit; it was not
            // killed, so nothing was waited out for it.
            assert_eq!(
                terms(&scratch.root),
                1,
                "{what}: the leader was asked to stop"
            );
            assert_eq!(
                exits(&scratch.root),
                1,
                "{what}: the leader that was asked did not end by itself"
            );
            let child = stopped.child.expect("the child started");
            assert!(
                wait_until_dead(child, Duration::from_secs(10)),
                "{what}: the child that ignored the request is still running"
            );
            least = least.min(stopped.at_least);
        }
        // The leader ended at once, so nothing waited out the grace.
        assert!(
            least < GENTLE_GRACE - MARGIN,
            "{what}: {least:?} past the stop"
        );
    }
}

#[test]
fn a_gentle_stop_kills_a_group_that_ignores_the_request_within_about_the_grace_and_leaves_no_child()
{
    for by_cancel in [false, true] {
        let scratch = Scratch::new();
        let script = sh(&scratch.root, "ignores.sh", IGNORES_ALL);
        let stopped = common::standin::until_written(
            Duration::from_millis(800),
            || pid_in(&scratch.root.join("child-pid")).is_some(),
            |deadline| stop_with(&scratch.root, &script, true, by_cancel, deadline),
        );
        let what = if by_cancel { "a cancel" } else { "a deadline" };
        assert_eq!(
            stopped.end,
            if by_cancel {
                End::Cancelled
            } else {
                End::Deadline
            },
            "{what}"
        );
        assert!(
            stopped.at_most >= GENTLE_GRACE - MARGIN,
            "{what}: killed after {:?}, before the grace ran out",
            stopped.at_most
        );
        assert!(
            stopped.at_least < GENTLE_GRACE + Duration::from_secs(2),
            "{what}: {:?} past the stop",
            stopped.at_least
        );
        let child = stopped.child.expect("the child started");
        assert!(
            wait_until_dead(child, Duration::from_secs(10)),
            "{what}: the child is still running"
        );
    }
}

#[test]
fn every_other_stop_is_still_a_kill_at_once_and_the_leader_is_never_asked() {
    for by_cancel in [false, true] {
        let what = if by_cancel { "a cancel" } else { "a deadline" };
        let mut least = Duration::MAX;
        for _ in 0..TRIES {
            let scratch = Scratch::new();
            let script = sh(&scratch.root, "ignores.sh", IGNORES_ALL);
            let stopped = common::standin::until_written(
                Duration::from_millis(800),
                || pid_in(&scratch.root.join("child-pid")).is_some(),
                |deadline| stop_with(&scratch.root, &script, false, by_cancel, deadline),
            );
            assert_eq!(
                stopped.end,
                if by_cancel {
                    End::Cancelled
                } else {
                    End::Deadline
                },
                "{what}"
            );
            // The leader is never asked: the group is killed outright.
            assert_eq!(terms(&scratch.root), 0, "{what}");
            let child = stopped.child.expect("the child started");
            assert!(wait_until_dead(child, Duration::from_secs(10)), "{what}");
            assert!(!pid_exists(child) || wait_until_dead(child, Duration::from_secs(1)));
            least = least.min(stopped.at_least);
        }
        // And nothing is waited for before the kill: a stop that asked first would have taken
        // the grace in every try.
        assert!(
            least < GENTLE_GRACE - MARGIN,
            "{what}: {least:?} past the stop"
        );
    }
}

// --- no descriptor of ours reaches a child -------------------------------------------------------
//
// On macOS the standard library makes a pipe and then marks it close-on-exec, in two steps, and a
// socket the same: a process another thread forks in between keeps it open for as long as it
// lives, so a port stays bound or a connection stays open after the app has closed it. A child
// starts with the descriptors 0, 1 and 2 and no others.

/// The descriptor numbers a child that lists `/dev/fd` found open, which are its own standard ones,
/// the one `ls` reads the folder with, and whatever it inherited.
fn fds_of_a_child() -> Vec<i32> {
    let finished = run(
        Command::new("/bin/ls").arg("/dev/fd"),
        RunOptions::new().deadline(PROMPT),
    )
    .unwrap();
    assert!(matches!(finished.end, End::Exited(s) if s.success()));
    String::from_utf8_lossy(&finished.stdout)
        .lines()
        .map(|n| n.trim().parse().unwrap())
        .collect()
}

/// Puts a copy of `fd` at a number of 100 or more, without the close-on-exec flag: a descriptor
/// that is inheritable on purpose.
fn inheritable_copy(fd: std::os::fd::RawFd) -> std::os::fd::OwnedFd {
    use std::os::fd::FromRawFd;
    // SAFETY: `fcntl` with these commands duplicates an open descriptor and touches no memory.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD, 100) };
    assert!(copy >= 100, "{}", std::io::Error::last_os_error());
    // SAFETY: `copy` is a new open descriptor that nothing else owns.
    let copy = unsafe { std::os::fd::OwnedFd::from_raw_fd(copy) };
    // SAFETY: as above, a read of the flags.
    let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&copy), libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, 0, "the copy is inheritable");
    copy
}

#[test]
fn a_child_has_no_descriptor_above_two_though_the_app_holds_inheritable_ones() {
    use std::os::fd::AsRawFd;
    let baseline = fds_of_a_child();
    assert!(baseline.iter().all(|fd| *fd < 100), "{baseline:?}");
    let (reader, writer) = std::io::pipe().unwrap();
    let (socket, _other_end) = UnixStream::pair().unwrap();
    let file = fs::File::open("/dev/null").unwrap();
    let held = [
        inheritable_copy(reader.as_raw_fd()),
        inheritable_copy(writer.as_raw_fd()),
        inheritable_copy(socket.as_raw_fd()),
        inheritable_copy(file.as_raw_fd()),
    ];
    let numbers: Vec<i32> = held.iter().map(|fd| fd.as_raw_fd()).collect();
    let seen = fds_of_a_child();
    for number in &numbers {
        assert!(
            !seen.contains(number),
            "the child inherited {number}: {seen:?}"
        );
    }
    assert_eq!(
        seen, baseline,
        "what the child holds is what it always holds"
    );
    drop(held);
}

/// A program that does not exist still fails as a start error with the system's text, as before the
/// descriptors were marked: the standard library's own pipe that reports a failed start is kept.
#[test]
fn a_program_that_does_not_exist_still_fails_as_a_start_error() {
    let error = match Command::new("/nonexistent-folder/no-such-program").start() {
        Err(error) => error,
        Ok(_) => panic!("a program that is not there was started"),
    };
    match error {
        arbor_core::process::SpawnError::Start(e) => {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        }
        other => panic!("not a start error: {other:?}"),
    }
}

/// Threads that make pipes and socket pairs all the time, beside many starts: no child gets one of
/// them. The race shows once in some tens of starts, so this one runs for a few seconds. Socket
/// pairs and not network sockets, which a host with many connections waiting to close refuses.
#[test]
fn children_started_beside_threads_that_make_pipes_and_sockets_get_none_of_them() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let baseline = fds_of_a_child();
    let stop = Arc::new(AtomicBool::new(false));
    let churners: Vec<_> = (0..4)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut made = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // The machine may be short of buffers for a moment (a busy host, many sockets
                    // waiting to close): what is tested is the children, so a refused pipe or
                    // socket pair is only skipped, never a failure.
                    let (Ok(pipe), Ok(pair)) = (std::io::pipe(), UnixStream::pair()) else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    drop((pipe, pair));
                    made += 1;
                }
                made
            })
        })
        .collect();
    let begun = Instant::now();
    let mut runs = 0usize;
    let mut leaked = Vec::new();
    while begun.elapsed() < Duration::from_secs(4) && runs < 600 {
        let seen = fds_of_a_child();
        if seen != baseline {
            leaked.push(seen);
        }
        runs += 1;
    }
    stop.store(true, Ordering::Relaxed);
    let made: u64 = churners.into_iter().map(|c| c.join().unwrap()).sum();
    assert!(made > 0 && runs > 0);
    assert!(
        leaked.is_empty(),
        "{} of {runs} children inherited descriptors (baseline {baseline:?}): {leaked:?}",
        leaked.len()
    );
}
