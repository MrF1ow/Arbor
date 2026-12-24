//! The persistent `serve` worker: one Python process that answers the six short commands
//! (`library-show`, `study-progress`, `study-plan`, `append-card`, `list-models`, `sync --show`)
//! so each of them doesn't pay for Python starting. Requests are lines of JSON on its input and
//! answers are lines of JSON on its output, matched by an id; it answers one at a time.
//!
//! Ported from v0.6.3's `worker_pool.rs`. What happens when things go wrong, as v0.6.3 had it:
//!
//! * A request that is a write (`append-card`, `study-progress` `grade` and `quiz`) is never sent
//!   twice. A read whose server died or was killed under it is sent once more, to a new server.
//! * When one request runs past its deadline the server is killed, because it answers one request
//!   at a time and can't be told to stop. Every other request waiting on that server then gets
//!   "worker server timed out" (v0.6.3 sometimes gave "worker server exited" instead, by which
//!   thread was quicker; they are told first here). A read among them is retried once; a
//!   write is not, and is reported as failed **though it may have been done**: the server may
//!   have run it before it was killed. That is v0.6.3's choice and it is kept.
//! * A write that fails to reach the server at all ("worker serve write failed") is reported as
//!   that and not retried, a read too: the server was not found lost by it (see below). The next
//!   call finds the dead server and starts a new one.
//!
//! What decides a second try of a read is whether the server was lost: it ended, was stopped on a
//! timeout, or printed what is not an answer ([`Unanswered::server_lost`], set where each of
//! those is noticed). v0.6.3 looked for the words "worker server" in the error text; the
//! failures it retried are the same, but a healthy server's own answer that holds those words is
//! not a lost server, and is not sent again.
//!
//! Two races v0.6.3 had are closed here, with the same outcomes for the callers: a request is
//! always written to the server whose table it was entered in (it could be entered in one
//! server's and written to the next one's), and a retry stops the server it failed on only if
//! that server is still the current one (it could stop a healthy new one other callers use).
//!
//! A request is not written by the caller. Each server has one writer thread, fed through a
//! channel, so a caller only queues its line and its deadline covers the write too: a server
//! that stops reading, with a request bigger than the pipe in the writer's hands, holds back
//! that thread and no caller (the one whose line it is runs out of time, and killing the server
//! ends the write). A write that fails is reported to the request that was being written as
//! v0.6.3 worded it ("worker serve write failed: …") and is not retried; the requests queued
//! behind it are told "worker server exited", as the callers of a dead server always were. A
//! request whose caller has given up is not written.
//!
//! The reader of the server's output ends when the server's pipe closes, which a shutdown does
//! by killing the group; it holds nothing but its own tables, so one left behind by a pipe held
//! open elsewhere is harmless and ends by itself. The writer ends when its server is let go: its
//! channel closes then, or its write fails once the server has been killed.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::parse::parse_worker_json_output;
use super::rules::{serve_request_is_write, sub_command};
use crate::process::{Group, Started};

#[derive(Clone, Deserialize)]
struct ServeResponse {
    id: u64,
    exit: i32,
    stdout: String,
    stderr: String,
}

/// The sizes of what the worker printed, not the text: it may hold what a provider answered.
impl std::fmt::Debug for ServeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeResponse")
            .field("id", &self.id)
            .field("exit", &self.exit)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

/// Why a request got no answer from the server, and whether the server is the reason.
#[derive(Clone, Debug)]
struct Unanswered {
    message: String,
    /// The server was lost (it ended, was stopped, or spoke nonsense), so a read may be sent to a
    /// new one. False for a request that failed on a server that is still there.
    server_lost: bool,
}

impl Unanswered {
    fn lost(message: impl Into<String>) -> Unanswered {
        Unanswered {
            message: message.into(),
            server_lost: true,
        }
    }

    fn kept(message: impl Into<String>) -> Unanswered {
        Unanswered {
            message: message.into(),
            server_lost: false,
        }
    }
}

