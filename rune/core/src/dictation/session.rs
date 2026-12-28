//! The dictation session: its rules, with the system behind the [`Platform`] seam.
//!
//! One session at a time per Core. Its state is a record in a lock of Core's, and only the
//! system's objects live on the UI thread, behind [`Listening`]: the session holds it in that
//! record and calls it only from steps the UI thread runs, and what makes it safe to hold on any
//! thread is its own (see the trait). A start that finds a session answers `Busy` at once; the
//! permission questions and the listening are steps run on the UI thread through [`MainThread`],
//! each of which first looks that its session is still the current one, so a late answer,
//! callback or timer of an earlier session finds nothing to touch.
//!
//! # How a session ends
//!
//! Four things can end it: a stop (the user's, or the auto-stop's), a cancel, the recogniser (a
//! final text or an error) and a failure of the system. Whichever takes the record out of the
//! lock first wins and the rest find no session and do nothing. A cancel sends nothing; every
//! other end sends exactly one terminal event, put in the outbox in the same step that takes the
//! record, so nothing of the session follows it and nothing of a later session precedes it. A
//! session that is not yet listening, when stopped, has no final text to wait for and ends at
//! once with what was heard, which is nearly always nothing: the screen is told `no_audio`.
//!
//! A stop that finds the session listening ends the audio and waits for the recogniser's final
//! text for [`Waits::final_wait`], then sends what was heard so far; when the system gives no
//! timer for that wait, nothing would end it, so the session ends at once with what was heard. A
//! cancel that comes after a stop does nothing: the stop already won. Quitting is the one thing
//! that overrides a stop.
//!
//! A session listens for [`Waits::auto_stop`] at most, so one whose auto-stop can't be set (no
//! timer from the system) does not listen: it ends as `failed` and the microphone goes off.
//!
//! # The order of events
//!
//! `Listening` is the first event of a session that listens. The recogniser calls on a queue of
//! its own, so a result may come while the call that started listening has not returned. What it
//! says that early is kept with the session and follows `Listening` at once, in the order it
//! came; a final text or an error that early ends the session right after them, as one that came
//! later would, with the microphone let go. The first end the recogniser gives is the session's
//! end, whether it came before `Listening` or after, and whatever it says after that end is
//! dropped (see `from_recogniser`). A session that ends before it listens (a stop, a cancel, a
//! failure of the system) sends none of the kept events; a stop still ends it with the last text
//! that was heard.
//!
//! # Locks
//!
//! The state lock is never held while anything runs on the UI thread, while the system is asked
//! anything, or while the app's sink is called: with [`MainThread::inline`] the UI thread is the
//! caller, and the system calls back into the session. Events are put in an outbox under the state
//! lock and sent after it, in order, by whichever thread finds the outbox idle.
//!
//! # Letting go
//!
//! Every way out of a session posts a step that lets go of its system objects, before the
//! terminal event is sent: the UI thread runs its steps in order, so the microphone of a session
//! is off before any step of the next one. If the UI thread drops a step without running it (its
//! window is gone) the session ends as failed, so it is not `Busy` for ever.
//!
//! # Callbacks
//!
//! The system calls [`Ears`] on any thread. A panic in what a callback runs is caught, logged
//! (never with what was heard) and ends the session as failed. The audio tap's call takes no lock
//! and logs nothing.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::platform::{clear, Cleared, Ears, ListenError, Listening, OnMain, Permission, Platform};
use super::privacy;
use super::text::{
    apply_recognizer_result, error_event, failed_message, finish_event, microphone_denied_message,
    speech_denied_message, speech_task_terminal,
};
use super::timers::{Caught, Timer, Timers};
use crate::config::MainThread;
use crate::error::ApiError;
use crate::events::{CoreEvent, DictationEvent, EventSink};
use crate::log::{Level, LogWriter};

/// The two waits of a session.
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    /// How long a session listens before it stops by itself.
    pub auto_stop: Duration,
    /// How long a stopped session waits for the final text.
    pub final_wait: Duration,
}

/// The system's side: what asks and listens, and what keeps time.
pub struct Parts {
    pub platform: Arc<dyn Platform>,
    pub timers: Arc<dyn Timers>,
}

/// The dictation of one Core.
pub struct Dictation {
    shared: Arc<Shared>,
}

