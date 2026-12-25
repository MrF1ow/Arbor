//! The queue that stores a job's output lines: in order, without ever making the caller wait for
//! the database, and with a limit on what it holds and on how long a job's end waits for it.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::job_lines::{Limits, LineWriter, Stored};
use arbor_core::job_rows::{JobRows, RowStatus};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::log::LogOutput;
use arbor_core::{Level, LogWriter};
use common::write_lock::WriteLock;
use common::{capture_log, fixed_clock, library_in, LogLines, Scratch};

struct Fixture {
    scratch: Scratch,
    rows: JobRows,
    log: Arc<LogWriter>,
    lines: LogLines,
    root: PathBuf,
    job: String,
}

impl Fixture {
    fn new() -> Fixture {
        let scratch = Scratch::new();
        let (log, lines) = capture_log();
        let rows = JobRows::new(log.clone(), fixed_clock());
        let root = library_in(&scratch, "bio");
        let job = rows
            .create(&root, JobTrigger::Manual, "m", "{}", RowStatus::Running)
            .unwrap()
            .0;
        Fixture {
            scratch,
            rows,
            log,
            lines,
            root,
            job,
        }
    }

    fn writer(&self, limits: Limits) -> LineWriter {
        LineWriter::start(
            self.rows.clone(),
            self.root.clone(),
            self.job.clone(),
            self.log.clone(),
            limits,
        )
    }

    fn stored(&self) -> Vec<String> {
        self.rows
            .events(&self.root, &self.job)
            .unwrap()
            .into_iter()
            .map(|row| row.line)
            .collect()
    }
}

/// Sets the mode of every file of the library's `.arbor` folder: the database's journal files take
/// the mode the database has when they are made.
fn chmod_database_files(f: &Fixture, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(f.root.join(".arbor")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
    }
}

fn quick() -> Limits {
    Limits {
        retry_pause: Duration::from_millis(10),
        ..Limits::default()
    }
}

fn numbered(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("line {n}")).collect()
}

#[test]
fn every_line_is_stored_in_the_order_it_was_pushed_across_batches() {
    let f = Fixture::new();
    let writer = f.writer(Limits {
        batch: 7,
        ..quick()
    });
    for line in numbered(1000) {
        writer.push(&line);
    }
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 1000,
            lost: 0
        }
    );
    assert_eq!(f.stored(), numbered(1000));
    assert!(!f
        .lines
        .lines()
        .iter()
        .any(|line| line.contains("could not")));
}

#[test]
fn a_writer_with_no_lines_stores_nothing_and_ends_at_once() {
    let f = Fixture::new();
    let writer = f.writer(quick());
    assert_eq!(writer.finish(), Stored { stored: 0, lost: 0 });
    assert_eq!(f.stored(), Vec::<String>::new());
}

#[test]
fn a_locked_database_never_makes_a_push_wait_and_the_lines_follow_in_order_when_it_opens() {
    let f = Fixture::new();
    let writer = f.writer(quick());
    let lock = WriteLock::take(&f.scratch, &f.root);
    let lines = numbered(5000);
    let start = Instant::now();
    for line in &lines {
        writer.push(line);
    }
    // The database cannot be written for five seconds at a time; pushing 5,000 lines took none
    // of it. The bound leaves room for a slow machine.
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "the pushes took {:?}",
        start.elapsed()
    );
    assert_eq!(f.stored(), Vec::<String>::new());
    lock.release();
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 5000,
            lost: 0
        }
    );
    assert_eq!(f.stored(), lines);
}

#[test]
fn lines_for_a_library_that_is_gone_are_lost_at_once_and_the_loss_is_logged() {
    let f = Fixture::new();
    let writer = f.writer(quick());
    fs::remove_dir_all(&f.root).unwrap();
    for line in numbered(10) {
        writer.push(&line);
    }
    let start = Instant::now();
    let done = writer.finish();
    // Waiting would not bring the folder back: the writer gives up without waiting out its limit.
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        done,
        Stored {
            stored: 0,
            lost: 10
        }
    );
    assert!(
        f.lines
            .lines()
            .iter()
            .any(|line| line.contains("10 lines of job") && line.contains("could not be stored")),
        "{:?}",
        f.lines.lines()
    );
}

