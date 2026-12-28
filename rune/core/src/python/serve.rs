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
//!
//! A panic in the reader or in the writer is the server's end: the thread's own end is caught, the
//! server is marked dead, and every request that waits is answered "worker server exited", so none
//! waits out its deadline for a thread that is gone. The panic is logged, with the thread's name,
//! when the pool has a log ([`WorkerPool::set_log`], which the bridge does when it is connected).
//!
//! # A start, and the end of the pool
//!
//! A server is made by one start at a time (`starting`), and the caller that arrives meanwhile waits
//! for it and finds the server it made. Making the process can take as long as the system takes
//! (an exec from a volume that does not answer), so the lock that holds the server (`inner`) is
//! taken only for an instant, to look at the server, put one in or take it out, and never while a
//! server is made or stopped. [`WorkerPool::shutdown`] sets the closed flag and then takes only that
//! lock, so it never waits for a start, and no server outlives it, whichever comes first:
//!
//! * the start puts its server in `inner` after the shutdown took the lock: the closed flag was set
//!   before that, the start sees it under the same lock, and stops the server it made itself;
//! * the start put its server in before: the shutdown finds it there and stops it.
//!
//! The last handle's drop is the same call. A start holds a handle, so a drop never comes while one
//! is under way; it stops the server a start left.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::parse::parse_worker_json_output;
use super::rules::{serve_request_is_write, sub_command};
use crate::guard;
use crate::log::LogWriter;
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

/// The body of a server's writer thread: [`write_jobs`] to its end. A panic in it is the server's
/// end, as one in the reader is: it is logged (when there is a log), the server is marked dead and
/// every request that waits is told the server exited, those already queued for the writer
/// included.
fn serve_writer<W: Write>(
    out: &mut W,
    jobs: &Receiver<WriteJob>,
    pending: &Pending,
    dead: &AtomicBool,
    stopped: &AtomicBool,
    log: Option<&LogWriter>,
) {
    let write = || write_jobs(out, jobs, pending, dead, stopped);
    let panicked = match log {
        Some(log) => guard::catch(log, "writing to the serve worker", write).is_err(),
        None => std::panic::catch_unwind(std::panic::AssertUnwindSafe(write)).is_err(),
    };
    if panicked {
        dead.store(true, Ordering::SeqCst);
        fail_all_pending(pending, Unanswered::lost("worker server exited"));
    }
}

/// The body of a server's reader thread: matches each answer to its request until the server's
/// output ends. However it ends, a panic in it included (logged when there is a log), the server
/// is marked dead and every request that waits is answered.
fn serve_reader<R: Read>(output: R, pending: &Pending, dead: &AtomicBool, log: Option<&LogWriter>) {
    let read = || {
        for line in BufReader::new(output).lines() {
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
                        pending,
                        Unanswered::lost(format!("worker server parse error: {err}")),
                    );
                    break;
                }
            };
            let tx = lock(pending).remove(&parsed.id);
            if let Some(tx) = tx {
                let _ = tx.send(Ok(parsed));
            }
        }
    };
    match log {
        Some(log) => {
            let _ = guard::catch(log, "reading from the serve worker", read);
        }
        None => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
        }
    }
    dead.store(true, Ordering::SeqCst);
    fail_all_pending(pending, Unanswered::lost("worker server exited"));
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
    /// The server that is held. Taken for an instant at a time and never while a server is made or
    /// stopped, so that [`WorkerPool::shutdown`] never waits for a start.
    inner: Mutex<Option<Arc<Server>>>,
    /// Held by a start from before it looks at `inner` until its server is in it (or it has none),
    /// so that one start runs at a time. Nothing else takes it.
    starting: Mutex<()>,
    next_id: AtomicU64,
    next_server: AtomicU64,
    closed: AtomicBool,
    /// Where a panic of a server's reader or writer is logged, once the bridge has one.
    log: Mutex<Option<Arc<LogWriter>>>,
}

/// What a request is told when the pool has been shut down.
const SHUT_DOWN: &str = "worker pool shut down";

