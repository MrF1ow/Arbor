//! Where an api call runs: on one of four shared threads, in the order the calls came, or on a
//! thread of its own.
//!
//! The short calls share [`POOL_SIZE`] threads and queue behind one another in the order they were
//! made. The calls that must never wait for them (the stops and the dictation calls), and the ones
//! that run `git` over the network, start a child process or may take 20 s or more, each get a
//! thread to themselves, with no cap but the per-library locks. Which call is which is the one
//! table of the api module; this module only runs what it is handed on the thread it is told.
//!
//! # A call on the pool does not wait for another call on the pool
//!
//! The four threads are all there is, so four calls that each wait for another pool call can fill
//! the pool with waiters and leave the calls they wait for in the queue for ever (a quit refuses
//! them, which frees the waiters, but until then nothing is answered). A call on the pool therefore
//! never waits for the answer of another call on the pool; one that must needs a thread of its
//! own, or does its work by calling the function the other call runs, not the call itself.
//!
//! A call is run by [`Calls::run`], which returns at once with a [`Call`]. The answer comes
//! through a channel, so a caller waits for it with [`Call::wait`] and never polls, and a caller
//! that has gone away (it dropped its [`Call`]) harms nobody: the answer is dropped.
//!
//! # Panics
//!
//! A panic in a call fails that call as `Io` "Internal error: <message>" (see
//! [`guard::catch_call`]) and is logged. What the call held is given back by the frames it
//! unwinds: its place in the pool is the worker's, which goes on to the next call; a library
//! command, a bridge slot and a job's place are guards that give themselves back when dropped.
//! Four panics in a row leave four working pool threads.
//!
//! # A thread that can't be made
//!
//! A call that needed a thread of its own and could not get one is answered, as `Io` with the
//! system's text, so its caller is not left waiting. The pool starts its threads as calls need
//! them, so a pool that can make none answers the call that found it so, and one that has some
//! lets them take the call.
//!
//! # The end
//!
//! A quit lets the calls that are at work go on until its grace ends ([`Calls::wait_idle`]): a
//! lecture that is half renamed is finished, as a job is. The ones that answer while Arbor quits
//! are lookups and stops, which it does not wait for. [`Calls::under_way`] is what counts a call.
//!
//! [`Calls::close`] answers every call that has not begun as `Busy` "Arbor is quitting." and ends
//! the pool's threads when they are idle. A call that has begun is not waited for: a call stuck
//! on a slow volume holds its thread until it returns, with no limit, as the ported code has none.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Builder;
use std::time::{Duration, Instant};

use crate::error::ApiError;
use crate::guard;
use crate::log::{Level, LogWriter};

/// How many threads the short calls share.
pub const POOL_SIZE: usize = 4;

/// What a call that arrives while Arbor quits is told.
pub const QUITTING: &str = "Arbor is quitting.";

/// Which thread a call runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thread {
    /// One of the pool's four, behind the calls made before it.
    Pool,
    /// A thread of its own.
    Own,
}

/// How a call is run: where, and whether a quit that has begun refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct How {
    pub thread: Thread,
    /// True for the lookups and stops that still answer while Arbor quits.
    pub answers_while_quitting: bool,
}

impl How {
    /// A short call: on the pool, refused while Arbor quits.
    pub const fn pool() -> How {
        How {
            thread: Thread::Pool,
            answers_while_quitting: false,
        }
    }

    /// A call of its own thread, refused while Arbor quits.
    pub const fn own() -> How {
        How {
            thread: Thread::Own,
            answers_while_quitting: false,
        }
    }

    /// The same call, answered while Arbor quits too.
    pub const fn answering_while_quitting(self) -> How {
        How {
            answers_while_quitting: true,
            ..self
        }
    }
}

/// The answer to a call that was made, to be waited for.
pub struct Call<T> {
    answer: Receiver<Result<T, ApiError>>,
}

impl<T> Call<T> {
    /// A call that is answered already.
    pub fn ready(result: Result<T, ApiError>) -> Call<T> {
        let (send, answer) = channel();
        let _ = send.send(result);
        Call { answer }
    }

    /// Waits for the answer. A call that ended with none (its closure was dropped unrun) is an
    /// error, never a wait for ever.
    pub fn wait(self) -> Result<T, ApiError> {
        self.answer.recv().unwrap_or_else(|_| {
            Err(ApiError::io(format!(
                "{}the call ended without an answer",
                guard::INTERNAL_ERROR
            )))
        })
    }

    /// Waits for the answer up to `limit`: `None` when it has not come.
    pub fn wait_timeout(&self, limit: Duration) -> Option<Result<T, ApiError>> {
        self.answer.recv_timeout(limit).ok()
    }
}

/// One call, waiting for a pool thread: how to run it, and how to answer it when it won't be.
struct Task {
    run: Box<dyn FnOnce() + Send>,
    refuse: Box<dyn FnOnce(ApiError) + Send>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Task>,
    /// Pool threads that exist.
    live: usize,
    /// Pool threads waiting for a call.
    idle: usize,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// The calls at work that a quit waits for, on the pool and on their own threads.
    at_work: Mutex<usize>,
    /// Rung when one of those ends.
    rested: Condvar,
    log: Arc<LogWriter>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        guard::lock(&self.state, &self.log, "the call pool")
    }
}

/// What makes a thread: given its name and what it runs, starts it, or says why it could not.
/// The system's makes a thread; a test's may refuse, which is what a machine out of threads does.
pub type Spawner = Arc<dyn Fn(String, Box<dyn FnOnce() + Send>) -> io::Result<()> + Send + Sync>;

