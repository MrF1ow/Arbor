//! The children a quit ends: entered when they start, so a quit that can't wait for the threads
//! that drive them signals them itself.
//!
//! Every child here is a stand-in `sh` script made by the test, started through `Command::in_fleet`.
//! A test signals nothing by a process id it read: the only signals are the fleet's own, to the
//! groups of children it started, and a process id read from a file is checked to be the test's
//! own child (or a member of its group) before the test takes it for one.

mod common;
mod core_support;

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arbor_core::process::Command;
use arbor_core::process::{run, End, Finished, Fleet, Group, RunOptions, SpawnError, StartStage};
use common::standin::{is_in_group, is_own_child, pid_in, sh, wait_until_dead};
use common::Scratch;

const WAIT: Duration = Duration::from_secs(60);

/// Writes its own id, makes a child of its own that sleeps and writes that id, and waits.
const LONG: &str = r#"
echo ran > "$1/$2.ran"
echo $$ > "$1/$2.pid"
sleep 120 &
echo $! > "$1/$2.child"
wait
"#;

struct Stage {
    scratch: Scratch,
    fleet: Fleet,
    program: PathBuf,
}

impl Stage {
    fn new() -> Stage {
        let scratch = Scratch::new();
        let program = sh(&scratch.dir.path().join("bin"), "long", LONG);
        Stage {
            scratch,
            fleet: Fleet::new(),
            program,
        }
    }

    fn dir(&self) -> &Path {
        self.scratch.dir.path()
    }

    fn command(&self, name: &str, spared: bool) -> Command {
        Command::new(&self.program)
            .arg(self.dir())
            .arg(name)
            .in_fleet(&self.fleet, spared)
    }

    /// Starts the child `name` on a thread of its own; the thread returns when the child ends.
    fn start(&self, name: &str, spared: bool) -> JoinHandle<Result<Finished, SpawnError>> {
        let command = self.command(name, spared);
        std::thread::spawn(move || {
            run(command, RunOptions::new().deadline(Duration::from_secs(30)))
        })
    }

    /// The ids of the child `name` and of the child it made, once both are known to be the
    /// test's: the first a child of this process, the second in the first's group.
    fn pids(&self, name: &str) -> (u32, u32) {
        let (pid_file, child_file) = (
            self.dir().join(format!("{name}.pid")),
            self.dir().join(format!("{name}.child")),
        );
        assert!(core_support::until(WAIT, || pid_in(&pid_file).is_some()
            && pid_in(&child_file).is_some()));
        let (pid, child) = (pid_in(&pid_file).unwrap(), pid_in(&child_file).unwrap());
        assert!(is_own_child(pid), "{pid} is not a child of this test");
        assert!(
            is_in_group(child, pid),
            "{child} is not in the group of {pid}"
        );
        (pid, child)
    }

    fn ran(&self, name: &str) -> bool {
        self.dir().join(format!("{name}.ran")).exists()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Nothing a test started outlives it.
        self.fleet.kill_all();
    }
}

fn killed(end: &Finished) -> bool {
    matches!(&end.end, End::Exited(status) if status.signal() == Some(9))
}

// --- what a close does --------------------------------------------------------------------------

#[test]
fn a_closed_fleet_refuses_every_start_and_makes_no_child() {
    let stage = Stage::new();
    assert!(stage.fleet.close(Duration::from_secs(1)));
    assert!(stage.fleet.is_closed());
    for spared in [false, true] {
        let refused = run(stage.command("late", spared), RunOptions::new());
        assert!(
            matches!(refused, Err(SpawnError::Quitting)),
            "spared {spared}"
        );
    }
    assert!(!stage.ran("late"));
    assert_eq!(stage.fleet.counts(), (0, 0));
}

#[test]
fn a_close_kills_the_children_that_are_not_spared_with_their_own_and_leaves_the_spared() {
    let stage = Stage::new();
    let plain = stage.start("plain", false);
    let spared = stage.start("spared", true);
    let (plain_pid, plain_child) = stage.pids("plain");
    let (spared_pid, spared_child) = stage.pids("spared");
    assert!(core_support::until(WAIT, || stage.fleet.counts() == (2, 1)));
    let mut groups = stage.fleet.groups();
    groups.sort();
    let mut expected = vec![plain_pid, spared_pid];
    expected.sort();
    assert_eq!(groups, expected);

    assert!(stage.fleet.close(Duration::from_secs(5)));
    assert!(killed(&plain.join().unwrap().unwrap()));
    assert!(wait_until_dead(plain_pid, WAIT));
    assert!(wait_until_dead(plain_child, WAIT), "its own child lives on");
    // The spared child and its own are as they were.
    assert!(!spared.is_finished());
    assert!(!wait_until_dead(spared_pid, Duration::from_millis(100)));
    assert!(!wait_until_dead(spared_child, Duration::from_millis(100)));
    assert_eq!(stage.fleet.counts(), (1, 1));

    // Nothing starts after the close, spared or not.
    let late = run(stage.command("late", true), RunOptions::new());
    assert!(matches!(late, Err(SpawnError::Quitting)));

    // The last step ends the spared child too, with its own.
    stage.fleet.kill_all();
    assert!(killed(&spared.join().unwrap().unwrap()));
    assert!(wait_until_dead(spared_pid, WAIT));
    assert!(wait_until_dead(spared_child, WAIT));
    assert_eq!(stage.fleet.counts(), (0, 0));
}

