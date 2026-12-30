//! Stores a job's output lines in its library's database, on a thread of its own.
//!
//! The thread that reads the worker's output never waits for the database. Python's reindex holds
//! one write transaction for as long as it takes, and a write that meets it waits
//! [`crate::db::BUSY_TIMEOUT`] and fails; a reader that waited with it would leave the worker
//! standing behind a full pipe. It hands each line to [`LineWriter::push`], which only queues it,
//! and the writer thread stores the queue in batches, in order, each batch in one transaction.
//!
//! # What is bounded
//!
//! The queue holds at most [`Limits::max_backlog`] lines and at most [`Limits::max_bytes`] bytes
//! (the text of the lines) that the writer has not stored. A line that would pass either is not
//! queued (it is still sent to the UI) and is counted as lost. A line larger than
//! [`Limits::max_bytes`] is refused even by an empty queue, so the bound holds for every line; a
//! worker's line is at most the bridge's output limit, which is the default of `max_bytes`. The
//! lines of the batch the writer is storing, or trying to store, count until they are stored or
//! given up. One transaction holds at most [`Limits::batch`] lines, and so at most the bytes the
//! queue holds.
//!
//! # When a write fails
//!
//! A batch that fails is kept and tried again after [`Limits::retry_pause`], with the lines that
//! arrived meanwhile queued behind it, so no line a second try would save is dropped and the order
//! never changes. Only these lose a line, and each is logged with how many:
//!
//! * the queue is full (above): the new line is not queued;
//! * the job ended and the database is locked by another connection: the job's end waits for the
//!   writer at most [`Limits::flush`], plus the attempt that was running, and the lines left are
//!   lost;
//! * the job ended and the database refuses for any other reason (a file that can't be written, a
//!   full disk, a library folder that is gone): the batch gets one last attempt that starts after
//!   the job's end, and its lines are lost with the reason in the log. Nothing the job's end waits
//!   for will change that.
//!
//! While the worker still runs every failed batch is tried again, whatever the error: nothing
//! waits for the writer then.
//!
//! The job's last row is written after [`LineWriter::finish`] returns, so no stored line comes
//! after it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::job_rows::JobRows;
use crate::log::{Level, LogWriter};

/// How the writer behaves when the database doesn't answer.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long the job's end waits for lines that are still not stored, when the database is
    /// locked by another connection.
    pub flush: Duration,
    /// The wait before a failed batch is tried again.
    pub retry_pause: Duration,
    /// The most lines queued and not stored; a line past it is not stored.
    pub max_backlog: usize,
    /// The most bytes of line text queued and not stored; a line past it is not stored.
    pub max_bytes: usize,
    /// The most lines in one transaction.
    pub batch: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            flush: Duration::from_secs(30),
            retry_pause: Duration::from_millis(100),
            max_backlog: 50_000,
            max_bytes: 64 * 1024 * 1024,
            batch: 256,
        }
    }
}

/// What became of a job's lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stored {
    pub stored: usize,
    pub lost: usize,
}

struct Shared {
    /// Lines queued and not yet stored.
    backlog: AtomicUsize,
    /// The bytes of those lines.
    bytes: AtomicUsize,
    /// Lines [`LineWriter::push`] refused for a full queue.
    refused: AtomicUsize,
    /// Set by [`LineWriter::finish`]: the job is over and the clock of [`Limits::flush`] runs.
    closing: AtomicBool,
}

/// The queue of one job's lines and the thread that stores them.
pub struct LineWriter {
    send: Option<Sender<String>>,
    thread: Option<JoinHandle<Stored>>,
    shared: Arc<Shared>,
    max_backlog: usize,
    max_bytes: usize,
    log: Arc<LogWriter>,
    job: String,
}