#[test]
fn a_backlog_past_its_limit_refuses_more_lines_and_keeps_the_first_ones() {
    let f = Fixture::new();
    let writer = f.writer(Limits {
        max_backlog: 5,
        ..quick()
    });
    let lock = WriteLock::take(&f.scratch, &f.root);
    for line in numbered(100) {
        writer.push(&line);
    }
    lock.release();
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 5,
            lost: 95
        }
    );
    assert_eq!(f.stored(), numbered(5));
}

#[test]
fn the_flush_limit_ends_the_wait_of_a_job_whose_database_stays_locked() {
    let f = Fixture::new();
    let flush = Duration::from_millis(300);
    let writer = f.writer(Limits { flush, ..quick() });
    let lock = WriteLock::take(&f.scratch, &f.root);
    for line in numbered(10) {
        writer.push(&line);
    }
    let start = Instant::now();
    let done = writer.finish();
    let waited = start.elapsed();
    // It waited for its limit, and no longer than the limit and the attempt that was running.
    assert!(waited >= flush, "{waited:?}");
    assert!(waited < Duration::from_secs(30), "{waited:?}");
    assert_eq!(
        done,
        Stored {
            stored: 0,
            lost: 10
        }
    );
    lock.release();
    assert_eq!(f.stored(), Vec::<String>::new());
    // The loss is said once in the log, and so is the retrying before it.
    let log = f.lines.lines();
    assert!(
        log.iter().any(|line| line.contains("trying again")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|line| line.contains("10 lines of job") && line.contains("could not be stored")),
        "{log:?}"
    );
}

/// A log output that tells a channel when the writer says it will try a batch again.
struct TellsOnRetry(Sender<()>);

impl LogOutput for TellsOnRetry {
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        if line.contains("trying again") {
            let _ = self.0.send(());
        }
        Ok(())
    }
}

#[test]
fn a_batch_the_database_refused_is_tried_again_and_no_line_is_lost() {
    let f = Fixture::new();
    let (tell, told) = channel();
    let log = LogWriter::with_output(
        Ok(Box::new(TellsOnRetry(tell))),
        "the test log",
        Level::Debug,
        fixed_clock(),
        Box::new(|_| {}),
    );
    let writer = LineWriter::start(f.rows.clone(), f.root.clone(), f.job.clone(), log, quick());
    let lock = WriteLock::take(&f.scratch, &f.root);
    let lines = numbered(300);
    for line in &lines {
        writer.push(line);
    }
    // The first attempt waits out the database's busy timeout and fails, and the writer says it
    // will try again; only then is the lock let go, so a second attempt is what stores the lines.
    told.recv_timeout(Duration::from_secs(90))
        .expect("the writer never said it would try again");
    lock.release();
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 300,
            lost: 0
        }
    );
    assert_eq!(f.stored(), lines);
}

#[test]
fn a_writer_dropped_without_finish_still_stores_its_queue() {
    let f = Fixture::new();
    {
        let writer = f.writer(quick());
        for line in numbered(50) {
            writer.push(&line);
        }
    }
    assert_eq!(f.stored(), numbered(50));
}

#[test]
fn a_database_that_refuses_every_write_does_not_hold_the_end_of_the_job_for_the_flush_limit() {
    let f = Fixture::new();
    chmod_database_files(&f, 0o444);
    let flush = Duration::from_secs(10);
    let writer = f.writer(Limits { flush, ..quick() });
    for line in numbered(10) {
        writer.push(&line);
    }
    let start = Instant::now();
    let done = writer.finish();
    let waited = start.elapsed();
    chmod_database_files(&f, 0o644);
    // Waiting does not make a read-only file writable: only a locked database is waited for.
    assert!(waited < flush / 2, "{waited:?}");
    assert_eq!(
        done,
        Stored {
            stored: 0,
            lost: 10
        }
    );
    let log = f.lines.lines();
    assert!(
        log.iter()
            .any(|line| line.contains("10 lines of job") && line.contains("readonly")),
        "the loss is logged with its reason: {log:?}"
    );
}