/// The cause of a count that is not 0 straight after a close: `close` signals the children and
/// returns, it waits for none of them. A child it killed stays entered, and counted, until the
/// thread that owns it has waited for it, which is not at once on a machine under load. A test of
/// what is left in the fleet after a close waits for the count to reach 0.
#[test]
fn a_child_that_a_close_killed_stays_counted_until_its_owner_has_waited_for_it() {
    let stage = Stage::new();
    // This thread owns the child and does not wait for it, as a thread that has not been given the
    // processor yet does not.
    let mut group = stage.command("held", false).start().unwrap().group;
    let pid = group.pid();
    assert_eq!(stage.fleet.counts(), (1, 0));

    assert!(stage.fleet.close(Duration::from_secs(5)));
    // Killed, and not waited for: still entered.
    assert_eq!(stage.fleet.counts(), (1, 0), "close waited for a child");
    assert!(not_yet_waited_for(pid));

    let status = group.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "the close killed it");
    assert_eq!(stage.fleet.counts(), (0, 0));
}

#[test]
fn waiting_for_a_spared_child_ends_when_it_does_or_at_the_time_given() {
    let stage = Stage::new();
    // Nothing spared: no wait.
    assert!(stage.fleet.wait_spared_gone(Instant::now()));
    let spared = stage.start("spared", true);
    stage.pids("spared");
    assert!(core_support::until(WAIT, || stage.fleet.counts() == (1, 1)));
    let begun = Instant::now();
    assert!(!stage
        .fleet
        .wait_spared_gone(Instant::now() + Duration::from_millis(150)));
    assert!(begun.elapsed() >= Duration::from_millis(150));
    // A child that ends lets the wait go: the wait is on its own thread, the kill on this one.
    let waiter = {
        let fleet = stage.fleet.clone();
        std::thread::spawn(move || fleet.wait_spared_gone(Instant::now() + WAIT))
    };
    stage.fleet.kill_all();
    assert!(waiter.join().unwrap());
    assert!(killed(&spared.join().unwrap().unwrap()));
}

#[test]
fn a_child_that_ends_by_itself_leaves_the_fleet() {
    let stage = Stage::new();
    let quick = sh(&stage.dir().join("bin"), "quick", "exit 3");
    let done = run(
        Command::new(quick).in_fleet(&stage.fleet, false),
        RunOptions::new(),
    )
    .unwrap();
    assert!(matches!(done.end, End::Exited(status) if status.code() == Some(3)));
    assert_eq!(stage.fleet.counts(), (0, 0));
    assert!(stage.fleet.groups().is_empty());
}

// --- a child that is being made when the close comes ----------------------------------

/// Holds a start at one stage until told to go; says when it holds.
struct Hold {
    at: StartStage,
    inside: Sender<()>,
    go: Mutex<Receiver<()>>,
}

fn hold_at(fleet: &Fleet, at: StartStage) -> (Receiver<()>, Sender<()>) {
    let (inside_tx, inside_rx) = channel();
    let (go_tx, go_rx) = channel();
    let hold = Arc::new(Hold {
        at,
        inside: inside_tx,
        go: Mutex::new(go_rx),
    });
    fleet.on_start(move |stage| {
        if stage == hold.at {
            let _ = hold.inside.send(());
            let _ = hold.go.lock().unwrap().recv_timeout(WAIT);
        }
    });
    (inside_rx, go_tx)
}

#[test]
fn a_start_that_the_close_overtakes_before_it_looks_makes_no_child() {
    let stage = Stage::new();
    let (inside, go) = hold_at(&stage.fleet, StartStage::Before);
    let started = stage.start("late", false);
    inside.recv_timeout(WAIT).unwrap();
    // The start has looked at nothing yet: the close comes first.
    assert!(stage.fleet.close(Duration::from_secs(5)));
    go.send(()).unwrap();
    assert!(matches!(started.join().unwrap(), Err(SpawnError::Quitting)));
    assert!(!stage.ran("late"));
    assert_eq!(stage.fleet.counts(), (0, 0));
}