impl WorkerPool {
    pub fn new() -> WorkerPool {
        WorkerPool {
            inner: Mutex::new(None),
            starting: Mutex::new(()),
            next_id: AtomicU64::new(1),
            next_server: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            log: Mutex::new(None),
        }
    }

    /// Where the panic of a reader or writer thread, of a server started from now on, is logged.
    pub fn set_log(&self, log: Arc<LogWriter>) {
        *lock(&self.log) = Some(log);
    }

    /// Whether a server process is held, running or not yet noticed to have ended.
    pub fn has_server(&self) -> bool {
        lock(&self.inner).is_some()
    }

    /// Stops the server and refuses every later request. No process is left running: a start that
    /// is still making its server is not waited for, and stops that server itself once it has it
    /// (see the module's text).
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
        let _start = lock(&self.starting);
        if self.closed.load(Ordering::SeqCst) {
            return Err(SHUT_DOWN.to_string());
        }
        let old = {
            let mut held = lock(&self.inner);
            match held.as_ref() {
                Some(server) if !server.dead.load(Ordering::SeqCst) => {
                    return Ok(Arc::clone(server));
                }
                _ => held.take(),
            }
        };
        if let Some(old) = old {
            old.stop();
        }
        let server = Arc::new(self.spawn_server(launch)?);
        let mut held = lock(&self.inner);
        // Looked at under the lock a shutdown takes after it set the flag: either the shutdown
        // took the lock first, and the flag is seen here, or it comes after and finds the server.
        if self.closed.load(Ordering::SeqCst) {
            drop(held);
            server.stop();
            return Err(SHUT_DOWN.to_string());
        }
        *held = Some(Arc::clone(&server));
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
        let log = lock(&self.log).clone();
        {
            let (pending, dead, log) = (Arc::clone(&pending), Arc::clone(&dead), log.clone());
            thread::spawn(move || serve_reader(stdout, &pending, &dead, log.as_deref()));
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
            thread::spawn(move || {
                serve_writer(&mut stdin, &jobs, &pending, &dead, &stopped, log.as_deref())
            });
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
            return Err(SHUT_DOWN.to_string());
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

    // --- a shutdown and a start that is still making the server --------------------------------

    /// A launch that is held where the process is made, until the test lets it go (or six seconds
    /// have passed), and then starts an idle server and says which process that is.
    struct HeldLaunch {
        inside: mpsc::Receiver<()>,
        go: mpsc::Sender<()>,
        pid: Arc<Mutex<Option<u32>>>,
    }

    impl HeldLaunch {
        fn new() -> (
            HeldLaunch,
            impl Fn() -> Result<Started, String> + Send + Sync + 'static,
        ) {
            let (inside_tx, inside) = mpsc::channel();
            let (go, go_rx) = mpsc::channel::<()>();
            let pid = Arc::new(Mutex::new(None));
            let made = Arc::clone(&pid);
            let (inside_tx, go_rx) = (Mutex::new(inside_tx), Mutex::new(go_rx));
            let launch = move || {
                let _ = lock(&inside_tx).send(());
                let _ = lock(&go_rx).recv_timeout(Duration::from_secs(6));
                let started = launch_idle()?;
                *lock(&made) = Some(started.group.pid());
                Ok(started)
            };
            (HeldLaunch { inside, go, pid }, launch)
        }

        fn wait_inside(&self) {
            self.inside
                .recv_timeout(Duration::from_secs(60))
                .expect("the launch was never started");
        }

        fn release(&self) {
            let _ = self.go.send(());
        }

        /// Whether the process the launch made is gone: a probe with signal 0, which sends nothing.
        fn process_is_gone(&self) -> bool {
            let pid = lock(&self.pid).expect("the launch made its process");
            // SAFETY: signal 0 only asks whether the process exists.
            unsafe { libc::kill(pid as libc::pid_t, 0) != 0 }
        }
    }

    /// The server a start makes after the shutdown is stopped by that start, and the shutdown did
    /// not wait for it: it returns while the launch is still held.
    #[test]
    fn a_shutdown_does_not_wait_for_a_start_that_is_making_its_server_and_the_start_ends_its_server(
    ) {
        let pool = Arc::new(WorkerPool::new());
        let (held, launch) = HeldLaunch::new();
        let starter = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.warm(&launch))
        };
        held.wait_inside();