type Live = Arc<dyn Listening>;

struct Session {
    id: u64,
    /// A stop has been asked for.
    stopping: bool,
    /// The last text the recogniser gave. Never logged and never in an error.
    heard: String,
    /// How many buffers with sound the microphone tap has seen.
    buffers: Arc<AtomicU64>,
    live: Option<Live>,
    auto_stop: Option<Timer>,
    final_wait: Option<Timer>,
    /// What the recogniser said while the system was still setting up listening; `Some` until
    /// `Listening` is sent.
    early: Option<Early>,
}

/// What the recogniser says before `Listening` can be sent: its own queue may deliver a result
/// while the call that made it has not returned. It waits here, and follows `Listening` in the
/// order it came.
#[derive(Default)]
struct Early {
    partials: Vec<DictationEvent>,
    /// The first terminal event the recogniser gave, which ends the session once `Listening` is
    /// out. It is never replaced.
    end: Option<DictationEvent>,
}

/// What a call of the recogniser comes to for the session.
enum Said {
    /// Nothing the screen needs: the text is blank, or the error is one the session listens
    /// through.
    Nothing,
    Partial(DictationEvent),
    /// A final text or an error that ends the session.
    End(DictationEvent),
}

struct State {
    /// Core is ending: nothing new starts.
    closed: bool,
    session: Option<Session>,
}

/// What is left to do for a session once it has been taken out of the state.
struct Taken {
    live: Option<Live>,
    auto_stop: Option<Timer>,
    final_wait: Option<Timer>,
}

#[derive(Default)]
struct Outbox {
    queue: VecDeque<DictationEvent>,
    /// A thread is in the sink with an event of the queue.
    sending: bool,
}

struct Shared {
    main: MainThread,
    sink: Arc<dyn EventSink>,
    log: Arc<LogWriter>,
    platform: Arc<dyn Platform>,
    timers: Arc<dyn Timers>,
    waits: Waits,
    next_id: AtomicU64,
    state: Mutex<State>,
    outbox: Mutex<Outbox>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn failed(detail: Option<&str>) -> DictationEvent {
    error_event("failed", failed_message(detail))
}

impl Dictation {
    pub fn new(
        main: MainThread,
        sink: Arc<dyn EventSink>,
        log: Arc<LogWriter>,
        parts: Parts,
        waits: Waits,
    ) -> Dictation {
        Dictation {
            shared: Arc::new(Shared {
                main,
                sink,
                timers: Arc::new(Caught::new(parts.timers, log.clone())),
                log,
                platform: parts.platform,
                waits,
                next_id: AtomicU64::new(1),
                state: Mutex::new(State {
                    closed: false,
                    session: None,
                }),
                outbox: Mutex::new(Outbox::default()),
            }),
        }
    }

    /// Starts a session. Everything it has to say comes as events: `Listening` when the
    /// microphone is on, then `Partial`s, then one terminal event. A program that is not an app
    /// bundle with its usage descriptions gets the denied event and nothing is asked of the
    /// system.
    ///
    /// Errors: `Busy` "Dictation is already running." while a session is, and `Busy` "Arbor is
    /// quitting." once Core is ending; `Io` on a system that has no dictation.
    ///
    /// Unlike v0.6.3, which ended the old session and started the new one, a start while a
    /// session runs (a stopping one too) is refused: there is one session at a time, and the
    /// first of a stop, a cancel and the auto-stop to reach it wins, so the text of a session
    /// that was stopped is never thrown away by a later press.
    pub fn start(&self) -> Result<(), ApiError> {
        let shared = &self.shared;
        if let Some(error) = shared.platform.refusal() {
            return Err(error);
        }
        let id = {
            let mut state = lock(&shared.state);
            if state.closed {
                return Err(ApiError::busy("Arbor is quitting."));
            }
            if state.session.is_some() {
                return Err(ApiError::busy("Dictation is already running."));
            }
            let id = shared.next_id.fetch_add(1, Ordering::SeqCst);
            state.session = Some(Session {
                id,
                stopping: false,
                heard: String::new(),
                buffers: Arc::new(AtomicU64::new(0)),
                live: None,
                auto_stop: None,
                final_wait: None,
                early: None,
            });
            id
        };
        shared.on_main(id, Abandon::Failed, move |shared, on| begin(shared, id, on));
        Ok(())
    }

