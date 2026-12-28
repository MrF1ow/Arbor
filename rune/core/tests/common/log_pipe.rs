//! A log that a test can make wait.
//!
//! Core's log file is made a named pipe, so a write to it waits when the pipe is full, as a write
//! to a volume that has stopped answering does.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::log::{Level, LogWriter};

use super::Scratch;

/// Whether `done` holds within `limit`, looked at every few milliseconds.
fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !done() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Core's log file as a named pipe, so that a test can make a write to the log wait, as a write to a
/// volume that has stopped answering does. The test keeps the read end. Until it makes the log wait
/// ([`LogPipe::jam`]) the pipe is emptied as it fills.
pub struct LogPipe {
    probe: fs::File,
    draining: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    drainer: Option<std::thread::JoinHandle<()>>,
    jam: Option<std::thread::JoinHandle<()>>,
}

impl LogPipe {
    /// Makes the pipe where Core opens its log file. Called before Core starts.
    pub fn new(scratch: &Scratch) -> LogPipe {
        use std::os::unix::fs::OpenOptionsExt;
        let path = scratch.log_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        make_pipe(&path);
        let open = |write: bool| {
            fs::OpenOptions::new()
                .read(!write)
                .write(write)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .unwrap()
        };
        let mut reader = open(false);
        let probe = open(true);
        let draining = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let drainer = {
            let (draining, stop) = (draining.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                while !stop.load(Ordering::SeqCst) {
                    let read = if draining.load(Ordering::SeqCst) {
                        reader.read(&mut buffer).unwrap_or(0)
                    } else {
                        0
                    };
                    if read == 0 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        LogPipe {
            probe,
            draining,
            stop,
            drainer: Some(drainer),
            jam: None,
        }
    }

    /// Makes the log wait: a line longer than the pipe holds is written from a thread of its own, which
    /// stops inside the log with the pipe full. Returns when that has happened.
    pub fn jam(&mut self, log: &Arc<LogWriter>) {
        self.draining.store(false, Ordering::SeqCst);
        let log = log.clone();
        self.jam = Some(std::thread::spawn(move || {
            log.log(Level::Info, "test", &"x".repeat(1 << 20))
        }));
        // A write of one byte to a full pipe is refused, and the line is far longer than the pipe: the
        // thread that writes it is inside the log, waiting for room.
        assert!(
            wait_until(Duration::from_secs(60), || (&self.probe)
                .write(b".")
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)),
            "the pipe never filled"
        );
    }

    /// Lets the log go on.
    pub fn release(&mut self) {
        self.draining.store(true, Ordering::SeqCst);
        if let Some(jam) = self.jam.take() {
            let _ = jam.join();
        }
    }
}

impl Drop for LogPipe {
    fn drop(&mut self) {
        self.release();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(drainer) = self.drainer.take() {
            let _ = drainer.join();
        }
    }
}

/// A named pipe at `path`.
pub fn make_pipe(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path.
    let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo {}", path.display());
}
