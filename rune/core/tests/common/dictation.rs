//! Stand-ins for what dictation needs from the system, so a test of the session never asks
//! macOS anything: a platform that records every question and answers (or holds) as the test
//! says, a UI thread of its own that the test can hold or make drop its work, and timers that
//! fire only when the test says.
//!
//! Every wait in a test is for an event or a state, with a deadline. What the stand-ins hold
//! open (a permission question, the setup of listening, the UI thread) is held with a gate the
//! test opens, never with a sleep.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use arbor_core::dictation::{
    Cleared, Declared, Ears, ListenError, Listening, OnMain, Parts, Permission, Platform, Timer,
    Timers,
};
use arbor_core::MainThread;

/// For a wait that must end.
pub const WAIT: Duration = Duration::from_secs(30);

/// What the platform was asked, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Declared,
    SpeechAsked,
    MicrophoneAsked,
    /// Listening was started: the setup began.
    Listen,
    /// The microphone was switched on, for the listening with this number.
    MicrophoneOn(usize),
    EndAudio(usize),
    LetGo(usize),
}

/// How the platform answers a permission question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// At once, in the call.
    Now(Permission),
    /// Never, until the test calls `answer`.
    Held,
}

/// How a listening setup ends.
#[derive(Clone, Debug)]
pub enum Setup {
    Works,
    Fails(&'static str, String),
}

/// What a held permission question calls when the test answers it.
type Answerer = Box<dyn FnOnce(Permission) + Send>;

/// What a listening setup calls on its ears before it returns.
type SetupHook = Arc<dyn Fn(&Arc<dyn Ears>) + Send + Sync>;

struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn new(open: bool) -> Gate {
        Gate {
            open: Mutex::new(open),
            changed: Condvar::new(),
        }
    }

    fn set(&self, open: bool) {
        *self.open.lock().unwrap() = open;
        self.changed.notify_all();
    }

    fn wait_open(&self) {
        let open = self.open.lock().unwrap();
        let (_open, timeout) = self
            .changed
            .wait_timeout_while(open, WAIT, |open| !*open)
            .unwrap();
        assert!(!timeout.timed_out(), "a gate of the stand-in never opened");
    }
}

struct State {
    declared: Mutex<Declared>,
    speech: Mutex<Answer>,
    microphone: Mutex<Answer>,
    held_speech: Mutex<VecDeque<Answerer>>,
    held_microphone: Mutex<VecDeque<Answerer>>,
    setup: Mutex<Setup>,
    /// Closed while a test wants the setup of listening to stop before the microphone's last
    /// look.
    listen_gate: Gate,
    /// How many setups are waiting at the gate.
    listen_waiting: AtomicUsize,
    calls: Mutex<Vec<(Call, ThreadId)>>,
    changed: Condvar,
    ears: Mutex<Vec<Arc<dyn Ears>>>,
    /// Each time a listening is set up, it calls its `Ears` with this before it returns, as a
    /// recogniser that answers at once does.
    during_setup: Mutex<Option<SetupHook>>,
}

/// A platform that records and answers as the test says.
#[derive(Clone)]
pub struct Standin {
    state: Arc<State>,
}

impl Standin {
    /// An app with both usage descriptions whose questions are answered yes at once, and whose
    /// listening starts.
    pub fn new() -> Standin {
        Standin {
            state: Arc::new(State {
                declared: Mutex::new(Declared {
                    speech: true,
                    microphone: true,
                }),
                speech: Mutex::new(Answer::Now(Permission::Granted)),
                microphone: Mutex::new(Answer::Now(Permission::Granted)),
                held_speech: Mutex::default(),
                held_microphone: Mutex::default(),
                setup: Mutex::new(Setup::Works),
                listen_gate: Gate::new(true),
                listen_waiting: AtomicUsize::new(0),
                calls: Mutex::default(),
                changed: Condvar::new(),
                ears: Mutex::default(),
                during_setup: Mutex::default(),
            }),
        }
    }

    pub fn declare(&self, speech: bool, microphone: bool) {
        *self.state.declared.lock().unwrap() = Declared { speech, microphone };
    }

    pub fn speech(&self, answer: Answer) {
        *self.state.speech.lock().unwrap() = answer;
    }

    pub fn microphone(&self, answer: Answer) {
        *self.state.microphone.lock().unwrap() = answer;
    }

    pub fn setup(&self, setup: Setup) {
        *self.state.setup.lock().unwrap() = setup;
    }