fn system_spawner() -> Spawner {
    Arc::new(|name, body| Builder::new().name(name).spawn(body).map(drop))
}

/// A call at work, which a quit gives its grace. Dropping it says the work is over.
pub struct UnderWay(Arc<Shared>);

impl Drop for UnderWay {
    fn drop(&mut self) {
        *self.0.at_work.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.rested.notify_all();
    }
}

/// Runs calls. Clones share one pool.
#[derive(Clone)]
pub struct Calls {
    shared: Arc<Shared>,
    spawner: Spawner,
}

impl Calls {
    pub fn new(log: Arc<LogWriter>) -> Calls {
        Calls::with_spawner(log, system_spawner())
    }

    /// Calls whose threads are made by `spawner`.
    #[doc(hidden)]
    pub fn with_spawner(log: Arc<LogWriter>, spawner: Spawner) -> Calls {
        Calls {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                at_work: Mutex::new(0),
                rested: Condvar::new(),
                log,
            }),
            spawner,
        }
    }

    /// Runs `f`, a call named `name` (for the log), on the thread `thread` says. Returns at once.
    pub fn run<T: Send + 'static>(
        &self,
        thread: Thread,
        name: &str,
        f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
    ) -> Call<T> {
        let (send, answer) = channel();
        let log = self.shared.log.clone();
        let label = format!("running {name}");
        let refuse_to: Sender<Result<T, ApiError>> = send.clone();
        let run = Box::new(move || {
            let result = guard::catch_call(&log, &label, f);
            // A caller that has gone away is no one's concern.
            let _ = send.send(result);
        });
        let refuse = Box::new(move |error: ApiError| {
            let _ = refuse_to.send(Err(error));
        });
        match thread {
            Thread::Pool => self.pool(Task { run, refuse }),
            Thread::Own => self.own(name, Task { run, refuse }),
        }
        Call { answer }
    }

    fn own(&self, name: &str, task: Task) {
        let Task { run, refuse } = task;
        // The refusal is kept out of the closure, so a thread that can't be made can still answer.
        let refused = Arc::new(Mutex::new(Some(refuse)));
        let kept = refused.clone();
        let spawned = (self.spawner)(
            format!("arbor-call-{name}"),
            Box::new(move || {
                kept.lock().unwrap_or_else(|e| e.into_inner()).take();
                run();
            }),
        );
        if let Err(error) = spawned {
            self.shared.log.log(
                Level::Error,
                "calls",
                &format!("could not start a thread for {name}: {error}"),
            );
            let refuse = refused.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(refuse) = refuse {
                refuse(ApiError::io(format!(
                    "could not start a thread for {name}: {error}"
                )));
            }
        }
    }

    fn pool(&self, task: Task) {
        let mut state = self.shared.lock();
        if state.closed {
            drop(state);
            (task.refuse)(ApiError::busy(QUITTING));
            return;
        }
        state.queue.push_back(task);
        if state.queue.len() > state.idle && state.live < POOL_SIZE {
            state.live += 1;
            let shared = self.shared.clone();
            let number = state.live;
            let spawned = (self.spawner)(
                format!("arbor-pool-{number}"),
                Box::new(move || worker(&shared)),
            );
            if let Err(error) = spawned {
                state.live -= 1;
                self.shared.log.log(
                    Level::Error,
                    "calls",
                    &format!("could not start a pool thread: {error}"),
                );
                if state.live == 0 {
                    // No thread will ever take it: answer it here.
                    let stuck = state.queue.pop_back();
                    drop(state);
                    if let Some(task) = stuck {
                        (task.refuse)(ApiError::io(format!(
                            "could not start a thread for the call: {error}"
                        )));
                    }
                    return;
                }
            }
        }
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Counts a call as at work until the answer is dropped. Taken before the call looks whether
    /// Arbor is quitting: a quit that refuses new work and then waits either finds the call
    /// counted, or the call finds itself refused.
    pub fn under_way(&self) -> UnderWay {
        *self
            .shared
            .at_work
            .lock()
            .unwrap_or_else(|e| e.into_inner()) += 1;
        UnderWay(self.shared.clone())
    }

    /// Waits until no call is counted as at work, or `until`. True when none is.
    pub fn wait_idle(&self, until: Instant) -> bool {
        let shared = &self.shared;
        let mut at_work = shared.at_work.lock().unwrap_or_else(|e| e.into_inner());
        while *at_work > 0 {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return false;
            };
            at_work = shared
                .rested
                .wait_timeout(at_work, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Answers every call that has not begun as `Busy` "Arbor is quitting.", refuses the ones made
    /// from now on the same way, and has the pool's threads end once they are idle.
    pub fn close(&self) {
        let waiting: Vec<Task> = {
            let mut state = self.shared.lock();
            state.closed = true;
            state.queue.drain(..).collect()
        };
        for task in waiting {
            (task.refuse)(ApiError::busy(QUITTING));
        }
        self.shared.wake.notify_all();
    }

    /// How many pool threads exist: for a test of what a panic leaves.
    pub fn pool_threads(&self) -> usize {
        self.shared.lock().live
    }
}

/// A pool thread: takes the calls in order until the pool is closed.
fn worker(shared: &Arc<Shared>) {
    loop {
        let task = {
            let mut state = shared.lock();
            loop {
                if let Some(task) = state.queue.pop_front() {
                    break Some(task);
                }
                if state.closed {
                    break None;
                }
                state.idle += 1;
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
                state.idle -= 1;
            }
        };
        let Some(task) = task else { break };
        // The call catches its own panics; this one catches what a drop of its own leaves.
        guard::catch_event(&shared.log, "running a call on the pool", task.run);
    }
    shared.lock().live -= 1;
}