#[test]
fn a_start_that_is_still_making_its_process_holds_no_close_up_and_ends_the_child_it_makes() {
    let stage = Stage::new();
    // A child that is running already: the close ends it though another start is stuck.
    let first = stage.start("first", false);
    let (first_pid, first_child) = stage.pids("first");
    let (inside, go) = hold_at(&stage.fleet, StartStage::Making);
    let started = stage.start("late", false);
    inside.recv_timeout(WAIT).unwrap();
    // The start is held where the process is made. A close that waited for it would not have
    // the lock by its limit and would say so (and kill nothing); this one has the lock at once.
    assert!(stage.fleet.close(Duration::from_secs(5)));
    assert!(stage.fleet.is_closed());
    assert!(killed(&first.join().unwrap().unwrap()));
    assert!(wait_until_dead(first_pid, WAIT));
    assert!(wait_until_dead(first_child, WAIT));
    // The start goes on and makes its child; seeing the flag, it ends the child itself.
    go.send(()).unwrap();
    let finished = started.join().unwrap().unwrap();
    assert!(
        killed(&finished),
        "the child outlived the close: {:?}",
        finished.end
    );
    let pid_file = stage.dir().join("late.pid");
    if let Some(pid) = pid_in(&pid_file) {
        assert!(is_own_child(pid) || wait_until_dead(pid, WAIT));
        assert!(wait_until_dead(pid, WAIT));
    }
    assert_eq!(stage.fleet.counts(), (0, 0));
}

#[test]
fn a_close_that_cannot_get_the_lock_in_time_says_so_and_a_later_close_ends_the_children() {
    let stage = Stage::new();
    let first = stage.start("first", false);
    let (pid, child) = stage.pids("first");
    let (inside_tx, inside_rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let fleet = stage.fleet.clone();
    let holder = std::thread::spawn(move || {
        fleet.holding_the_lock(|| {
            inside_tx.send(()).unwrap();
            let _ = go_rx.recv_timeout(WAIT);
        })
    });
    inside_rx.recv_timeout(WAIT).unwrap();
    // The lock is taken: the close sets its flag, waits its limit, and says it signalled nothing.
    assert!(!stage.fleet.close(Duration::from_millis(100)));
    assert!(stage.fleet.is_closed());
    assert!(!wait_until_dead(pid, Duration::from_millis(100)));
    go_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(stage.fleet.close(Duration::from_secs(5)));
    assert!(killed(&first.join().unwrap().unwrap()));
    assert!(wait_until_dead(pid, WAIT));
    assert!(wait_until_dead(child, WAIT));
}

#[test]
fn a_spared_start_that_the_close_finds_making_its_process_is_let_run() {
    let stage = Stage::new();
    let (inside, go) = hold_at(&stage.fleet, StartStage::Making);
    let started = stage.start("commit", true);
    inside.recv_timeout(WAIT).unwrap();
    assert!(stage.fleet.close(Duration::from_secs(5)));
    go.send(()).unwrap();
    let (pid, _child) = stage.pids("commit");
    assert!(core_support::until(WAIT, || stage.fleet.counts() == (1, 1)));
    assert!(!wait_until_dead(pid, Duration::from_millis(100)));
    stage.fleet.kill_all();
    assert!(killed(&started.join().unwrap().unwrap()));
}

#[test]
fn a_spared_start_is_waited_for_from_before_its_child_is_entered_until_the_child_ends() {
    let stage = Stage::new();
    let (inside, go) = hold_at(&stage.fleet, StartStage::Making);
    let started = stage.start("commit", true);
    inside.recv_timeout(WAIT).unwrap();
    assert!(stage.fleet.close(Duration::from_secs(5)));
    // The process is not made yet, so nothing is entered, and still a commit is under way.
    assert_eq!(stage.fleet.counts(), (0, 0));
    assert!(!stage
        .fleet
        .wait_spared_gone(Instant::now() + Duration::from_millis(50)));
    go.send(()).unwrap();
    stage.pids("commit");
    assert!(!stage
        .fleet
        .wait_spared_gone(Instant::now() + Duration::from_millis(50)));
    stage.fleet.kill_all();
    assert!(stage.fleet.wait_spared_gone(Instant::now() + WAIT));
    assert!(killed(&started.join().unwrap().unwrap()));
}

#[test]
fn a_spared_start_that_makes_no_child_leaves_nothing_to_wait_for() {
    let stage = Stage::new();
    let missing = Command::new(stage.dir().join("no-such-program")).in_fleet(&stage.fleet, true);
    assert!(run(missing, RunOptions::new()).is_err());
    assert!(stage.fleet.wait_spared_gone(Instant::now()));
    assert!(stage.fleet.close(Duration::from_secs(5)));
    let refused = run(stage.command("late", true), RunOptions::new());
    assert!(matches!(refused, Err(SpawnError::Quitting)));
    assert!(stage.fleet.wait_spared_gone(Instant::now()));
}

#[test]
fn a_spared_start_that_the_last_kill_finds_making_its_process_ends_the_child_it_makes() {
    let stage = Stage::new();
    let (inside, go) = hold_at(&stage.fleet, StartStage::Making);
    let started = stage.start("commit", true);
    inside.recv_timeout(WAIT).unwrap();
    // The start is held where the process is made, with nothing entered yet: the last kill has
    // nothing to signal and is over before the child is.
    stage.fleet.kill_all();
    assert_eq!(stage.fleet.counts(), (0, 0));
    go.send(()).unwrap();
    let finished = started.join().unwrap().unwrap();
    assert!(
        killed(&finished),
        "the child outlived the last kill: {:?}",
        finished.end
    );
    if let Some(pid) = pid_in(&stage.dir().join("commit.pid")) {
        assert!(wait_until_dead(pid, WAIT));
    }
    assert_eq!(stage.fleet.counts(), (0, 0));
}

// --- what the fleet does not take ------------------------------------------------------------------------

/// Whether `pid` is a child of this process that nobody has waited for, running or ended. It sends
/// no signal and leaves the child to be waited for.
fn not_yet_waited_for(pid: u32) -> bool {
    // SAFETY: an all-zero `siginfo_t` is a valid value, and `waitid` stores into the one it is given.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) == 0
    }
}