    /// Asks the session for its final text. Does nothing when no session runs, or one has been
    /// stopped already.
    pub fn stop(&self) {
        self.shared.stop_session(None);
    }

    /// Ends the session and sends nothing. Does nothing when no session runs, or one has been
    /// stopped already.
    ///
    /// Unlike v0.6.3, whose cancel tore down any session, this leaves one that is already
    /// stopping alone, for the same reason: the stop won, and its text is still to be sent.
    pub fn cancel(&self) {
        let shared = &self.shared;
        let taken = {
            let mut state = lock(&shared.state);
            match state.session.as_ref() {
                Some(session) if !session.stopping => {
                    let id = session.id;
                    shared.claim(&mut state, id, None)
                }
                _ => None,
            }
        };
        if let Some(taken) = taken {
            shared.settle(taken);
        }
    }

    /// Core is ending: ends the session whatever it is doing, sends nothing, and refuses every
    /// later start. Does not wait for the UI thread, which may be what waits for the end.
    pub fn end_for_quit(&self) {
        let shared = &self.shared;
        let taken = {
            let mut state = lock(&shared.state);
            state.closed = true;
            let id = state.session.as_ref().map(|s| s.id);
            id.and_then(|id| shared.claim(&mut state, id, None))
        };
        if let Some(taken) = taken {
            shared.settle(taken);
        }
    }

    /// Whether a session is running, or being ended.
    pub fn running(&self) -> bool {
        lock(&self.shared.state).session.is_some()
    }

    /// Opens a pane of System Settings, once the pane is known to be one of the three.
    ///
    /// Errors: `Busy` once Core is ending; see [`privacy::open_privacy_settings`].
    pub fn open_privacy_settings(&self, pane: &str) -> Result<(), ApiError> {
        if lock(&self.shared.state).closed {
            return Err(ApiError::busy("Arbor is quitting."));
        }
        privacy::open_privacy_settings(pane, &self.shared.log)
    }
}

/// What the UI thread's drop of a step it never ran means for the session.
#[derive(Clone, Copy)]
enum Abandon {
    /// The session can't go on: it ends as failed.
    Failed,
    /// The step was to ask the recogniser for its final text: the session ends with what was
    /// heard.
    HeardSoFar,
    /// The step only let go of objects; they are left (their owner forgets them off the UI
    /// thread).
    Nothing,
}

type Body = Box<dyn FnOnce(&Arc<Shared>, &OnMain) + Send>;

/// A closure for the UI thread, which says what it meant if the UI thread drops it unrun.
struct MainJob {
    shared: Arc<Shared>,
    session: u64,
    abandon: Abandon,
    body: Option<Body>,
}

impl MainJob {
    fn run(mut self) {
        let Some(body) = self.body.take() else { return };
        let shared = self.shared.clone();
        let on = OnMain::here();
        if catch_unwind(AssertUnwindSafe(|| body(&shared, &on))).is_err() {
            shared.log.log(
                Level::Error,
                "dictation",
                "a step of the session panicked; the session ends as failed",
            );
            shared.finish(self.session, failed(None));
        }
    }
}

impl Drop for MainJob {
    fn drop(&mut self) {
        if self.body.is_none() {
            return;
        }
        self.shared.log.log(
            Level::Warn,
            "dictation",
            "the UI thread dropped a dictation step without running it",
        );
        match self.abandon {
            Abandon::Failed => self.shared.finish(self.session, failed(None)),
            Abandon::HeardSoFar => self.shared.finish_with_heard(self.session),
            Abandon::Nothing => {}
        }
    }
}

impl Shared {
    /// Runs `body` on the UI thread for session `session`. No lock may be held by the caller.
    fn on_main(
        self: &Arc<Self>,
        session: u64,
        abandon: Abandon,
        body: impl FnOnce(&Arc<Shared>, &OnMain) + Send + 'static,
    ) {
        let job = MainJob {
            shared: self.clone(),
            session,
            abandon,
            body: Some(Box::new(body)),
        };
        self.main.run(Box::new(move || job.run()));
    }

    /// Whether `id` is the session that runs now.
    fn current(&self, id: u64) -> bool {
        lock(&self.state)
            .session
            .as_ref()
            .is_some_and(|s| s.id == id)
    }

