//! A started child and the process group it leads.

use std::io;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use super::fleet::Lease;

/// How often [`Group::stop_gently`] looks for the leader's end while it waits for it.
const GENTLE_STEP: Duration = Duration::from_millis(5);

/// A child that leads a session of its own, so it leads a process group of the same number and
/// everything it starts joins that group.
///
/// The group is only ever signalled while the leader has not been waited for: once it has, its
/// number is free to be given to some other process. [`Group::kill`] does nothing from then on,
/// and dropping the value kills the group and waits, so no path leaves a running child or a
/// zombie behind.
///
/// A child that was entered in a [`super::Fleet`] is taken out of it before its leader is waited
/// for, whichever way the wait comes: the fleet signals only numbers that are still entered, and
/// a number is ours only until the leader is waited for.
pub struct Group {
    child: Child,
    pid: libc::pid_t,
    status: Option<ExitStatus>,
    lease: Option<Lease>,
}

impl Group {
    pub(super) fn new(child: Child, lease: Option<Lease>) -> Group {
        let pid = child.id() as libc::pid_t;
        Group {
            child,
            pid,
            status: None,
            lease,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid as u32
    }

    /// The exit status if the leader has ended, which also waits for it.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_none() {
            if self.lease.is_some() && !leader_has_ended(self.pid) {
                return Ok(None);
            }
            self.lease = None;
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    /// Waits for the leader to end.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        if self.lease.is_some() {
            // Seen to have ended, and not yet waited for: its number is still ours.
            wait_for_end(self.pid);
            self.lease = None;
        }
        let status = self.child.wait()?;
        self.status = Some(status);
        Ok(status)
    }

    /// Kills the whole group, if the leader has not been waited for yet.
    pub fn kill(&mut self) {
        if self.status.is_some() {
            return;
        }
        kill_group(self.pid);
    }

    /// Asks the whole group to stop, then kills it, and waits for the leader: SIGTERM to the
    /// group, up to `grace` for the leader to end, and then SIGKILL to the group in every case,
    /// because something in it (a hook, `ssh`) may have ignored the first signal, or the leader
    /// may have ended and left it running. What gets SIGTERM can clean up after itself, which
    /// `git` needs: killed outright it leaves `.git/index.lock` behind.
    ///
    /// The leader is not waited for before the last signal, or the group's number would no
    /// longer be ours: its end is looked for with `waitid(WNOWAIT)`, which leaves the process
    /// to be waited for. Does nothing but wait if the leader has been waited for already.
    pub fn stop_gently(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        if self.status.is_none() {
            signal_group(self.pid, libc::SIGTERM);
            let until = Instant::now() + grace;
            while !leader_has_ended(self.pid) {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(GENTLE_STEP));
            }
            signal_group(self.pid, libc::SIGKILL);
        }
        self.wait()
    }

    /// Kills the group and waits for the leader.
    pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.kill();
        self.wait()
    }

    /// Whether the leader was waited for.
    pub fn is_reaped(&self) -> bool {
        self.status.is_some()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.status.is_none() {
            self.kill();
            let _ = self.wait();
        }
    }
}

/// Whether `pgid` can be a group of a child of ours. 0 means the caller's own group and 1 is
/// `init`, so neither, nor anything below, may be signalled; nor may our own group or process.
pub(super) fn may_signal(pgid: libc::pid_t, own_group: libc::pid_t, own_pid: libc::pid_t) -> bool {
    pgid > 1 && pgid != own_group && pgid != own_pid
}

/// Sends SIGKILL to the process group `pgid`, if [`may_signal`] allows it.
pub(super) fn kill_group(pgid: libc::pid_t) {
    signal_group(pgid, libc::SIGKILL);
}

/// Sends `signal` to the process group `pgid`, if [`may_signal`] allows it.
fn signal_group(pgid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: these calls only read the caller's own ids.
    let (own_group, own_pid) = unsafe { (libc::getpgrp(), libc::getpid()) };
    if !may_signal(pgid, own_group, own_pid) {
        return;
    }
    // SAFETY: `killpg` takes two integers and touches no memory. A group that is already gone
    // answers ESRCH, which is the outcome wanted.
    unsafe {
        libc::killpg(pgid, signal);
    }
}