    /// From now on a setup of listening stops at the gate until [`Standin::open_listen`].
    pub fn hold_listen(&self) {
        self.state.listen_gate.set(false);
    }

    pub fn open_listen(&self) {
        self.state.listen_gate.set(true);
    }

    /// Waits until `n` setups of listening are stopped at the gate.
    pub fn wait_listen_held(&self, n: usize) {
        let end = Instant::now() + WAIT;
        while self.state.listen_waiting.load(Ordering::SeqCst) < n {
            assert!(
                Instant::now() < end,
                "no setup of listening reached the gate"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What `f` does with the `Ears` of each listening, before its setup returns.
    pub fn during_setup(&self, f: impl Fn(&Arc<dyn Ears>) + Send + Sync + 'static) {
        *self.state.during_setup.lock().unwrap() = Some(Arc::new(f));
    }

    /// The oldest held question about speech gets this answer, as the user's click would.
    pub fn answer_speech(&self, answer: Permission) {
        let held = self.state.held_speech.lock().unwrap().pop_front();
        held.expect("no question about speech is held")(answer);
    }

    pub fn answer_microphone(&self, answer: Permission) {
        let held = self.state.held_microphone.lock().unwrap().pop_front();
        held.expect("no question about the microphone is held")(answer);
    }

    pub fn held_speech(&self) -> usize {
        self.state.held_speech.lock().unwrap().len()
    }

    pub fn held_microphone(&self) -> usize {
        self.state.held_microphone.lock().unwrap().len()
    }

    /// The `Ears` the system would call for the listening with this number.
    pub fn ears(&self, n: usize) -> Arc<dyn Ears> {
        self.wait_for("a listening's ears", |s| s.ears.lock().unwrap().len() > n);
        self.state.ears.lock().unwrap()[n].clone()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(call, _)| call.clone())
            .collect()
    }

    /// The threads the calls were made on.
    pub fn threads(&self) -> Vec<ThreadId> {
        self.state
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, thread)| *thread)
            .collect()
    }

    pub fn count(&self, call: &Call) -> usize {
        self.calls().iter().filter(|c| *c == call).count()
    }

    /// How many times the microphone was switched on.
    pub fn microphone_switched_on(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| matches!(c, Call::MicrophoneOn(_)))
            .count()
    }

    /// Whether the system was asked anything at all: a question, or a listening.
    pub fn was_asked_anything(&self) -> bool {
        self.calls().iter().any(|c| {
            matches!(
                c,
                Call::SpeechAsked | Call::MicrophoneAsked | Call::Listen | Call::MicrophoneOn(_)
            )
        })
    }

    /// Waits, up to the deadline, until `done` holds of the state.
    fn wait_for(&self, what: &str, done: impl Fn(&State) -> bool) {
        let end = Instant::now() + WAIT;
        while !done(&self.state) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}: {:?}",
                self.calls()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Waits until the platform has been called as `call`, `times` times.
    pub fn wait_for_call(&self, call: Call, times: usize) {
        self.wait_for(&format!("{call:?} x{times}"), |s| {
            s.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(c, _)| *c == call)
                .count()
                >= times
        });
    }
}

impl Default for Standin {
    fn default() -> Self {
        Standin::new()
    }
}

impl State {
    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap()
            .push((call, std::thread::current().id()));
        self.changed.notify_all();
    }
}

struct Live {
    n: usize,
    state: Arc<State>,
}

impl Listening for Live {
    fn end_audio(&self, _: &OnMain) {
        self.state.record(Call::EndAudio(self.n));
    }

    fn let_go(&self, _: &OnMain) {
        self.state.record(Call::LetGo(self.n));
    }
}

impl Platform for Standin {
    fn declared(&self) -> Declared {
        self.state.record(Call::Declared);
        *self.state.declared.lock().unwrap()
    }

    fn speech_permission(&self, _: &Cleared, _: &OnMain, answer: Answerer) {
        match *self.state.speech.lock().unwrap() {
            Answer::Now(permission) => {
                self.state.record(Call::SpeechAsked);
                answer(permission)
            }
            // Under one lock, so a test that has seen the call finds the question held.
            Answer::Held => {
                let mut held = self.state.held_speech.lock().unwrap();
                self.state.record(Call::SpeechAsked);
                held.push_back(answer);
            }
        }
    }