    /// Puts `event` in the outbox. Called with the state lock held, so the order of events is
    /// the order of the changes of state.
    fn push(&self, event: DictationEvent) {
        lock(&self.outbox).queue.push_back(event);
    }

    /// Sends what the outbox holds, in order, unless another thread is already doing so (it
    /// takes what this thread added, before it ends).
    fn drain(&self) {
        struct Done<'a>(&'a Mutex<Outbox>);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                lock(self.0).sending = false;
            }
        }
        loop {
            let event = {
                let mut outbox = lock(&self.outbox);
                if outbox.sending {
                    return;
                }
                match outbox.queue.pop_front() {
                    Some(event) => {
                        outbox.sending = true;
                        event
                    }
                    None => return,
                }
            };
            let _done = Done(&self.outbox);
            self.sink.send(CoreEvent::Dictation(event));
        }
    }

    /// Takes session `id` out of the state if it is the current one, with `event` (made final by
    /// what the microphone gave) as its terminal event when there is one.
    fn claim(&self, state: &mut State, id: u64, event: Option<DictationEvent>) -> Option<Taken> {
        if !state.session.as_ref().is_some_and(|s| s.id == id) {
            return None;
        }
        let session = state.session.take()?;
        if let Some(event) = event {
            self.push(finish_event(event, session.buffers.load(Ordering::SeqCst)));
        }
        Some(Taken {
            live: session.live,
            auto_stop: session.auto_stop,
            final_wait: session.final_wait,
        })
    }

    /// What follows a claim, with no lock held: the timers are cancelled, the objects are let
    /// go on the UI thread, then the events are sent.
    fn settle(self: &Arc<Self>, taken: Taken) {
        let Taken {
            live,
            auto_stop,
            final_wait,
        } = taken;
        drop(auto_stop);
        drop(final_wait);
        if let Some(live) = live {
            self.release(live);
        }
        self.drain();
    }

    fn release(self: &Arc<Self>, live: Live) {
        self.on_main(0, Abandon::Nothing, move |_, on| live.let_go(on));
    }

    /// Ends session `id` with `event` as its terminal event, if it is still the current one.
    fn finish(self: &Arc<Self>, id: u64, event: DictationEvent) {
        let taken = {
            let mut state = lock(&self.state);
            self.claim(&mut state, id, Some(event))
        };
        if let Some(taken) = taken {
            self.settle(taken);
        }
    }

    /// Takes session `id` out of the state with what it has heard as its final text.
    fn claim_heard(&self, state: &mut State, id: u64) -> Option<Taken> {
        let heard = state.session.as_ref().filter(|s| s.id == id)?.heard.clone();
        self.claim(state, id, Some(DictationEvent::Final { text: heard }))
    }

    /// Ends session `id` with what it has heard, if it is still the current one.
    fn finish_with_heard(self: &Arc<Self>, id: u64) {
        let taken = {
            let mut state = lock(&self.state);
            self.claim_heard(&mut state, id)
        };
        if let Some(taken) = taken {
            self.settle(taken);
        }
    }

    /// Takes in what the recogniser said for session `id`: the one way anything it says reaches
    /// the session, so the rule for its ends is kept here and nowhere else.
    ///
    /// The first end the recogniser gives is the session's end, whenever it comes and whatever
    /// follows it. After `Listening` the end takes the session out of the state, so a later call
    /// finds none. Before it, the end waits with the session until `Listening` is out, and
    /// anything the recogniser says after it is turned away here.
    fn from_recogniser(self: &Arc<Self>, id: u64, said: impl FnOnce(&mut Session) -> Said) {
        let taken = {
            let mut state = lock(&self.state);
            let Some(session) = state.session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            if session.early.as_ref().is_some_and(|e| e.end.is_some()) {
                return;
            }
            match said(session) {
                Said::Nothing => return,
                Said::Partial(event) => match session.early.as_mut() {
                    Some(early) => {
                        early.partials.push(event);
                        return;
                    }
                    None => {
                        self.push(event);
                        None
                    }
                },
                Said::End(end) => match session.early.as_mut() {
                    Some(early) => {
                        early.end = Some(end);
                        return;
                    }
                    None => self.claim(&mut state, id, Some(end)),
                },
            }
        };
        match taken {
            Some(taken) => self.settle(taken),
            None => self.drain(),
        }
    }

    /// Stops the session (`only`: that one, when it is still the current one).
    fn stop_session(self: &Arc<Self>, only: Option<u64>) {
        let mut state = lock(&self.state);
        let Some(session) = state.session.as_mut() else {
            return;
        };
        if only.is_some_and(|id| id != session.id) || session.stopping {
            return;
        }
        session.stopping = true;
        let id = session.id;
        let auto_stop = session.auto_stop.take();
        let Some(live) = session.live.clone() else {
            // Nothing is listening, so there is no final text to wait for: the session ends in
            // this same hold of the lock, and none is ever left that is stopping and not
            // listening.
            let taken = self.claim_heard(&mut state, id);
            drop(state);
            drop(auto_stop);
            if let Some(taken) = taken {
                self.settle(taken);
            }
            return;
        };
        let shared = self.clone();
        let wait = self.timers.after(
            self.waits.final_wait,
            Box::new(move || shared.guarded(id, |s| s.finish_with_heard(id))),
        );
        match wait {
            Ok(timer) => session.final_wait = Some(timer),
            Err(error) => {
                // Nothing would end the wait, so there is none: the session ends now with what
                // was heard, and the microphone goes off with it.
                let taken = self.claim_heard(&mut state, id);
                drop(state);
                drop(auto_stop);
                self.log.log(
                    Level::Warn,
                    "dictation",
                    &format!(
                        "no timer for the wait for the final text ({error}); \
                         the session ends with what was heard"
                    ),
                );
                if let Some(taken) = taken {
                    self.settle(taken);
                }
                return;
            }
        }
        drop(state);
        drop(auto_stop);
        self.on_main(id, Abandon::HeardSoFar, move |_, on| live.end_audio(on));
    }

    /// Runs what a timer or a callback does for session `id`; a panic in it is caught, logged and
    /// ends the session as failed.
    fn guarded(self: &Arc<Self>, id: u64, body: impl FnOnce(&Arc<Shared>)) {
        if catch_unwind(AssertUnwindSafe(|| body(self))).is_err() {
            self.log.log(
                Level::Error,
                "dictation",
                "a callback of the session panicked; the session ends as failed",
            );
            self.finish(id, failed(None));
        }
    }

    fn heard_result(self: &Arc<Self>, id: u64, text: &str, is_final: bool) {
        self.from_recogniser(id, |session| {
            let decision = apply_recognizer_result(&session.heard, text, is_final);
            session.heard = decision.last_partial;
            match decision.event {
                None => Said::Nothing,
                Some(event @ DictationEvent::Partial { .. }) => Said::Partial(event),
                Some(end) => Said::End(end),
            }
        });
    }

    fn task_failed(self: &Arc<Self>, id: u64, code: i64, detail: &str) {
        self.from_recogniser(id, |session| {
            match speech_task_terminal(session.stopping, &session.heard, code, detail) {
                Some(end) => Said::End(end),
                None => Said::Nothing,
            }
        });
    }

    /// A callback for the answer to a permission question: it hops to the UI thread and runs
    /// `then` there, for the session that asked.
    fn answer(
        self: &Arc<Self>,
        id: u64,
        cleared: Cleared,
        then: fn(&Arc<Shared>, u64, Cleared, Permission, &OnMain),
    ) -> Box<dyn FnOnce(Permission) + Send> {
        let shared = self.clone();
        Box::new(move |permission| {
            shared.on_main(id, Abandon::Failed, move |shared, on| {
                then(shared, id, cleared, permission, on)
            });
        })
    }
}