type Pending = Arc<Mutex<HashMap<u64, Sender<Result<ServeResponse, Unanswered>>>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// One request's line, for the writer thread of its server.
struct WriteJob {
    id: u64,
    /// The request as JSON, and the line end.
    line: Vec<u8>,
    /// Set by the caller once it has no use for the answer: the line is then not written.
    abandoned: Arc<AtomicBool>,
}

struct Server {
    id: u64,
    group: Mutex<Group>,
    /// Where a caller queues its line; the writer thread writes it.
    writer: Sender<WriteJob>,
    pending: Pending,
    dead: Arc<AtomicBool>,
    /// Set by [`Server::stop`], so a write that fails because the server was killed on purpose is
    /// not reported as a failed write.
    stopped: Arc<AtomicBool>,
}

impl Server {
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.dead.store(true, Ordering::SeqCst);
        let mut group = lock(&self.group);
        let _ = group.kill_and_wait();
    }
}

/// The writer thread of one server: writes each line queued for it, in order, and ends when every
/// sender of its channel is gone. A line is never written once the server is known dead, or its
/// caller has given up; a write that fails marks the server dead (a part of a line may be in its
/// pipe, so nothing more may follow) and tells the request, in v0.6.3's words, and those behind
/// it that the server exited.
fn write_jobs<W: Write>(
    out: &mut W,
    jobs: &Receiver<WriteJob>,
    pending: &Pending,
    dead: &AtomicBool,
    stopped: &AtomicBool,
) {
    for job in jobs.iter() {
        if job.abandoned.load(Ordering::SeqCst) {
            continue;
        }
        if dead.load(Ordering::SeqCst) {
            tell(pending, job.id, Unanswered::lost("worker server exited"));
            continue;
        }
        let wrote = out
            .write_all(&job.line)
            .map_err(|e| format!("worker serve write failed: {e}"))
            .and_then(|()| {
                out.flush()
                    .map_err(|e| format!("worker serve flush failed: {e}"))
            });
        if let Err(message) = wrote {
            dead.store(true, Ordering::SeqCst);
            if stopped.load(Ordering::SeqCst) {
                tell(pending, job.id, Unanswered::lost("worker server exited"));
            } else {
                tell(pending, job.id, Unanswered::kept(message));
            }
        }
    }
}

/// Fails request `id`, if it is still waiting.
fn tell(pending: &Pending, id: u64, why: Unanswered) {
    if let Some(tx) = lock(pending).remove(&id) {
        let _ = tx.send(Err(why));
    }
}

/// What a request came to.
#[derive(Debug)]
pub enum Reply {
    /// The worker's JSON answer.
    Json(Value),
    /// The server said it doesn't serve this command (exit 64): run it as a one-shot process.
    NotServed,
}

/// Marks a request as given up on when its caller leaves, however it leaves, so a line that is
/// still queued is not written for nobody.
struct GivesUp(Arc<AtomicBool>);

impl Drop for GivesUp {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// How a request failed, and on which server.
struct Failure {
    message: String,
    server: Option<u64>,
    /// The server was lost, so a read is sent once more, to a new one. Set where the failure is
    /// made, never from its text.
    server_lost: bool,
}

impl Failure {
    /// A failure that leaves the server as it was.
    fn new(message: impl Into<String>, server: Option<u64>) -> Failure {
        Failure {
            message: message.into(),
            server,
            server_lost: false,
        }
    }

    /// A failure because the server was lost.
    fn lost(message: impl Into<String>, server: Option<u64>) -> Failure {
        Failure {
            server_lost: true,
            ..Failure::new(message, server)
        }
    }
}

/// Starts the `serve` process; its error text goes to the caller as it is.
pub type Launch<'a> = &'a dyn Fn() -> Result<Started, String>;

#[derive(Default)]
pub struct WorkerPool {
    inner: Mutex<Option<Arc<Server>>>,
    next_id: AtomicU64,
    next_server: AtomicU64,
    closed: AtomicBool,
}

impl WorkerPool {
    pub fn new() -> WorkerPool {
        WorkerPool {
            inner: Mutex::new(None),
            next_id: AtomicU64::new(1),
            next_server: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        }
    }

