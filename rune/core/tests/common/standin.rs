//! Stand-in programs for tests: small scripts written into a scratch folder.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbor_core::process::Fleet;
use arbor_core::python::PythonBridge;

/// Writes an executable file `dir/name` with exactly `text` in it.
pub fn write_exec(dir: &Path, name: &str, text: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A `sh` script.
pub fn sh(dir: &Path, name: &str, body: &str) -> PathBuf {
    write_exec(dir, name, &format!("#!/bin/sh\n{body}\n"))
}

/// `bridge` with the [`sh`] script `script` as its worker, started as `/bin/sh <script>`. `$0`, the
/// arguments and the process are the same as when the script is started itself, but macOS checks a
/// program the first time it is started, and each script here is a new one: about 0.1 s each, and
/// after tens of thousands of them its policy service (`syspolicyd`) ran out of file descriptors
/// and refused other apps. `/bin/sh` is not checked again. A test about a program that can't be
/// started gives the program itself to `with_worker_command`: `/bin/sh` always starts.
pub fn with_sh_worker(bridge: PythonBridge, script: &Path) -> PythonBridge {
    let script = script.to_str().expect("a script path that is UTF-8");
    bridge.with_worker_command("/bin/sh", vec![script.to_string()])
}

/// A Python 3 script.
pub fn python(dir: &Path, name: &str, body: &str) -> PathBuf {
    write_exec(dir, name, &format!("#!/usr/bin/env python3\n{body}\n"))
}

/// Whether a process with this id exists, a zombie included.
pub fn pid_exists(pid: u32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// The state letter `ps` shows for `pid`, or `None` when there is no such process.
fn ps_state(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps runs");
    let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!state.is_empty()).then_some(state)
}

/// What `ps` shows in `column` for `pid`, or `None` when there is no such process.
fn ps_number(column: &str, pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps")
        .args(["-o", &format!("{column}="), "-p", &pid.to_string()])
        .output()
        .expect("ps runs");
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Whether `pid` is a child of this test process. A test that reads a process id from a file
/// checks this before it takes the process for one it started.
pub fn is_own_child(pid: u32) -> bool {
    ps_number("ppid", pid) == Some(std::process::id())
}

/// Whether `pid` is in the process group `group`.
pub fn is_in_group(pid: u32, group: u32) -> bool {
    ps_number("pgid", pid) == Some(group)
}

/// Polls, up to `limit`, until the process `pid` is gone or only a zombie that its new parent
/// has yet to collect. It waits for the kernel to finish a kill that already happened, not for
/// anything the code under test does.
pub fn wait_until_dead(pid: u32, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        match ps_state(pid) {
            None => return true,
            Some(state) if state.starts_with('Z') => return true,
            Some(_) => {}
        }
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The process id a stand-in wrote into `path`, once the file holds a whole number. A file that is
/// missing or still empty (the stand-in opened it and was killed before it wrote) is `None`.
pub fn pid_in(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// For a test whose call is ended by a short deadline and which afterwards reads something the
/// stand-in wrote when it started. How soon a stand-in gets as far as writing depends on the
/// machine, and a deadline that passes first kills it before it wrote anything, so no fixed
/// deadline is safe on a busy one. This runs `attempt` with a deadline of `first`, and again with
/// twice as long as long as `written` says the stand-in never wrote, and returns what the last
/// attempt gave. The stand-in has therefore written before the deadline that ended the attempt
/// that is returned. An `attempt` removes what a stand-in wrote of a former one before it starts.
pub fn until_written<T>(
    first: Duration,
    written: impl Fn() -> bool,
    mut attempt: impl FnMut(Duration) -> T,
) -> T {
    let mut deadline = first;
    loop {
        let result = attempt(deadline);
        if written() {
            return result;
        }
        assert!(
            deadline < Duration::from_secs(60),
            "the stand-in wrote nothing even with {deadline:?}"
        );
        deadline *= 2;
    }
}

/// Notes when each child of a fleet had started. For a test of how long something takes after a
/// child's start: how long the start itself takes is the machine's doing and can be seconds. A
/// moment is noted when the child is first seen in the fleet, which is a little after its start.
pub struct Starts {
    fleet: Fleet,
    seen: Arc<Mutex<HashMap<u32, Instant>>>,
    done: Arc<AtomicBool>,
}

impl Starts {
    pub fn new() -> Starts {
        let starts = Starts {
            fleet: Fleet::new(),
            seen: Arc::default(),
            done: Arc::default(),
        };
        let (fleet, seen, done) = (
            starts.fleet.clone(),
            starts.seen.clone(),
            starts.done.clone(),
        );
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let groups = fleet.groups();
                let now = Instant::now();
                for pid in groups {
                    seen.lock().unwrap().entry(pid).or_insert(now);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        starts
    }

    /// The fleet to start the children in.
    pub fn fleet(&self) -> &Fleet {
        &self.fleet
    }

    /// When `pid` had started; `None` for a child that ended before it was seen.
    pub fn of(&self, pid: u32) -> Option<Instant> {
        self.seen.lock().unwrap().get(&pid).copied()
    }
}

impl Drop for Starts {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

/// Whether `pid` was waited for by its parent (this process): it is not a zombie and `waitpid`
/// finds no such child.
pub fn is_reaped(pid: u32) -> bool {
    let mut status = 0;
    // SAFETY: `waitpid` with WNOHANG on one pid, and a valid pointer for the status.
    let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

/// Ends every child of a fleet when dropped, whatever way the test ends, so a stand-in that waits
/// is never left behind by a test that failed. The fleet signals only the process groups it
/// started itself.
pub struct KillFleetOnDrop(pub Fleet);

impl Drop for KillFleetOnDrop {
    fn drop(&mut self) {
        self.0.kill_all();
    }
}

/// Stops the bridges given to it when dropped, whatever way the test ends, so a stand-in worker
/// that waits is never left behind by a test that failed.
#[derive(Default)]
pub struct Bridges(std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>>);

impl Bridges {
    /// Keeps `bridge` to stop and hands it back.
    pub fn keep(&self, bridge: PythonBridge) -> PythonBridge {
        let stop = bridge.clone();
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Box::new(move || stop.shutdown()));
        bridge
    }
}

impl Drop for Bridges {
    fn drop(&mut self) {
        let stops = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for stop in stops {
            stop();
        }
    }
}

/// A named pipe a stand-in writes one byte to when it reaches a point the test waits for, so the
/// test blocks on the stand-in itself and needs no sleep.
pub struct Fifo(PathBuf);

impl Fifo {
    pub fn new(dir: &Path, name: &str) -> Fifo {
        use std::os::unix::ffi::OsStrExt;
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path.
        let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(made, 0, "mkfifo {}", path.display());
        Fifo(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Lets a stand-in that is blocked reading the pipe go on. Fails the test if none reads within
    /// `limit`, or if the pipe can't be written to: a signal that was not given would leave the
    /// stand-in waiting. It is a whole line, so the shell's `read` ends with it and does not wait
    /// for every copy of this end to be closed.
    pub fn signal(&self, limit: Duration) {
        use std::io::Write;
        let path = self.0.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let written = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|mut file| file.write_all(b"x\n"));
            let _ = tx.send(written);
        });
        rx.recv_timeout(limit)
            .unwrap_or_else(|_| panic!("no stand-in read {}", self.0.display()))
            .unwrap_or_else(|e| panic!("the signal to {} was not given: {e}", self.0.display()));
    }

    /// Blocks until `count` stand-ins have written to the pipe. For stand-ins that write at the
    /// same time: one reader holds the pipe open for all of them, so a byte written while another
    /// reader is closing is not lost, as it is when each write has a reader of its own (the third
    /// wait then never ends). Fails the test if they have not all written within `limit`.
    pub fn wait_for(&self, count: usize, limit: Duration) {
        use std::io::Read;
        let path = self.0.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Opened for reading and writing, so the pipe always has a writer and a read waits for
            // data instead of ending when one stand-in has closed it.
            if let Ok(mut file) = fs::OpenOptions::new().read(true).write(true).open(&path) {
                let (mut seen, mut bytes) = (0, [0u8; 64]);
                while seen < count {
                    match file.read(&mut bytes) {
                        Ok(n) if n > 0 => seen += n,
                        _ => break,
                    }
                }
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(limit).unwrap_or_else(|_| {
            panic!("fewer than {count} stand-ins wrote to {}", self.0.display())
        });
    }

    /// Blocks until a stand-in has written to the pipe. Fails the test if none does within
    /// `limit` (the stand-in is stuck or never started), or if the pipe can't be read or was
    /// closed with nothing in it.
    pub fn wait(&self, limit: Duration) {
        use std::io::Read;
        let path = self.0.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut byte = [0u8; 1];
            let _ = tx.send(fs::File::open(&path).and_then(|mut file| file.read_exact(&mut byte)));
        });
        rx.recv_timeout(limit)
            .unwrap_or_else(|_| panic!("no stand-in wrote to {}", self.0.display()))
            .unwrap_or_else(|e| panic!("nothing was read from {}: {e}", self.0.display()));
    }
}

/// A Python script that prints 4 MiB of `x` to standard output as fast as it is read, whatever it
/// is given, and then waits 8 seconds, so a call that doesn't stop it at its limit sees it end by
/// itself instead. (It is blocked in `write` for as long as nobody reads, so a call that does
/// stop it never gets as far as the wait.) It writes its process id to `flood-pid` beside itself
/// first.
pub const FLOOD_BODY: &str = r#"
import os
here = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(here, "flood-pid"), "w") as f:
    f.write(str(os.getpid()))
import time
chunk = b"x" * 65536
try:
    for _ in range(64):
        os.write(1, chunk)
except OSError:
    raise SystemExit
time.sleep(8)
"#;

/// The process id a [`FLOOD_BODY`] script in `dir` wrote down.
pub fn flood_pid(dir: &Path) -> u32 {
    fs::read_to_string(dir.join("flood-pid"))
        .expect("the flood started")
        .trim()
        .parse()
        .unwrap()
}

/// How many threads this process has now.
#[cfg(target_os = "macos")]
pub fn thread_count() -> usize {
    // SAFETY: an all-zero `proc_taskinfo` is a valid value, and `proc_pidinfo` fills at most the
    // number of bytes it is given at the pointer it is given.
    let (info, size, got) = unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let got = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        );
        (info, size, got)
    };
    assert_eq!(got, size, "proc_pidinfo");
    info.pti_threadnum as usize
}

/// How many threads this process has now.
#[cfg(target_os = "linux")]
pub fn thread_count() -> usize {
    fs::read_dir("/proc/self/task").unwrap().count()
}