/// The first step of a session, on the UI thread: the bundle check, then the speech question.
fn begin(shared: &Arc<Shared>, id: u64, on: &OnMain) {
    if !shared.current(id) {
        return;
    }
    let cleared = match clear(&*shared.platform) {
        Ok(cleared) => cleared,
        Err(denied) => {
            shared.finish(id, denied.event());
            return;
        }
    };
    let answer = shared.answer(id, cleared.clone(), after_speech);
    shared.platform.speech_permission(&cleared, on, answer);
}

fn after_speech(shared: &Arc<Shared>, id: u64, cleared: Cleared, answer: Permission, on: &OnMain) {
    if !shared.current(id) {
        return;
    }
    match answer {
        Permission::Granted => {
            let next = shared.answer(id, cleared.clone(), after_microphone);
            shared.platform.microphone_permission(&cleared, on, next);
        }
        Permission::Denied => {
            shared.finish(id, error_event("speech_denied", speech_denied_message()))
        }
        Permission::Unusable => shared.finish(id, failed(None)),
    }
}

fn after_microphone(
    shared: &Arc<Shared>,
    id: u64,
    cleared: Cleared,
    answer: Permission,
    on: &OnMain,
) {
    if !shared.current(id) {
        return;
    }
    match answer {
        Permission::Granted => start_listening(shared, id, &cleared, on),
        Permission::Denied => shared.finish(
            id,
            error_event("microphone_denied", microphone_denied_message()),
        ),
        Permission::Unusable => shared.finish(id, failed(None)),
    }
}