#[test]
fn a_write_that_fails_while_the_worker_runs_is_tried_again_whatever_the_error() {
    let f = Fixture::new();
    chmod_database_files(&f, 0o444);
    let (tell, told) = channel();
    let log = LogWriter::with_output(
        Ok(Box::new(TellsOnRetry(tell))),
        "the test log",
        Level::Debug,
        fixed_clock(),
        Box::new(|_| {}),
    );
    let writer = LineWriter::start(f.rows.clone(), f.root.clone(), f.job.clone(), log, quick());
    for line in numbered(20) {
        writer.push(&line);
    }
    told.recv_timeout(Duration::from_secs(90))
        .expect("the writer never said it would try again");
    // The file is writable again before the job ends: the job's end waited for nothing.
    chmod_database_files(&f, 0o644);
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 20,
            lost: 0
        }
    );
    assert_eq!(f.stored(), numbered(20));
}

#[test]
fn the_queue_holds_no_more_bytes_than_its_limit_and_the_bytes_of_a_batch_in_hand_still_count() {
    let f = Fixture::new();
    let (tell, told) = channel();
    let log = LogWriter::with_output(
        Ok(Box::new(TellsOnRetry(tell))),
        "the test log",
        Level::Debug,
        fixed_clock(),
        Box::new(|_| {}),
    );
    let writer = LineWriter::start(
        f.rows.clone(),
        f.root.clone(),
        f.job.clone(),
        log,
        Limits {
            max_bytes: 1000,
            ..quick()
        },
    );
    chmod_database_files(&f, 0o444);
    let line = |tag: char| tag.to_string().repeat(400);
    writer.push(&line('a'));
    writer.push(&line('b'));
    // The writer took both into its batch and failed to store them: they still count.
    told.recv_timeout(Duration::from_secs(90))
        .expect("the writer never said it would try again");
    writer.push(&line('c'));
    chmod_database_files(&f, 0o644);
    assert_eq!(writer.finish(), Stored { stored: 2, lost: 1 });
    assert_eq!(f.stored(), [line('a'), line('b')]);
}

#[test]
fn a_line_that_alone_passes_the_byte_limit_is_refused_and_counted_lost() {
    let f = Fixture::new();
    let writer = f.writer(Limits {
        max_bytes: 100,
        ..quick()
    });
    writer.push(&"x".repeat(101));
    // One that fills the limit exactly still fits an empty queue.
    writer.push(&"y".repeat(100));
    assert_eq!(writer.finish(), Stored { stored: 1, lost: 1 });
    assert_eq!(f.stored(), ["y".repeat(100)]);
}

#[test]
fn bytes_that_are_stored_make_room_for_more() {
    let f = Fixture::new();
    let writer = f.writer(Limits {
        max_bytes: 1000,
        batch: 1,
        ..quick()
    });
    let lines: Vec<String> = (0..40)
        .map(|n| format!("{n:>2}{}", "x".repeat(98)))
        .collect();
    for (n, line) in lines.iter().enumerate() {
        // At most five lines are ahead of this one, so it fits unless stored bytes stay counted.
        let give_up = Instant::now() + Duration::from_secs(60);
        while f.rows.events(&f.root, &f.job).unwrap().len() < n.saturating_sub(5) {
            assert!(Instant::now() < give_up, "line {n} was never stored");
            std::thread::yield_now();
        }
        writer.push(line);
    }
    assert_eq!(
        writer.finish(),
        Stored {
            stored: 40,
            lost: 0
        }
    );
    assert_eq!(f.stored(), lines);
}
