//! The panic hook is process-wide, so this file holds one test and runs in a process of its own.

mod common;

use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::log::{LogOutput, RollingFile};
use arbor_core::{Level, LogWriter};

use common::Scratch;

/// A file that panics inside the write when told to.
struct Explosive {
    file: RollingFile,
    explode: Arc<AtomicBool>,
}

impl LogOutput for Explosive {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if self.explode.swap(false, Ordering::SeqCst) {
            panic!("the disk exploded");
        }
        self.file.write_line(line)
    }
}

#[test]
fn panics_are_logged_with_keys_hidden_and_a_panic_inside_a_write_cannot_hang() {
    let scratch = Scratch::new();
    let explode = Arc::new(AtomicBool::new(false));
    let output = Explosive {
        file: RollingFile::open(&scratch.log_path(), 1 << 20).unwrap(),
        explode: Arc::clone(&explode),
    };
    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&reported);
    let log = LogWriter::with_output(
        Ok(Box::new(output)),
        "the log file",
        Level::Info,
        common::fixed_clock(),
        Box::new(move |line| sink.lock().unwrap().push(line.to_string())),
    );
    log.register_secret("sk-in-a-panic");
    // The hook that was there runs first: what it sees of the log is noted.
    let seen_first = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&seen_first);
    let log_path = scratch.log_path();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        seen.lock().unwrap().push(common::read(&log_path));
    }));
    log.install_panic_hook();

    // A panic on another thread is a line at error level, with its key hidden.
    std::thread::Builder::new()
        .name("worker-7".into())
        .spawn(|| panic!("boom: sk-in-a-panic"))
        .unwrap()
        .join()
        .unwrap_err();
    let written = common::read(&scratch.log_path());
    assert_eq!(written.lines().count(), 1, "{written}");
    // Copied out: a failed assert that still held the lock would hang in the hook above.
    let seen_first = seen_first.lock().unwrap().clone();
    assert_eq!(
        seen_first,
        [""],
        "the hook that was there ran once, before the line was logged"
    );
    let line = written.lines().next().unwrap();
    assert!(
        line.starts_with(
            "2026-12-23T10:11:12.345Z ERROR panic thread 'worker-7' panicked: boom: *** at "
        ),
        "{line}"
    );
    assert!(line.contains("log_panic.rs:"));
    assert!(!written.contains("sk-in-a-panic"));

    // A panic while the writer holds its lock: the hook logs on the same thread, which must not
    // wait for a lock it holds itself.
    explode.store(true, Ordering::SeqCst);
    let (done, finished) = mpsc::channel();
    let writer = Arc::clone(&log);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            writer.log(Level::Info, "m", "this write explodes")
        }));
        done.send(result.is_err()).unwrap();
    });
    // A hook that waits on its own lock would hang every later panic too, a failed assert
    // included, so a timeout ends the process instead of panicking.
    let Ok(panicked) = finished.recv_timeout(Duration::from_secs(20)) else {
        eprintln!("the panic hook is waiting on the log lock its own thread holds");
        std::process::exit(101);
    };
    assert!(panicked);
    // The hook never runs a report (a panic in a hook aborts the process): its line went to
    // stderr, and the explosion is not a failed write that a report would be told about.
    let reported_lines = reported.lock().unwrap().clone();
    assert!(reported_lines.is_empty(), "{reported_lines:?}");

    // The poisoned lock is taken back: the writer still works.
    log.log(Level::Info, "m", "still writing");
    let written = common::read(&scratch.log_path());
    assert!(written
        .lines()
        .last()
        .unwrap()
        .ends_with("INFO m still writing"));
    // So does the way in that waits for nobody.
    assert!(log.log_if_free(Level::Info, "m", "not waiting either"));
    let written = common::read(&scratch.log_path());
    assert!(written
        .lines()
        .last()
        .unwrap()
        .ends_with("INFO m not waiting either"));
}