/// One of the ways the end of a `Group` comes.
type Ending = fn(&mut Group);

/// Kills a child and lets `end` end its `Group` on a thread, with the fleet's lock held here so
/// that the child's entry can't be taken out. Whether the child is still to be waited for then:
/// its number is in the fleet, so it must be.
fn kept_while_entered(entered: bool, end: Ending) -> bool {
    let stage = Stage::new();
    let command = if entered {
        stage.command("held", false)
    } else {
        Command::new(&stage.program).arg(stage.dir()).arg("held")
    };
    let mut group = command.start().unwrap().group;
    let pid = group.pid();
    group.kill();
    let (begun_tx, begun) = channel::<()>();
    let (kept, thread) = stage.fleet.holding_the_lock(|| {
        let thread = std::thread::spawn(move || {
            begun_tx.send(()).unwrap();
            end(&mut group);
        });
        begun.recv_timeout(WAIT).unwrap();
        // Time for the thread to get as far as it can.
        std::thread::sleep(Duration::from_millis(500));
        (not_yet_waited_for(pid), thread)
    });
    thread.join().unwrap();
    assert!(!not_yet_waited_for(pid), "the child was never waited for");
    assert_eq!(stage.fleet.counts(), (0, 0));
    kept
}

/// The number of a child that was waited for can be given to another process, and a close would
/// then signal that one's group.
#[test]
fn a_child_leaves_the_fleet_before_it_is_waited_for_whichever_way_its_end_comes() {
    let ways: [(&str, Ending); 5] = [
        ("wait", |group| {
            group.wait().unwrap();
        }),
        ("try_wait", |group| {
            while group.try_wait().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }),
        ("kill_and_wait", |group| {
            group.kill_and_wait().unwrap();
        }),
        ("stop_gently", |group| {
            group.stop_gently(Duration::from_millis(50)).unwrap();
        }),
        // The value goes at the end of the thread.
        ("drop", |_| {}),
    ];
    std::thread::scope(|scope| {
        for (way, end) in ways {
            scope.spawn(move || {
                assert!(kept_while_entered(true, end), "{way}: waited for too early");
                // The look does see a child that was waited for: one in no fleet has no entry to
                // wait behind.
                assert!(
                    !kept_while_entered(false, end),
                    "{way}: the look sees nothing"
                );
            });
        }
    });
}

#[test]
fn a_child_made_without_a_fleet_is_not_in_one() {
    let stage = Stage::new();
    let quick = sh(&stage.dir().join("bin"), "quick", "exit 0");
    let done = run(Command::new(quick), RunOptions::new()).unwrap();
    assert!(matches!(done.end, End::Exited(status) if status.success()));
    assert_eq!(stage.fleet.counts(), (0, 0));
}
