//! A child that starts while another thread makes its process's first use of the system's
//! notification library must still run.
//!
//! On macOS a `fork` made at that moment kills its child inside `fork` (signal 9, no output). A
//! first use is a log object, a log line's local time or a notification token, made by any thread
//! of a process that has not used the library yet: a file watcher's first stream, a preference
//! read. Each round therefore runs in a process of its own. [`rounds_in_fresh_processes_lose_no_child`]
//! starts [`PROCESSES`] of them and ends at the first that loses a child. In each, [`THREADS`]
//! threads start children one after the other for as long as the first uses are being made.
//!
//! That test is a sample. Whether a first use and a fork meet depends on the state of the machine
//! at the time (a batch of 150 processes has lost no child on one run and 32 of 100 on another,
//! without the step), so with the step left out it still passes now and then. What always fails
//! when the step is left out is [`a_child_started_through_run_has_taken_the_step_before_the_fork`]
//! here, and the scans of `process_sites.rs`: the one call that starts a child comes after the
//! step, in the same function, and the step's work is the call that finishes the library's set-up.
//! No test sees the work itself from a process: the set-up it finishes leaves nothing a process
//! can ask the system about, and the loss it prevents happens only while another thread is inside
//! that set-up.
#![cfg(target_os = "macos")]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use arbor_core::process::{fork_step_done, run, Command, End, RunOptions};
use common::{child_root, run_in_child, Scratch};

/// How many fresh processes the parent test starts.
const PROCESSES: usize = 150;
/// How many threads start children in each.
const THREADS: usize = 8;

extern "C" {
    fn os_log_create(
        subsystem: *const std::os::raw::c_char,
        category: *const std::os::raw::c_char,
    ) -> *mut std::os::raw::c_void;
    fn notify_register_check(name: *const std::os::raw::c_char, token: *mut i32) -> u32;
    fn notify_cancel(token: i32) -> u32;
}

/// The first uses the test races against the forks: a log object, a local time (which a log line
/// asks for) and a notification token (which a file watcher's service asks for).
fn first_uses() -> Vec<Box<dyn FnOnce() + Send>> {
    vec![
        Box::new(|| {
            // SAFETY: both names are C strings, and the log object is only made.
            unsafe {
                os_log_create(c"org.arbor.test".as_ptr(), c"first-use".as_ptr());
            }
        }),
        Box::new(|| {
            // SAFETY: `localtime_r` fills the `tm` it is given.
            unsafe {
                let now: libc::time_t = libc::time(std::ptr::null_mut());
                let mut tm: libc::tm = std::mem::zeroed();
                libc::localtime_r(&now, &mut tm);
            }
        }),
        Box::new(|| {
            let mut token = 0;
            // SAFETY: the name is a C string, and the token is the one this call made.
            unsafe {
                if notify_register_check(c"org.arbor.test.first-use".as_ptr(), &mut token) == 0 {
                    notify_cancel(token);
                }
            }
        }),
    ]
}

/// The scenario of one fresh process. Run by [`rounds_in_fresh_processes_lose_no_child`], and
/// does nothing when started on its own.
#[test]
fn one_round_starts_children_while_the_first_uses_are_made() {
    let Some(_root) = child_root() else { return };
    let uses = first_uses();
    let start = Arc::new(Barrier::new(THREADS + uses.len()));
    let over = Arc::new(AtomicBool::new(false));
    let starters: Vec<_> = (0..THREADS)
        .map(|_| {
            let (start, over) = (start.clone(), over.clone());
            std::thread::spawn(move || {
                start.wait();
                let mut lost = Vec::new();
                // At least one child each, so the round has something to lose.
                loop {
                    let child = Command::new("/usr/bin/true");
                    match run(child, RunOptions::new().deadline(Duration::from_secs(10))) {
                        Ok(done) => match done.end {
                            End::Exited(status) if status.success() => {}
                            other => lost.push(format!("{other:?}")),
                        },
                        Err(e) => lost.push(e.to_string()),
                    }
                    if over.load(Ordering::SeqCst) {
                        return lost;
                    }
                }
            })
        })
        .collect();
    let racers: Vec<_> = uses
        .into_iter()
        .map(|first_use| {
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                first_use();
            })
        })
        .collect();
    for racer in racers {
        racer.join().unwrap();
    }
    over.store(true, Ordering::SeqCst);
    let lost: Vec<String> = starters
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .collect();
    assert!(lost.is_empty(), "children that did not end well: {lost:?}");
}

#[test]
fn rounds_in_fresh_processes_lose_no_child() {
    if child_root().is_some() {
        return;
    }
    let scratch = Scratch::new();
    for round in 0..PROCESSES {
        let out = run_in_child(
            "one_round_starts_children_while_the_first_uses_are_made",
            &scratch,
            &[],
        );
        assert!(
            out.status.success(),
            "process {round} of {PROCESSES} lost a child: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .find(|line| line.contains("did not end well"))
                .unwrap_or("no reason printed")
        );
    }
}

/// The scenario of one fresh process: no child has started and the step is not taken; a child is
/// started through [`run`], and the step is taken when it returns. Run by
/// [`a_child_started_through_run_has_taken_the_step_before_the_fork`], and does nothing when
/// started on its own.
#[test]
fn one_child_is_started_and_the_step_is_taken() {
    let Some(_root) = child_root() else { return };
    assert!(
        !fork_step_done(),
        "the step was taken before any child was started"
    );
    let done = run(
        Command::new("/usr/bin/true"),
        RunOptions::new().deadline(Duration::from_secs(10)),
    )
    .expect("the child starts");
    assert!(matches!(done.end, End::Exited(status) if status.success()));
    assert!(
        fork_step_done(),
        "a child was started and the step before the fork was not taken"
    );
}

#[test]
fn a_child_started_through_run_has_taken_the_step_before_the_fork() {
    if child_root().is_some() {
        return;
    }
    let scratch = Scratch::new();
    let out = run_in_child("one_child_is_started_and_the_step_is_taken", &scratch, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&out.stderr).lines())
            .filter(|line| line.contains("step"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