    /// Whether a server process is held, running or not yet noticed to have ended.
    pub fn has_server(&self) -> bool {
        lock(&self.inner).is_some()
    }

    /// Stops the server and refuses every later request. No process is left running.
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let taken = lock(&self.inner).take();
        if let Some(server) = taken {
            server.stop();
        }
    }

    /// Starts the server now if there is none, so the first request doesn't wait for Python.
    pub fn warm(&self, launch: Launch<'_>) -> Result<(), String> {
        self.ensure_server(launch).map(|_| ())
    }

    fn ensure_server(&self, launch: Launch<'_>) -> Result<Arc<Server>, String> {
        let mut guard = lock(&self.inner);
        if self.closed.load(Ordering::SeqCst) {
            return Err("worker pool shut down".to_string());
        }
        if let Some(server) = guard.as_ref() {
            if !server.dead.load(Ordering::SeqCst) {
                return Ok(Arc::clone(server));
            }
        }
        if let Some(old) = guard.take() {
            old.stop();
        }
        let server = Arc::new(self.spawn_server(launch)?);
        *guard = Some(Arc::clone(&server));
        Ok(server)
    }

    fn spawn_server(&self, launch: Launch<'_>) -> Result<Server, String> {
        let started = launch()?;
        let Started {
            group,
            stdin,
            stdout,
            stderr,
            ..
        } = started;
        let mut stdin = stdin.ok_or_else(|| "worker serve stdin unavailable".to_string())?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let dead = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        {
            let pending = Arc::clone(&pending);
            let dead = Arc::clone(&dead);
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let parsed: ServeResponse = match serde_json::from_str(trimmed) {
                        Ok(value) => value,
                        Err(err) => {
                            dead.store(true, Ordering::SeqCst);
                            fail_all_pending(
                                &pending,
                                Unanswered::lost(format!("worker server parse error: {err}")),
                            );
                            break;
                        }
                    };
                    let tx = lock(&pending).remove(&parsed.id);
                    if let Some(tx) = tx {
                        let _ = tx.send(Ok(parsed));
                    }
                }
                dead.store(true, Ordering::SeqCst);
                fail_all_pending(&pending, Unanswered::lost("worker server exited"));
            });
        }
        // Nothing reads the server's standard error: drain it so a chatty server never blocks.
        thread::spawn(move || {
            let _ = std::io::copy(&mut BufReader::new(stderr), &mut std::io::sink());
        });
        let (writer, jobs) = mpsc::channel();
        {
            let pending = Arc::clone(&pending);
            let dead = Arc::clone(&dead);
            let stopped = Arc::clone(&stopped);
            thread::spawn(move || write_jobs(&mut stdin, &jobs, &pending, &dead, &stopped));
        }
        Ok(Server {
            id: self.next_server.fetch_add(1, Ordering::SeqCst),
            group: Mutex::new(group),
            writer,
            pending,
            dead,
            stopped,
        })
    }

    /// Takes `server` out of the pool if it is still the current one, and hands it back to be
    /// stopped by the caller.
    fn take_server(&self, server: Option<u64>) -> Option<Arc<Server>> {
        let mut guard = lock(&self.inner);
        match guard.as_ref() {
            Some(current) if server.is_none_or(|id| id == current.id) => guard.take(),
            _ => None,
        }
    }

    /// Stops `server` if it is still the current one.
    fn drop_server(&self, server: Option<u64>) {
        if let Some(server) = self.take_server(server) {
            server.stop();
        }
    }

    /// Sends one request and waits up to `deadline` for its answer.
    pub fn request(
        &self,
        launch: Launch<'_>,
        sub_args: &[String],
        env: &HashMap<String, String>,
        deadline: Duration,
    ) -> Result<Reply, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("worker pool shut down".to_string());
        }
        let allow_retry = !serve_request_is_write(sub_args);
        for attempt in 0..2 {
            match self.request_once(launch, sub_args, env, deadline) {
                Ok(reply) => return Ok(reply),
                Err(failure) if allow_retry && attempt == 0 && failure.server_lost => {
                    self.drop_server(failure.server);
                }
                Err(failure) => return Err(failure.message),
            }
        }
        Err("worker server request failed".to_string())
    }

    fn request_once(
        &self,
        launch: Launch<'_>,
        sub_args: &[String],
        env: &HashMap<String, String>,
        deadline: Duration,
    ) -> Result<Reply, Failure> {
        let server = self
            .ensure_server(launch)
            .map_err(|message| Failure::new(message, None))?;
        let on = Some(server.id);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = lock(&server.pending);
            if server.dead.load(Ordering::SeqCst) {
                return Err(Failure::lost("worker server exited", on));
            }
            pending.insert(id, tx);
        }
        let payload = serde_json::to_string(&serde_json::json!({
            "id": id,
            "argv": sub_args,
            "env": env,
        }))
        .map_err(|e| Failure::new(format!("worker serve request encode failed: {e}"), on))?;
        // The deadline runs from here: the line may wait for the writer, and the write may take
        // as long as the server leaves it.
        let started = Instant::now();
        let abandoned = Arc::new(AtomicBool::new(false));
        let _gives_up = GivesUp(Arc::clone(&abandoned));
        let mut line = payload.into_bytes();
        line.push(b'\n');
        let job = WriteJob {
            id,
            line,
            abandoned,
        };
        if server.writer.send(job).is_err() {
            // The writer has ended, which it does only once the server is let go.
            lock(&server.pending).remove(&id);
            return Err(Failure::lost("worker server exited", on));
        }

        match rx.recv_timeout(deadline) {
            Ok(Ok(response)) => {
                if response.exit == 64 {
                    return Ok(Reply::NotServed);
                }
                let exit_code = if response.exit == 0 {
                    None
                } else {
                    Some(response.exit)
                };
                parse_worker_json_output(&response.stdout, &response.stderr, exit_code)
                    .map(Reply::Json)
                    .map_err(|message| Failure::new(message, on))
            }
            Ok(Err(why)) => Err(Failure {
                message: why.message,
                server: on,
                server_lost: why.server_lost,
            }),
            Err(RecvTimeoutError::Timeout) => {
                // The others waiting on this server are told why before it is killed: killing
                // it first lets the reader of its output tell them "exited" instead, and which of
                // the two they got was down to which thread was quicker.
                let taken = self.take_server(on);
                fail_all_pending(&server.pending, Unanswered::lost("worker server timed out"));
                if let Some(taken) = taken {
                    taken.stop();
                }
                let secs = deadline.as_secs();
                let sub = sub_command(sub_args);
                Err(Failure::new(
                    format!(
                        "worker timed out after {secs}s: {sub} ({}ms elapsed)",
                        started.elapsed().as_millis()
                    ),
                    on,
                ))
            }
            Err(RecvTimeoutError::Disconnected) => Err(Failure::lost("worker server exited", on)),
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn fail_all_pending(pending: &Pending, why: Unanswered) {
    let mut map = lock(pending);
    for (_, tx) in map.drain() {
        let _ = tx.send(Err(why.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Command;

    /// A "server" that does nothing: it is only here to be a process the pool holds.
    fn launch_idle() -> Result<Started, String> {
        Command::new("cat")
            .stdin_pipe()
            .start()
            .map_err(|e| e.to_string())
    }

    fn current(pool: &WorkerPool) -> Arc<Server> {
        lock(&pool.inner).clone().expect("a server is held")
    }

    #[test]
    fn the_debug_text_of_an_answer_shows_the_sizes_and_not_what_the_worker_printed() {
        let answer = ServeResponse {
            id: 4,
            exit: 0,
            stdout: "an-answer-4f2a".to_string(),
            stderr: "a-complaint-8b1c".to_string(),
        };
        let shown = format!("{answer:?}");
        assert!(!shown.contains("an-answer-4f2a") && !shown.contains("a-complaint-8b1c"));
        assert!(shown.contains("14") && shown.contains("16"), "{shown}");
    }

    /// Two callers whose request failed on the same server both go to stop it. The second must
    /// not stop the new one the first caller's retry started.
    #[test]
    fn a_retry_stops_the_server_it_failed_on_only_while_that_server_is_the_current_one() {
        let pool = WorkerPool::new();
        pool.warm(&launch_idle).unwrap();
        let first = current(&pool);
        pool.drop_server(Some(first.id));
        assert!(!pool.has_server());
        pool.warm(&launch_idle).unwrap();
        let second = current(&pool);
        assert_ne!(first.id, second.id);
        pool.drop_server(Some(first.id));
        assert!(pool.has_server(), "the stale id left the new server alone");
        assert!(
            lock(&second.group).try_wait().unwrap().is_none(),
            "still running"
        );
        pool.drop_server(Some(second.id));
        assert!(!pool.has_server());
        assert!(
            lock(&second.group).try_wait().unwrap().is_some(),
            "now stopped"
        );
    }

    #[test]
    fn dropping_with_no_server_named_stops_whichever_is_current() {
        let pool = WorkerPool::new();
        pool.warm(&launch_idle).unwrap();
        let server = current(&pool);
        pool.drop_server(None);
        assert!(!pool.has_server());
        assert!(lock(&server.group).try_wait().unwrap().is_some());
    }

    #[test]
    fn a_pool_that_is_dropped_leaves_no_server() {
        let pool = WorkerPool::new();
        pool.warm(&launch_idle).unwrap();
        let server = current(&pool);
        drop(pool);
        assert!(lock(&server.group).try_wait().unwrap().is_some());
    }

    // --- the writer thread's loop, with writers that fail as a test says ---------------------

    /// Keeps what it is given; fails at the call number it was told to (counted from 1), as a
    /// pipe whose reader has gone does, after taking `taken` bytes of that call.
    struct Pipe {
        got: Arc<Mutex<Vec<u8>>>,
        calls: usize,
        fails_at: Option<usize>,
        flush_fails: bool,
        taken: usize,
    }

    impl Pipe {
        fn new(fails_at: Option<usize>) -> (Pipe, Arc<Mutex<Vec<u8>>>) {
            let got = Arc::new(Mutex::new(Vec::new()));
            let pipe = Pipe {
                got: Arc::clone(&got),
                calls: 0,
                fails_at,
                flush_fails: false,
                taken: 0,
            };
            (pipe, got)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.fails_at == Some(self.calls) {
                let part = bytes.len().min(self.taken);
                lock(&self.got).extend_from_slice(&bytes[..part]);
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            lock(&self.got).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.flush_fails {
                return Err(std::io::Error::other("flush went wrong"));
            }
            Ok(())
        }
    }

    type Answer = mpsc::Receiver<Result<ServeResponse, Unanswered>>;

    /// Queues the lines `texts` as requests 1, 2, ... that wait for an answer, and runs the
    /// writer over them on `out` to the end of the queue.
    fn run_writer(
        texts: &[&str],
        out: &mut Pipe,
        dead: bool,
        stopped: bool,
        gave_up: &[u64],
    ) -> (Vec<Answer>, Pending, Arc<AtomicBool>) {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (writer, jobs) = mpsc::channel();
        let mut answers = Vec::new();
        for (n, text) in texts.iter().enumerate() {
            let id = n as u64 + 1;
            let (tx, rx) = mpsc::channel();
            lock(&pending).insert(id, tx);
            answers.push(rx);
            writer
                .send(WriteJob {
                    id,
                    line: format!("{text}\n").into_bytes(),
                    abandoned: Arc::new(AtomicBool::new(gave_up.contains(&id))),
                })
                .unwrap();
        }
        drop(writer);
        let dead = Arc::new(AtomicBool::new(dead));
        write_jobs(out, &jobs, &pending, &dead, &AtomicBool::new(stopped));
        (answers, pending, dead)
    }

    fn told(answer: &Answer) -> Option<String> {
        match answer.try_recv() {
            Ok(Err(why)) => Some(why.message),
            Ok(Ok(_)) => Some("an answer".to_string()),
            Err(_) => None,
        }
    }

    /// What a request was told and whether that says the server was lost.
    fn told_why(answer: &Answer) -> Option<(String, bool)> {
        match answer.try_recv() {
            Ok(Err(why)) => Some((why.message, why.server_lost)),
            _ => None,
        }
    }

    #[test]
    fn lines_are_written_whole_in_the_order_they_were_queued_and_nobody_is_told_anything() {
        let (mut out, got) = Pipe::new(None);
        let (answers, pending, dead) =
            run_writer(&["one", "two", "three"], &mut out, false, false, &[]);
        assert_eq!(*lock(&got), b"one\ntwo\nthree\n");
        assert!(answers.iter().all(|a| told(a).is_none()));
        assert_eq!(lock(&pending).len(), 3, "they wait for the server's answer");
        assert!(!dead.load(Ordering::SeqCst));
    }

    #[test]
    fn a_caller_that_leaves_marks_its_request_as_given_up_however_it_leaves() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let _gives_up = GivesUp(Arc::clone(&flag));
            assert!(!flag.load(Ordering::SeqCst));
        }
        assert!(flag.load(Ordering::SeqCst));
        // By a panic too.
        let flag = Arc::new(AtomicBool::new(false));
        let held = Arc::clone(&flag);
        let _ = std::thread::spawn(move || {
            let _gives_up = GivesUp(held);
            panic!("a caller died");
        })
        .join();
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn a_request_whose_caller_gave_up_is_not_written() {
        let (mut out, got) = Pipe::new(None);
        let (_, _, _) = run_writer(&["one", "two", "three"], &mut out, false, false, &[2]);
        assert_eq!(*lock(&got), b"one\nthree\n");
    }

    #[test]
    fn a_line_is_not_written_to_a_server_known_to_be_dead() {
        let (mut out, got) = Pipe::new(None);
        let (answers, _, _) = run_writer(&["one", "two"], &mut out, true, false, &[]);
        assert!(lock(&got).is_empty());
        for answer in &answers {
            assert_eq!(
                told_why(answer),
                Some(("worker server exited".to_string(), true))
            );
        }
    }

    #[test]
    fn a_write_that_fails_is_told_in_v063s_words_and_the_ones_behind_it_that_the_server_exited() {
        let (mut out, got) = Pipe::new(Some(2));
        out.taken = 2;
        let (answers, pending, dead) = run_writer(
            &["one", "two", "three", "four"],
            &mut out,
            false,
            false,
            &[],
        );
        // The first went; part of the second did, and nothing followed it.
        assert_eq!(*lock(&got), b"one\ntw");
        assert!(told(&answers[0]).is_none());
        // The failed write is not a lost server (it is not retried); those behind it are.
        assert_eq!(
            told_why(&answers[1]),
            Some(("worker serve write failed: broken pipe".to_string(), false))
        );
        assert_eq!(
            told_why(&answers[2]),
            Some(("worker server exited".to_string(), true))
        );
        assert_eq!(
            told_why(&answers[3]),
            Some(("worker server exited".to_string(), true))
        );
        assert!(dead.load(Ordering::SeqCst), "the server takes no more");
        assert_eq!(
            lock(&pending).len(),
            1,
            "only the first still waits for an answer"
        );
    }

    #[test]
    fn a_flush_that_fails_is_told_in_v063s_words() {
        let (mut out, _) = Pipe::new(None);
        out.flush_fails = true;
        let (answers, _, _) = run_writer(&["one"], &mut out, false, false, &[]);
        assert_eq!(
            told_why(&answers[0]),
            Some((
                "worker serve flush failed: flush went wrong".to_string(),
                false
            ))
        );
    }

    /// A server stopped on purpose, with a write in the pipe that then fails, did not fail to
    /// write: it was stopped.
    #[test]
    fn a_write_that_fails_because_the_server_was_stopped_says_the_server_exited() {
        let (mut out, _) = Pipe::new(Some(1));
        let (answers, _, _) = run_writer(&["one"], &mut out, false, true, &[]);
        assert_eq!(
            told_why(&answers[0]),
            Some(("worker server exited".to_string(), true))
        );
    }
}