impl LineWriter {
    /// Starts the writer of `job`'s lines in the library `root`. A thread that can't be started
    /// leaves a writer that stores nothing and says so in the log: the job still runs.
    pub fn start(
        rows: JobRows,
        root: PathBuf,
        job: String,
        log: Arc<LogWriter>,
        limits: Limits,
    ) -> LineWriter {
        let (send, receive) = channel();
        let shared = Arc::new(Shared {
            backlog: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            closing: AtomicBool::new(false),
        });
        let work = Work {
            rows,
            root,
            job: job.clone(),
            log: log.clone(),
            limits,
            shared: shared.clone(),
            receive,
        };
        let thread = std::thread::Builder::new()
            .name(format!("job-lines-{job}"))
            .spawn(move || work.run());
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                log.log(
                    Level::Warn,
                    "jobs",
                    &format!("could not start the line writer of job {job}: {error}"),
                );
                None
            }
        };
        LineWriter {
            send: Some(send),
            thread,
            shared,
            max_backlog: limits.max_backlog,
            max_bytes: limits.max_bytes,
            log,
            job,
        }
    }

    /// Queues one line to be stored, and returns at once whatever the database is doing. One
    /// thread pushes at a time.
    pub fn push(&self, line: &str) {
        let shared = &self.shared;
        let room = self
            .max_bytes
            .saturating_sub(shared.bytes.load(Ordering::Relaxed));
        if self.thread.is_none()
            || shared.backlog.load(Ordering::Relaxed) >= self.max_backlog
            || line.len() > room
        {
            shared.refused.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(send) = &self.send else { return };
        shared.backlog.fetch_add(1, Ordering::Relaxed);
        shared.bytes.fetch_add(line.len(), Ordering::Relaxed);
        if send.send(line.to_string()).is_err() {
            shared.backlog.fetch_sub(1, Ordering::Relaxed);
            shared.bytes.fetch_sub(line.len(), Ordering::Relaxed);
            shared.refused.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ends the queue and waits for the writer to store what is left: for at most
    /// [`Limits::flush`] and the attempt that is running while the database is locked, and one
    /// last attempt for any other failure. Says how many lines were stored and how
    /// many were lost; a loss is logged.
    pub fn finish(mut self) -> Stored {
        self.close()
    }

    fn close(&mut self) -> Stored {
        self.shared.closing.store(true, Ordering::SeqCst);
        drop(self.send.take());
        let mut done = match self.thread.take().map(JoinHandle::join) {
            Some(Ok(done)) => done,
            Some(Err(_)) => {
                self.log.log(
                    Level::Warn,
                    "jobs",
                    &format!("the line writer of job {} stopped unexpectedly", self.job),
                );
                Stored {
                    stored: 0,
                    lost: self.shared.backlog.load(Ordering::Relaxed),
                }
            }
            None => Stored { stored: 0, lost: 0 },
        };
        done.lost += self.shared.refused.load(Ordering::Relaxed);
        if done.lost > 0 {
            self.log.log(
                Level::Warn,
                "jobs",
                &format!(
                    "{} lines of job {} could not be stored in its library's database",
                    done.lost, self.job
                ),
            );
        }
        done
    }
}

impl Drop for LineWriter {
    /// A job that ended without calling [`LineWriter::finish`] (a panic) still has its queue
    /// stored, within the same limit.
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.close();
        }
    }
}

struct Work {
    rows: JobRows,
    root: PathBuf,
    job: String,
    log: Arc<LogWriter>,
    limits: Limits,
    shared: Arc<Shared>,
    receive: Receiver<String>,
}

impl Work {
    fn run(self) -> Stored {
        let mut pending: Vec<String> = Vec::new();
        let mut stored = 0;
        let mut lost = 0;
        let mut told = false;
        let mut give_up_at: Option<Instant> = None;
        loop {
            if pending.is_empty() {
                match self.receive.recv() {
                    Ok(line) => pending.push(line),
                    Err(_) => break,
                }
            }
            while pending.len() < self.limits.batch {
                match self.receive.try_recv() {
                    Ok(line) => pending.push(line),
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            let refs: Vec<&str> = pending.iter().map(String::as_str).collect();
            let job_was_over = self.shared.closing.load(Ordering::SeqCst);
            match self.rows.try_append_events(&self.root, &self.job, &refs) {
                Ok(()) => {
                    stored += pending.len();
                    let bytes: usize = pending.iter().map(String::len).sum();
                    self.shared
                        .backlog
                        .fetch_sub(pending.len(), Ordering::Relaxed);
                    self.shared.bytes.fetch_sub(bytes, Ordering::Relaxed);
                    pending.clear();
                }
                Err(failure) => {
                    let error = failure.error;
                    if !told {
                        told = true;
                        self.log.log(
                            Level::Warn,
                            "jobs",
                            &format!(
                                "could not store the lines of job {}: {error}; trying again",
                                self.job
                            ),
                        );
                    }
                    if self.shared.closing.load(Ordering::SeqCst) && give_up_at.is_none() {
                        give_up_at = Some(Instant::now() + self.limits.flush);
                    }
                    // Only a lock another connection holds goes away by itself. Once the job is
                    // over, an attempt that began after its end is the last one for any other
                    // error.
                    let hopeless = (job_was_over && !failure.locked)
                        || give_up_at.is_some_and(|at| Instant::now() >= at);
                    if hopeless {
                        // What is queued behind the batch is lost with it. The writer ends, so
                        // nothing counts what is left.
                        let given_up = pending.len() + self.receive.try_iter().count();
                        self.log.log(
                            Level::Warn,
                            "jobs",
                            &format!(
                                "the last {given_up} lines of job {} are lost: {error}",
                                self.job
                            ),
                        );
                        lost += given_up;
                        pending.clear();
                        break;
                    }
                    std::thread::sleep(self.limits.retry_pause);
                }
            }
        }
        Stored { stored, lost }
    }
}