/// The last step: the system starts listening, unless the session was ended meanwhile.
fn start_listening(shared: &Arc<Shared>, id: u64, cleared: &Cleared, on: &OnMain) {
    let buffers = {
        let mut state = lock(&shared.state);
        match state.session.as_mut().filter(|s| s.id == id) {
            Some(session) => {
                session.early = Some(Early::default());
                session.buffers.clone()
            }
            None => return,
        }
    };
    let ears = Arc::new(SessionEars {
        shared: shared.clone(),
        id,
        buffers,
    });
    // The system looks at this right before it switches the microphone on. A session that is
    // stopping is always listening already, so a session that is current is one that is wanted.
    let wanted = || shared.current(id);
    match shared.platform.listen(cleared, on, ears, &wanted) {
        Err(ListenError::Aborted) => {}
        Err(ListenError::Failed { code, message }) => shared.finish(id, error_event(code, message)),
        Ok(listening) => listening_started(shared, id, Arc::from(listening), on),
    }
}

/// The system listens: the session announces it, then tells what was heard meanwhile.
fn listening_started(shared: &Arc<Shared>, id: u64, live: Live, on: &OnMain) {
    let mut state = lock(&shared.state);
    let Some(session) = state.session.as_mut().filter(|s| s.id == id) else {
        // Ended while the system was setting up: the microphone goes off again.
        drop(state);
        live.let_go(on);
        return;
    };
    session.live = Some(live);
    let early = session.early.take().unwrap_or_default();
    let on_time = shared.clone();
    let auto_stop = shared.timers.after(
        shared.waits.auto_stop,
        Box::new(move || on_time.guarded(id, |s| s.stop_session(Some(id)))),
    );
    let taken = match auto_stop {
        Ok(timer) => {
            session.auto_stop = Some(timer);
            shared.push(DictationEvent::Listening);
            for partial in early.partials {
                shared.push(partial);
            }
            early
                .end
                .and_then(|end| shared.claim(&mut state, id, Some(end)))
        }
        Err(error) => {
            // A session that nothing would stop by itself does not listen.
            let taken = shared.claim(&mut state, id, Some(failed(None)));
            drop(state);
            shared.log.log(
                Level::Warn,
                "dictation",
                &format!("no timer for the auto-stop ({error}); the session ends as failed"),
            );
            return match taken {
                Some(taken) => shared.settle(taken),
                None => shared.drain(),
            };
        }
    };
    drop(state);
    match taken {
        Some(taken) => shared.settle(taken),
        None => shared.drain(),
    }
}

/// What the system calls for one session.
struct SessionEars {
    shared: Arc<Shared>,
    id: u64,
    buffers: Arc<AtomicU64>,
}

impl Ears for SessionEars {
    fn audio(&self, audible: bool) {
        if audible {
            self.buffers.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn result(&self, text: &str, is_final: bool) {
        self.shared
            .guarded(self.id, |s| s.heard_result(self.id, text, is_final));
    }

    fn task_error(&self, code: i64, detail: &str) {
        self.shared
            .guarded(self.id, |s| s.task_failed(self.id, code, detail));
    }

    fn crashed(&self) {
        self.shared.log.log(
            Level::Error,
            "dictation",
            "a callback of the system panicked; the session ends as failed",
        );
        self.shared.finish(self.id, failed(None));
    }
}