        let begun = Instant::now();
        pool.shutdown();
        let took = begun.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "the shutdown waited for the start: {took:?}"
        );
        assert!(!pool.has_server(), "no server is held yet");

        held.release();
        let started = starter.join().unwrap();
        assert_eq!(started.unwrap_err(), "worker pool shut down");
        assert!(!pool.has_server(), "the start did not keep its server");
        assert!(held.process_is_gone(), "the start ended the server it made");
    }

    /// The other order: the start has made its server and handed it out when the shutdown comes,
    /// and the shutdown stops what it finds.
    #[test]
    fn a_shutdown_after_a_start_stops_the_server_the_start_made() {
        let pool = WorkerPool::new();
        pool.warm(&launch_idle).unwrap();
        let server = current(&pool);
        pool.shutdown();
        assert!(!pool.has_server());
        assert!(lock(&server.group).try_wait().unwrap().is_some());
        let launches = std::sync::atomic::AtomicUsize::new(0);
        let counted = || {
            launches.fetch_add(1, Ordering::SeqCst);
            launch_idle()
        };
        assert_eq!(
            pool.warm(&counted).unwrap_err(),
            "worker pool shut down",
            "nothing starts after a shutdown"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 0, "no process was made");
    }

    /// A caller that waited for the start finds the pool shut down once the start is over, and
    /// starts nothing.
    #[test]
    fn a_caller_that_waited_for_the_start_finds_the_pool_shut_down() {
        let pool = Arc::new(WorkerPool::new());
        let (held, launch) = HeldLaunch::new();
        let first = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.warm(&launch))
        };
        held.wait_inside();
        let second = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.warm(&launch_idle))
        };
        pool.shutdown();
        held.release();
        assert_eq!(first.join().unwrap().unwrap_err(), "worker pool shut down");
        assert_eq!(second.join().unwrap().unwrap_err(), "worker pool shut down");
        assert!(!pool.has_server());
        assert!(held.process_is_gone());
    }

    /// The pool is dropped when the last handle goes, and a start holds a handle, so a drop never
    /// finds a start under way: it finds the server the start left, and stops it.
    #[test]
    fn the_last_handle_dropping_after_a_start_stops_the_server_the_start_left() {
        let pool = Arc::new(WorkerPool::new());
        let (held, launch) = HeldLaunch::new();
        let starter = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.warm(&launch))
        };
        held.wait_inside();
        // Not the last handle: the start holds the other one, and nothing is stopped.
        drop(pool);
        held.release();
        starter.join().unwrap().unwrap();
        assert!(
            held.process_is_gone(),
            "the last handle's drop stopped the server"
        );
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

    // --- a panic in the reader or the writer of a server -------------------------------------

    /// Keeps every line the log is given.
    struct Lines(Arc<Mutex<Vec<String>>>);

    impl crate::log::LogOutput for Lines {
        fn write_line(&mut self, line: &str) -> std::io::Result<()> {
            lock(&self.0).push(line.to_string());
            Ok(())
        }
    }

    fn a_log() -> (Arc<LogWriter>, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = LogWriter::with_output(
            Ok(Box::new(Lines(Arc::clone(&lines)))),
            "the test log",
            crate::log::Level::Info,
            Arc::new(crate::clock::SystemClock),
            Box::new(|_| {}),
        );
        (log, lines)
    }

    /// A pipe whose write panics, as any code that the writer runs may.
    struct PanickingPipe;

    impl Write for PanickingPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            panic!("the pipe's write panicked");
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A server's output whose read panics.
    struct PanickingOutput;

    impl Read for PanickingOutput {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("the output's read panicked");
        }
    }

    /// `texts` as requests 1, 2, ... that wait for an answer, and the writer's queue holding the
    /// lines of those in `queued`.
    fn waiting(texts: &[&str], queued: &[u64]) -> (Vec<Answer>, Pending, Receiver<WriteJob>) {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (writer, jobs) = mpsc::channel();
        let mut answers = Vec::new();
        for (n, text) in texts.iter().enumerate() {
            let id = n as u64 + 1;
            let (tx, rx) = mpsc::channel();
            lock(&pending).insert(id, tx);
            answers.push(rx);
            if queued.contains(&id) {
                writer
                    .send(WriteJob {
                        id,
                        line: format!("{text}\n").into_bytes(),
                        abandoned: Arc::new(AtomicBool::new(false)),
                    })
                    .unwrap();
            }
        }
        (answers, pending, jobs)
    }

    #[test]
    fn a_writer_that_panics_ends_its_server_and_answers_every_request_that_waits() {
        let (log, lines) = a_log();
        // Request 1 is being written when the panic comes, 2 is queued behind it, 3 was sent
        // and waits for its answer.
        let (answers, pending, jobs) = waiting(&["one", "two", "three"], &[1, 2]);
        let dead = AtomicBool::new(false);
        serve_writer(
            &mut PanickingPipe,
            &jobs,
            &pending,
            &dead,
            &AtomicBool::new(false),
            Some(&log),
        );
        assert!(dead.load(Ordering::SeqCst), "the server takes no more");
        for answer in &answers {
            assert_eq!(
                told_why(answer),
                Some(("worker server exited".to_string(), true))
            );
        }
        assert!(lock(&pending).is_empty());
        let lines = lock(&lines).join("\n");
        assert!(
            lines.contains("panicked while writing to the serve worker")
                && lines.contains("the pipe's write panicked"),
            "{lines}"
        );
    }

    #[test]
    fn a_writer_that_panics_with_no_log_still_ends_its_server_and_answers_every_request() {
        let (answers, pending, jobs) = waiting(&["one", "two"], &[1]);
        let dead = AtomicBool::new(false);
        serve_writer(
            &mut PanickingPipe,
            &jobs,
            &pending,
            &dead,
            &AtomicBool::new(false),
            None,
        );
        assert!(dead.load(Ordering::SeqCst));
        for answer in &answers {
            assert_eq!(
                told_why(answer),
                Some(("worker server exited".to_string(), true))
            );
        }
    }

    #[test]
    fn a_reader_that_panics_ends_its_server_and_answers_every_request_that_waits() {
        let (log, lines) = a_log();
        let (answers, pending, _jobs) = waiting(&["one", "two"], &[]);
        let dead = AtomicBool::new(false);
        serve_reader(PanickingOutput, &pending, &dead, Some(&log));
        assert!(dead.load(Ordering::SeqCst));
        for answer in &answers {
            assert_eq!(
                told_why(answer),
                Some(("worker server exited".to_string(), true))
            );
        }
        let lines = lock(&lines).join("\n");
        assert!(
            lines.contains("panicked while reading from the serve worker")
                && lines.contains("the output's read panicked"),
            "{lines}"
        );
    }

    #[test]
    fn a_reader_that_panics_with_no_log_still_ends_its_server_and_answers_every_request() {
        let (answers, pending, _jobs) = waiting(&["one"], &[]);
        let dead = AtomicBool::new(false);
        serve_reader(PanickingOutput, &pending, &dead, None);
        assert!(dead.load(Ordering::SeqCst));
        assert_eq!(
            told_why(&answers[0]),
            Some(("worker server exited".to_string(), true))
        );
    }

    #[test]
    fn a_reader_matches_answers_by_id_and_a_line_that_is_not_one_ends_the_server() {
        let (answers, pending, _jobs) = waiting(&["one", "two", "three"], &[]);
        let dead = AtomicBool::new(false);
        let output = b"{\"id\":2,\"exit\":0,\"stdout\":\"ok\",\"stderr\":\"\"}\nnot json\n";
        serve_reader(&output[..], &pending, &dead, None);
        assert!(
            matches!(answers[1].try_recv(), Ok(Ok(_))),
            "request 2 was answered"
        );
        assert!(dead.load(Ordering::SeqCst));
        let first = told_why(&answers[0]).expect("told");
        assert!(
            first.0.starts_with("worker server parse error"),
            "{first:?}"
        );
        assert!(first.1);
    }
}