    fn microphone_permission(&self, _: &Cleared, _: &OnMain, answer: Answerer) {
        match *self.state.microphone.lock().unwrap() {
            Answer::Now(permission) => {
                self.state.record(Call::MicrophoneAsked);
                answer(permission)
            }
            // Under one lock, so a test that has seen the call finds the question held.
            Answer::Held => {
                let mut held = self.state.held_microphone.lock().unwrap();
                self.state.record(Call::MicrophoneAsked);
                held.push_back(answer);
            }
        }
    }

    fn listen(
        &self,
        _: &Cleared,
        _: &OnMain,
        ears: Arc<dyn Ears>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<Box<dyn Listening>, ListenError> {
        self.state.record(Call::Listen);
        if let Setup::Fails(code, message) = self.state.setup.lock().unwrap().clone() {
            return Err(ListenError::Failed { code, message });
        }
        self.state.listen_waiting.fetch_add(1, Ordering::SeqCst);
        self.state.listen_gate.wait_open();
        self.state.listen_waiting.fetch_sub(1, Ordering::SeqCst);
        if !wanted() {
            return Err(ListenError::Aborted);
        }
        let n = {
            let mut list = self.state.ears.lock().unwrap();
            list.push(ears.clone());
            list.len() - 1
        };
        self.state.record(Call::MicrophoneOn(n));
        let during = self.state.during_setup.lock().unwrap().clone();
        if let Some(during) = during {
            during(&ears);
        }
        Ok(Box::new(Live {
            n,
            state: self.state.clone(),
        }))
    }
}

// --- the UI thread -----------------------------------------------------------------------------

enum Mode {
    /// Steps run, one after another, on the thread.
    Run,
    /// Steps wait in the queue.
    Hold,
    /// Steps are dropped as they are given, unrun.
    Drop,
}

struct Queue {
    steps: VecDeque<Box<dyn FnOnce() + Send>>,
    mode: Mode,
    stop: bool,
    /// A step is running now.
    busy: bool,
}

struct MainState {
    queue: Mutex<Queue>,
    changed: Condvar,
}

/// A UI thread of the test's: runs the steps Core gives it in order, on one thread, and can be
/// held or made to drop what it is given.
pub struct FakeMain {
    state: Arc<MainState>,
    thread: Option<JoinHandle<()>>,
    id: ThreadId,
}

impl FakeMain {
    pub fn new() -> FakeMain {
        let state = Arc::new(MainState {
            queue: Mutex::new(Queue {
                steps: VecDeque::new(),
                mode: Mode::Run,
                stop: false,
                busy: false,
            }),
            changed: Condvar::new(),
        });
        let seen = state.clone();
        let thread = std::thread::Builder::new()
            .name("fake-main".into())
            .spawn(move || loop {
                let step = {
                    let mut queue = seen.queue.lock().unwrap();
                    loop {
                        if queue.stop {
                            return;
                        }
                        if matches!(queue.mode, Mode::Run) {
                            if let Some(step) = queue.steps.pop_front() {
                                queue.busy = true;
                                break step;
                            }
                        }
                        queue = seen.changed.wait(queue).unwrap();
                    }
                };
                step();
                seen.queue.lock().unwrap().busy = false;
                seen.changed.notify_all();
            })
            .unwrap();
        let id = thread.thread().id();
        FakeMain {
            state,
            thread: Some(thread),
            id,
        }
    }

    /// What Core is given.
    pub fn handle(&self) -> MainThread {
        let state = self.state.clone();
        MainThread::new(move |step| {
            let dropped = {
                let mut queue = state.queue.lock().unwrap();
                if matches!(queue.mode, Mode::Drop) {
                    Some(step)
                } else {
                    queue.steps.push_back(step);
                    None
                }
            };
            // A step the thread drops is dropped here, with no lock held.
            drop(dropped);
            state.changed.notify_all();
        })
    }

    pub fn thread_id(&self) -> ThreadId {
        self.id
    }

    /// From now on steps wait in the queue.
    pub fn hold(&self) {
        self.state.queue.lock().unwrap().mode = Mode::Hold;
    }

    /// Steps run again, the held ones first.
    pub fn release(&self) {
        self.state.queue.lock().unwrap().mode = Mode::Run;
        self.state.changed.notify_all();
    }

    /// From now on a step is dropped as it is given.
    pub fn drop_steps(&self) {
        self.state.queue.lock().unwrap().mode = Mode::Drop;
    }

    /// Drops the steps that wait, unrun.
    pub fn drop_held(&self) {
        let steps: Vec<_> = self.state.queue.lock().unwrap().steps.drain(..).collect();
        drop(steps);
    }