/// Waits until the process `pid`, a child of ours, has ended, without waiting for it: it stays a
/// zombie, so its number is still reserved for it. Returns at once for a process that is not (or
/// no longer) a child of ours.
fn wait_for_end(pid: libc::pid_t) {
    loop {
        // SAFETY: an all-zero `siginfo_t` is a valid value, and `waitid` stores into the one it is
        // given.
        let result = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return;
        }
        // A signal that interrupted the wait asks for another; anything else (ECHILD) means there
        // is nothing to wait for.
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

/// Whether the process `pid`, a child of ours, has ended, without waiting for it: it stays a
/// zombie, so its number is still reserved for it.
fn leader_has_ended(pid: libc::pid_t) -> bool {
    // SAFETY: an all-zero `siginfo_t` is a valid value, `waitid` stores into the one it is
    // given, and with WNOHANG it returns at once.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let result = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if result == -1 {
            // ECHILD: it is not (or no longer) a child of ours, so there is nothing to wait for.
            // Anything else (a signal) is asked again on the next look.
            return io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
        }
        info.si_pid() != 0
    }
}

#[cfg(test)]
mod tests {
    use super::{may_signal, Group};
    use crate::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn group_numbers_that_are_not_a_childs_are_never_signalled() {
        // (group, own group, own pid, may it be signalled)
        let table = [
            (0, 500, 600, false),
            (1, 500, 600, false),
            (-1, 500, 600, false),
            (-500, 500, 600, false),
            (500, 500, 600, false),
            (600, 500, 600, false),
            (2, 500, 600, true),
            (601, 500, 600, true),
            (i32::MAX, 500, 600, true),
        ];
        for (group, own_group, own_pid, allowed) in table {
            assert_eq!(
                may_signal(group, own_group, own_pid),
                allowed,
                "group {group}"
            );
        }
    }

    /// Starts `program` as a group leader of its own, with no fleet.
    fn start(program: &str, args: &[&str]) -> Group {
        Command::new(program)
            .args(args)
            .start()
            .unwrap_or_else(|e| panic!("{program} did not start: {e:?}"))
            .group
    }

    /// A group whose leader ended and was waited for, with its number set to `number`: what the
    /// system giving that number to another process looks like from the group's side.
    fn waited_for_with_number_of(number: u32) -> Group {
        let mut ended = start("true", &[]);
        ended.wait().expect("wait for the child that ends at once");
        assert!(ended.is_reaped());
        // Only now: until the wait set its status, the number is still its own, so a panic
        // before this line can never leave a group holding another process's number with no
        // status.
        ended.pid = number as libc::pid_t;
        ended
    }

    /// Looks for as long as a signal needs to land, and fails the moment `running` has ended.
    fn assert_still_running(running: &mut Group, after: &str) {
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let status = running.try_wait().expect("look at the running child");
            assert!(
                status.is_none(),
                "the child that was never asked to stop ended after {after}: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_group_whose_leader_was_waited_for_is_never_signalled() {
        // Declared first, so it is dropped last: its own drop ends it however the test ends.
        let mut running = start("sleep", &["30"]);
        assert!(running.try_wait().expect("look").is_none());
        let number = running.pid();

        // The second kind of group is dropped before `running` on a panic, and it only ever
        // holds `running`'s number once it has a status.
        let mut killed = waited_for_with_number_of(number);
        killed.kill();
        assert_still_running(&mut running, "kill");
        drop(killed);

        let mut stopped = waited_for_with_number_of(number);
        let status = stopped
            .stop_gently(Duration::ZERO)
            .expect("stop a group that was waited for");
        assert!(status.success(), "the status it was waited for with");
        assert_still_running(&mut running, "stop_gently");
        drop(stopped);

        let dropped = waited_for_with_number_of(number);
        drop(dropped);
        assert_still_running(&mut running, "the drop");
    }
}