    /// How many steps wait.
    pub fn waiting(&self) -> usize {
        self.state.queue.lock().unwrap().steps.len()
    }

    /// Waits until the thread is in no step and has none it could run: a step that is sending an
    /// event (it sends what other threads left for it too) has sent it. Unlike `flush` it also
    /// ends while the thread is held or drops its steps.
    pub fn at_rest(&self) {
        let end = Instant::now() + WAIT;
        let mut queue = self.state.queue.lock().unwrap();
        while queue.busy || (matches!(queue.mode, Mode::Run) && !queue.steps.is_empty()) {
            let left = end
                .checked_duration_since(Instant::now())
                .expect("the UI thread of the test never finished its step");
            queue = self.state.changed.wait_timeout(queue, left).unwrap().0;
        }
    }

    /// Waits until every step given so far has run (the thread must not be held).
    pub fn flush(&self) {
        let end = Instant::now() + WAIT;
        let mut queue = self.state.queue.lock().unwrap();
        while !queue.steps.is_empty() || queue.busy {
            let left = end
                .checked_duration_since(Instant::now())
                .expect("the UI thread of the test never finished its steps");
            queue = self.state.changed.wait_timeout(queue, left).unwrap().0;
        }
    }
}

impl Default for FakeMain {
    fn default() -> Self {
        FakeMain::new()
    }
}

impl Drop for FakeMain {
    fn drop(&mut self) {
        {
            let mut queue = self.state.queue.lock().unwrap();
            queue.stop = true;
            queue.mode = Mode::Run;
        }
        self.state.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// --- timers ------------------------------------------------------------------------------------

struct Pending {
    wait: Duration,
    f: Option<Box<dyn FnOnce() + Send>>,
    cancelled: Arc<AtomicBool>,
    fired: bool,
}

/// Timers that run their closure only when the test fires them.
#[derive(Clone, Default)]
pub struct ManualTimers {
    list: Arc<Mutex<Vec<Pending>>>,
    no_thread: Arc<AtomicBool>,
}

impl Timers for ManualTimers {
    fn after(&self, wait: Duration, f: Box<dyn FnOnce() + Send>) -> io::Result<Timer> {
        if self.no_thread.load(Ordering::SeqCst) {
            return Err(io::Error::other("no thread for the wait"));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.list.lock().unwrap().push(Pending {
            wait,
            f: Some(f),
            cancelled: cancelled.clone(),
            fired: false,
        });
        Ok(Timer::new(move || cancelled.store(true, Ordering::SeqCst)))
    }
}

impl ManualTimers {
    pub fn new() -> ManualTimers {
        ManualTimers::default()
    }

    /// From now on, until `yes` is false, `after` answers with an error and keeps nothing, as a
    /// system does that gives no thread for a wait.
    pub fn refuse(&self, yes: bool) {
        self.no_thread.store(yes, Ordering::SeqCst);
    }

    /// The wait of each timer asked for, in order.
    pub fn waits(&self) -> Vec<Duration> {
        self.list.lock().unwrap().iter().map(|p| p.wait).collect()
    }

    /// How many timers are asked for and neither cancelled nor fired.
    pub fn live(&self) -> usize {
        self.list
            .lock()
            .unwrap()
            .iter()
            .filter(|p| !p.fired && !p.cancelled.load(Ordering::SeqCst))
            .count()
    }

    pub fn is_cancelled(&self, n: usize) -> bool {
        self.list.lock().unwrap()[n]
            .cancelled
            .load(Ordering::SeqCst)
    }

    /// Fires timer `n` as its wait ending would, unless it was cancelled. Whether it ran.
    pub fn fire(&self, n: usize) -> bool {
        let f = {
            let mut list = self.list.lock().unwrap();
            let pending = &mut list[n];
            if pending.cancelled.load(Ordering::SeqCst) {
                return false;
            }
            pending.fired = true;
            pending.f.take()
        };
        match f {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }

    /// Fires timer `n` though it was cancelled: its thread had already woken when the session
    /// ended and was about to run it.
    pub fn fire_late(&self, n: usize) -> bool {
        let f = {
            let mut list = self.list.lock().unwrap();
            let pending = &mut list[n];
            pending.fired = true;
            pending.f.take()
        };
        match f {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }
}

/// What a Core of the test is given in place of the system's dictation.
pub fn parts(platform: &Standin, timers: &ManualTimers) -> Parts {
    Parts {
        platform: Arc::new(platform.clone()),
        timers: Arc::new(timers.clone()),
    }
}
