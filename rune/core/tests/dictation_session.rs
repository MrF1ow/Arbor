//! The dictation session, through `Core`: one session at a time, the first of stop, cancel and
//! the auto-stop wins, exactly one terminal event, the microphone let go on every way out.
//!
//! No test here can reach the microphone or a permission prompt: Core is given a stand-in for the
//! system (see `common::dictation`) that records every question and answers, or holds, as the
//! test says. What a stand-in holds open (a question, the setup of listening, the UI thread) is
//! held with a gate, and every wait is for an event or a state with a deadline.

mod common;
mod core_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbor_core::dictation::{
    assets_missing_message, dictation_disabled_message, failed_message, microphone_denied_message,
    no_audio_message, no_speech_message, speech_denied_message, unavailable_message, Ears,
    Listening, Permission, ThreadTimers, Timers, Unsupported,
};
use arbor_core::events::{CoreEvent, DictationEvent};
use arbor_core::{ApiError, ErrorKind, MainThread, Timings};
use common::dictation::{
    parts, Answer, Call, FakeMain, ManualTimers, Setup as ListenSetup, Standin, WAIT,
};
use core_support::{until, Running, Setup};

/// A Core on a scratch folder with the stand-ins for the system, a UI thread of the test's, and
/// timers that fire when the test says.
struct Rig {
    // The Core is dropped (and shut down) before the UI thread stops.
    run: Running,
    standin: Standin,
    timers: ManualTimers,
    main: FakeMain,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Standin::new(), Setup::new())
    }

    fn with(standin: Standin, setup: Setup) -> Rig {
        let timers = ManualTimers::new();
        let main = FakeMain::new();
        let run = setup
            .with_dictation(parts(&standin, &timers))
            .with_main(main.handle())
            .start();
        Rig {
            run,
            standin,
            timers,
            main,
        }
    }

    fn core(&self) -> &Arc<arbor_core::Core> {
        &self.run.core
    }

    /// The dictation events sent so far. An event another thread left for the one that is
    /// sending is sent by that one, so the UI thread is first let finish what it is doing.
    fn events(&self) -> Vec<DictationEvent> {
        self.main.at_rest();
        self.run
            .events
            .all()
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::Dictation(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    /// The events that end a session.
    fn terminals(&self) -> Vec<DictationEvent> {
        self.events()
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    DictationEvent::Final { .. } | DictationEvent::Error { .. }
                )
            })
            .collect()
    }

    fn wait_for_events(&self, what: &str, count: usize) {
        self.run.events.wait_until(what, |all| {
            all.iter()
                .filter(|e| matches!(e, CoreEvent::Dictation(_)))
                .count()
                >= count
        });
    }

    /// Starts a session and waits until it is listening.
    fn listen(&self) {
        let before = self.events().len();
        self.core().start_dictation().unwrap();
        self.wait_for_events("the session to listen", before + 1);
        assert_eq!(self.events().last(), Some(&DictationEvent::Listening));
    }

    /// Waits until every step Core gave the UI thread has run.
    fn settle(&self) {
        self.main.flush();
    }

    fn ears(&self, n: usize) -> Arc<dyn Ears> {
        self.standin.ears(n)
    }

    fn running(&self) -> bool {
        self.core().dictation_running()
    }
}

fn partial(text: &str) -> DictationEvent {
    DictationEvent::Partial { text: text.into() }
}

fn final_text(text: &str) -> DictationEvent {
    DictationEvent::Final { text: text.into() }
}

fn error(code: &str, message: String) -> DictationEvent {
    DictationEvent::Error {
        code: code.into(),
        message,
    }
}

fn busy(result: Result<(), ApiError>) -> ApiError {
    let error = result.expect_err("the start was not refused");
    assert_eq!(error.kind, ErrorKind::Busy);
    error
}

// --- B17: the session on the UI thread -----------------------------------------------------------

#[test]
fn a_start_asks_both_questions_and_listens_on_the_ui_thread() {
    let rig = Rig::new();
    rig.listen();
    assert_eq!(
        rig.standin.calls(),
        [
            Call::Declared,
            Call::SpeechAsked,
            Call::MicrophoneAsked,
            Call::Listen,
            Call::MicrophoneOn(0)
        ]
    );
    // Everything the system was asked, it was asked on the thread Core was given as its UI thread.
    for thread in rig.standin.threads() {
        assert_eq!(thread, rig.main.thread_id());
    }
    assert!(rig.running());
}

#[test]
fn partials_and_the_final_text_arrive_in_order_and_end_the_session() {
    let rig = Rig::new();
    rig.listen();
    let ears = rig.ears(0);
    ears.result("he", false);
    ears.result("hello", false);
    ears.result("hello world", true);
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            partial("he"),
            partial("hello"),
            final_text("hello world")
        ]
    );
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
}

// --- B117: stop ----------------------------------------------------------------------------------

#[test]
fn a_stop_ends_the_audio_and_the_recognisers_final_text_ends_the_session() {
    let rig = Rig::new();
    rig.listen();
    let ears = rig.ears(0);
    ears.result("hello wor", false);
    rig.core().stop_dictation();
    rig.standin.wait_for_call(Call::EndAudio(0), 1);
    // The final text comes before the wait is over.
    ears.result("hello world", true);
    assert_eq!(rig.terminals(), [final_text("hello world")]);
    // Its wait is over too, late: nothing more is said.
    rig.timers.fire_late(1);
    assert_eq!(rig.terminals(), [final_text("hello world")]);
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert_eq!(rig.standin.count(&Call::EndAudio(0)), 1);
}

#[test]
fn a_stop_that_gets_no_final_text_sends_what_was_heard_when_the_wait_is_over() {
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).result("heard so far", false);
    rig.core().stop_dictation();
    rig.settle();
    // The wait for the final text is a timer of the session's; nothing has been sent yet.
    assert_eq!(rig.terminals(), []);
    assert!(rig.running());
    assert!(rig.timers.fire(1));
    assert_eq!(rig.terminals(), [final_text("heard so far")]);
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
}

#[test]
fn a_stop_that_hears_nothing_says_why() {
    // No sound at all: the microphone gave nothing.
    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    assert!(rig.timers.fire(1));
    assert_eq!(rig.terminals(), [error("no_audio", no_audio_message())]);

    // Sound that held no words.
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).audio(true);
    rig.core().stop_dictation();
    assert!(rig.timers.fire(1));
    assert_eq!(rig.terminals(), [error("no_speech", no_speech_message())]);
}

// --- B117: cancel --------------------------------------------------------------------------------

#[test]
fn a_cancel_sends_nothing_lets_go_and_frees_the_next_start() {
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).result("hello", false);
    rig.core().cancel_dictation();
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert_eq!(rig.events(), [DictationEvent::Listening, partial("hello")]);
    // Its timers are cancelled with it.
    assert_eq!(rig.timers.live(), 0);
    // The next start works.
    rig.listen();
    assert!(rig.running());
}

// --- B117: one session ---------------------------------------------------------------------------

#[test]
fn a_second_start_gets_busy_at_once_whatever_the_first_is_doing() {
    let rig = Rig::new();
    rig.standin.speech(Answer::Held);
    rig.core().start_dictation().unwrap();
    // The speech question is open.
    let refused = busy(rig.core().start_dictation());
    assert_eq!(refused.message, "Dictation is already running.");
    rig.settle();
    rig.standin.answer_speech(Permission::Granted);
    rig.wait_for_events("listening", 1);
    // Listening.
    busy(rig.core().start_dictation());
    // Stopping.
    rig.core().stop_dictation();
    busy(rig.core().start_dictation());
    // The first session was not touched by any of the refusals: it is still the only one, and
    // ends once.
    assert_eq!(rig.standin.count(&Call::Listen), 1);
    rig.ears(0).result("done", true);
    assert_eq!(rig.terminals(), [final_text("done")]);
}

#[test]
fn the_first_of_stop_and_cancel_wins() {
    // A stop first: the cancel that follows does nothing, and the stop's end is still sent.
    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    rig.core().cancel_dictation();
    assert!(rig.running());
    rig.ears(0).result("kept", true);
    assert_eq!(rig.terminals(), [final_text("kept")]);

    // A cancel first: the stop that follows finds no session.
    let rig = Rig::new();
    rig.listen();
    rig.core().cancel_dictation();
    rig.core().stop_dictation();
    rig.settle();
    assert_eq!(rig.terminals(), []);
    assert_eq!(rig.standin.count(&Call::EndAudio(0)), 0);
    assert_eq!(rig.timers.waits().len(), 1);

    // Two stops are one stop.
    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    rig.core().stop_dictation();
    rig.settle();
    assert_eq!(rig.standin.count(&Call::EndAudio(0)), 1);
    assert_eq!(rig.timers.waits().len(), 2);
}

#[test]
fn the_auto_stop_is_a_stop_that_a_later_stop_or_cancel_cannot_undo() {
    let rig = Rig::new();
    rig.listen();
    // The auto-stop is the first timer of the session.
    assert!(rig.timers.fire(0));
    rig.standin.wait_for_call(Call::EndAudio(0), 1);
    rig.core().stop_dictation();
    rig.core().cancel_dictation();
    rig.settle();
    assert_eq!(rig.standin.count(&Call::EndAudio(0)), 1);
    assert!(rig.running());
    rig.ears(0).result("auto", true);
    assert_eq!(rig.terminals(), [final_text("auto")]);
}

#[test]
fn a_stop_or_cancel_that_came_first_wins_over_the_auto_stop() {
    for stop in [true, false] {
        let rig = Rig::new();
        rig.listen();
        if stop {
            rig.core().stop_dictation();
        } else {
            rig.core().cancel_dictation();
        }
        rig.settle();
        // The auto-stop's wait ends late, as it would for a thread that had already woken.
        rig.timers.fire_late(0);
        rig.settle();
        assert_eq!(
            rig.standin.count(&Call::EndAudio(0)),
            usize::from(stop),
            "stop: {stop}"
        );
        assert_eq!(rig.terminals(), [], "stop: {stop}");
    }
}

#[test]
fn the_waits_of_the_app_are_v063s_and_those_of_a_test_are_short() {
    let timers = ManualTimers::new();
    let standin = Standin::new();
    let main = FakeMain::new();
    let run = Setup::new()
        .with_timings(Timings::default())
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start();
    run.core.start_dictation().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(0), 1);
    until(WAIT, || timers.waits().len() == 1);
    run.core.stop_dictation();
    until(WAIT, || timers.waits().len() == 2);
    assert_eq!(
        timers.waits(),
        [Duration::from_secs(120), Duration::from_secs(3)]
    );

    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    rig.settle();
    assert_eq!(
        rig.timers.waits(),
        [Duration::from_millis(1200), Duration::from_millis(30)]
    );
}

// --- B117: exactly one terminal event ------------------------------------------------------------

#[test]
fn exactly_one_terminal_event_and_nothing_after_it() {
    let rig = Rig::new();
    rig.listen();
    let ears = rig.ears(0);
    ears.result("one", true);
    // Everything that arrives late: a result, a second final, an error, the timers.
    ears.result("two", false);
    ears.result("three", true);
    ears.task_error(203, "late");
    rig.core().stop_dictation();
    rig.core().cancel_dictation();
    rig.timers.fire_late(0);
    rig.settle();
    assert_eq!(rig.events(), [DictationEvent::Listening, final_text("one")]);
}

#[test]
fn two_ends_at_once_give_one_terminal_event() {
    // The recogniser's final text and its error come from two threads, with a stop and the wait
    // as well; whichever is first wins and the rest find no session.
    for _ in 0..20 {
        let rig = Rig::new();
        rig.listen();
        let ears = rig.ears(0);
        let (a, b) = (ears.clone(), ears.clone());
        let core = rig.core().clone();
        let threads = [
            std::thread::spawn(move || a.result("text", true)),
            std::thread::spawn(move || b.task_error(203, "boom")),
            std::thread::spawn(move || core.stop_dictation()),
        ];
        for thread in threads {
            thread.join().unwrap();
        }
        if rig.timers.waits().len() > 1 {
            rig.timers.fire_late(1);
        }
        rig.settle();
        let ended = rig.terminals().len();
        assert!(ended <= 1, "{:?}", rig.events());
        if ended == 0 {
            // Only the stop ran first: it is waiting for its final text.
            assert!(rig.running());
        }
    }
}

#[test]
fn a_start_works_after_a_terminal_event_and_its_events_are_its_own() {
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).result("first", true);
    assert!(!rig.running());
    rig.listen();
    rig.ears(1).result("second", true);
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            final_text("first"),
            DictationEvent::Listening,
            final_text("second")
        ]
    );
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert_eq!(rig.standin.count(&Call::LetGo(1)), 1);
}

// --- B117: a late answer of an earlier session ---------------------------------------------------

#[test]
fn a_late_callback_of_an_earlier_session_never_touches_a_later_one() {
    let rig = Rig::new();
    rig.listen();
    let old = rig.ears(0);
    rig.core().cancel_dictation();
    rig.listen();
    old.result("stale", false);
    old.result("stale final", true);
    old.task_error(203, "stale error");
    old.crashed();
    rig.settle();
    assert!(rig.running());
    assert_eq!(
        rig.events(),
        [DictationEvent::Listening, DictationEvent::Listening]
    );
    // The later session still answers to its own.
    rig.ears(1).result("fresh", true);
    assert_eq!(rig.terminals(), [final_text("fresh")]);
}

#[test]
fn a_late_timer_of_an_earlier_session_never_touches_a_later_one() {
    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    rig.core().cancel_dictation();
    rig.ears(0).result("one", true);
    rig.listen();
    // The auto-stop and the wait of the first session end now, late.
    rig.timers.fire_late(0);
    rig.timers.fire_late(1);
    rig.settle();
    assert!(rig.running());
    assert_eq!(rig.standin.count(&Call::EndAudio(1)), 0);
    assert_eq!(rig.terminals(), [final_text("one")]);
}

#[test]
fn a_late_permission_answer_of_an_earlier_session_never_touches_a_later_one() {
    let rig = Rig::new();
    rig.standin.speech(Answer::Held);
    rig.core().start_dictation().unwrap();
    rig.standin.wait_for_call(Call::SpeechAsked, 1);
    rig.core().cancel_dictation();
    rig.core().start_dictation().unwrap();
    rig.standin.wait_for_call(Call::SpeechAsked, 2);
    // The first session's question is answered, yes, after the second began.
    rig.standin.answer_speech(Permission::Granted);
    rig.settle();
    assert_eq!(rig.standin.count(&Call::MicrophoneAsked), 0);
    assert!(rig.running());
    // The second session's own answer goes through.
    rig.standin.answer_speech(Permission::Granted);
    rig.wait_for_events("the second session to listen", 1);
    assert_eq!(rig.standin.count(&Call::MicrophoneOn(0)), 1);
}

// --- B117: a stop or cancel before the microphone is on ------------------------------------------

#[test]
fn a_stop_or_cancel_while_a_question_is_open_never_starts_the_microphone() {
    for (speech, stop) in [(true, true), (true, false), (false, true), (false, false)] {
        let rig = Rig::new();
        if speech {
            rig.standin.speech(Answer::Held);
        } else {
            rig.standin.microphone(Answer::Held);
        }
        rig.core().start_dictation().unwrap();
        rig.standin.wait_for_call(
            if speech {
                Call::SpeechAsked
            } else {
                Call::MicrophoneAsked
            },
            1,
        );
        if stop {
            rig.core().stop_dictation();
        } else {
            rig.core().cancel_dictation();
        }
        assert!(!rig.running());
        // The user answers yes after all.
        if speech {
            rig.standin.answer_speech(Permission::Granted);
        } else {
            rig.standin.answer_microphone(Permission::Granted);
        }
        rig.settle();
        let which = format!("speech: {speech}, stop: {stop}");
        assert_eq!(rig.standin.count(&Call::Listen), 0, "{which}");
        assert_eq!(rig.standin.microphone_switched_on(), 0, "{which}");
        if stop {
            // A stop of a session that is not listening ends it with what it has: nothing.
            assert_eq!(
                rig.events(),
                [error("no_audio", no_audio_message())],
                "{which}"
            );
        } else {
            assert_eq!(rig.events(), [], "{which}");
        }
        // And the next start works.
        rig.standin.speech(Answer::Now(Permission::Granted));
        rig.standin.microphone(Answer::Now(Permission::Granted));
        rig.listen();
    }
}

#[test]
fn a_stop_or_cancel_before_the_ui_thread_has_run_anything_never_starts_the_microphone() {
    for stop in [true, false] {
        let rig = Rig::new();
        rig.main.hold();
        rig.core().start_dictation().unwrap();
        if stop {
            rig.core().stop_dictation();
        } else {
            rig.core().cancel_dictation();
        }
        assert!(!rig.running());
        rig.main.release();
        rig.settle();
        // Nothing was asked of the system, not even the bundle.
        assert_eq!(rig.standin.calls(), [], "stop: {stop}");
        assert_eq!(rig.terminals().len(), usize::from(stop), "stop: {stop}");
    }
}

#[test]
fn a_stop_or_cancel_between_the_permission_and_the_listening_never_starts_the_microphone() {
    for stop in [true, false] {
        let rig = Rig::new();
        rig.standin.hold_listen();
        rig.core().start_dictation().unwrap();
        // The UI thread is inside the setup of listening, before the microphone's last look.
        rig.standin.wait_listen_held(1);
        if stop {
            rig.core().stop_dictation();
        } else {
            rig.core().cancel_dictation();
        }
        rig.standin.open_listen();
        rig.settle();
        assert_eq!(rig.standin.microphone_switched_on(), 0, "stop: {stop}");
        assert!(!rig.running());
        assert!(!rig.events().contains(&DictationEvent::Listening));
        assert_eq!(rig.terminals().len(), usize::from(stop), "stop: {stop}");
        rig.standin.open_listen();
        rig.listen();
    }
}

#[test]
fn a_stop_after_the_permission_but_before_the_ui_thread_runs_the_next_step_never_starts_the_microphone(
) {
    let rig = Rig::new();
    rig.standin.microphone(Answer::Held);
    rig.core().start_dictation().unwrap();
    rig.standin.wait_for_call(Call::MicrophoneAsked, 1);
    // The answer is given, and its step waits for the UI thread.
    rig.main.hold();
    rig.standin.answer_microphone(Permission::Granted);
    rig.core().cancel_dictation();
    rig.main.release();
    rig.settle();
    assert_eq!(rig.standin.count(&Call::Listen), 0);
    assert_eq!(rig.standin.microphone_switched_on(), 0);
}

/// What the recogniser says on its queue of its own while the setup that made it has not
/// returned: `say` runs on another thread, which the setup waits for.
fn said_during_setup(
    standin: &Standin,
    say: impl Fn(&Arc<dyn Ears>) + Send + Sync + Clone + 'static,
) {
    standin.during_setup(move |ears| {
        let ears = ears.clone();
        let say = say.clone();
        std::thread::spawn(move || say(&ears)).join().unwrap();
    });
}

#[test]
fn listening_is_the_first_event_and_what_was_heard_before_it_follows_at_once() {
    let rig = Rig::new();
    said_during_setup(&rig.standin, |ears| {
        ears.result("hel", false);
        ears.result("hello", false);
    });
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the session to listen", 3);
    assert_eq!(
        rig.events(),
        [DictationEvent::Listening, partial("hel"), partial("hello")]
    );
    assert!(rig.running());
    // The session goes on as any other that listens: what comes now follows in order, and a
    // stop ends it with the final text.
    rig.ears(0).result("hello there", false);
    rig.core().stop_dictation();
    rig.ears(0).result("hello there!", true);
    rig.settle();
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            partial("hel"),
            partial("hello"),
            partial("hello there"),
            final_text("hello there!"),
        ]
    );
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert!(!rig.running());
}

#[test]
fn a_final_text_before_the_setup_returns_ends_the_session_after_listening() {
    let rig = Rig::new();
    said_during_setup(&rig.standin, |ears| {
        ears.result("hello", false);
        ears.result("hello there", true);
        // Nothing the recogniser says after its end is sent.
        ears.result("hello there again", false);
    });
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the end of the session", 3);
    rig.settle();
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            partial("hello"),
            final_text("hello there"),
        ]
    );
    assert_eq!(rig.terminals().len(), 1);
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert!(!rig.running());
    assert_eq!(rig.timers.live(), 0);
    // The next session hears nothing early.
    rig.standin.during_setup(|_| {});
    rig.listen();
}

#[test]
fn an_error_before_the_setup_returns_ends_the_session_after_listening_and_lets_the_microphone_go() {
    let rig = Rig::new();
    said_during_setup(&rig.standin, |ears| ears.task_error(203, "boom"));
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the failure", 2);
    rig.settle();
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            error("failed", failed_message(Some("boom"))),
        ]
    );
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert!(!rig.running());
    assert_eq!(rig.timers.live(), 0);
}

#[test]
fn a_session_ended_while_the_setup_has_not_returned_sends_what_was_heard_and_no_listening() {
    let rig = Rig::new();
    let (said_tx, said_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    rig.standin.during_setup(move |ears| {
        ears.result("hello", false);
        said_tx.send(()).unwrap();
        // The setup does not return until the test says.
        let _ = go_rx.lock().unwrap().recv_timeout(WAIT);
    });
    rig.core().start_dictation().unwrap();
    said_rx.recv_timeout(WAIT).expect("the setup did not run");
    rig.core().stop_dictation();
    go_tx.send(()).unwrap();
    rig.settle();
    // The session never listened: its end says what was heard, with nothing before it.
    assert_eq!(rig.events(), [final_text("hello")]);
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert!(!rig.running());
    rig.standin.during_setup(|_| {});
    rig.listen();
}

/// One call the recogniser makes.
#[derive(Clone, Copy)]
enum Say {
    Final(&'static str),
    Error(i64),
}

fn say_all(ears: &Arc<dyn Ears>, calls: &[Say]) {
    for call in calls {
        match *call {
            Say::Final(text) => ears.result(text, true),
            Say::Error(code) => ears.task_error(code, "detail"),
        }
    }
}

#[test]
fn the_first_end_the_recogniser_gives_is_the_sessions_end_before_and_after_listening() {
    let disabled = || error("dictation_disabled", dictation_disabled_message());
    let missing = || error("assets_missing", assets_missing_message());
    let cases: [(&[Say], DictationEvent); 8] = [
        (
            &[Say::Final("hello there"), Say::Error(201)],
            final_text("hello there"),
        ),
        (&[Say::Error(201), Say::Final("hello there")], disabled()),
        (&[Say::Error(201), Say::Error(102)], disabled()),
        (&[Say::Error(102), Say::Error(201)], missing()),
        (&[Say::Final("one"), Say::Final("two")], final_text("one")),
        (
            &[Say::Final("one"), Say::Error(102), Say::Error(201)],
            final_text("one"),
        ),
        // An error the session keeps listening through is no end, so it takes no place.
        (
            &[Say::Error(1110), Say::Final("hello there")],
            final_text("hello there"),
        ),
        (
            &[Say::Final("hello there"), Say::Error(1110)],
            final_text("hello there"),
        ),
    ];
    for (said, terminal) in cases {
        let expected = [DictationEvent::Listening, terminal];

        // Said while the setup that made the recogniser has not returned.
        let early = Rig::new();
        said_during_setup(&early.standin, move |ears| say_all(ears, said));
        early.core().start_dictation().unwrap();
        early.wait_for_events("the end of the session", 2);
        early.settle();

        // Said once the session listens.
        let late = Rig::new();
        late.listen();
        say_all(&late.ears(0), said);
        late.settle();

        for (moment, rig) in [("before", &early), ("after", &late)] {
            let what = format!("said {moment} listening: {:?}", rig.events());
            assert_eq!(rig.events(), expected, "{what}");
            assert_eq!(rig.terminals().len(), 1, "{what}");
            assert_eq!(rig.standin.count(&Call::LetGo(0)), 1, "{what}");
            assert!(!rig.running(), "{what}");
            assert_eq!(rig.timers.live(), 0, "{what}");
        }
    }
}

// --- what a listener may be held by ---------------------------------------------------------------

#[test]
fn a_listener_is_send_and_sync_by_its_own_promise() {
    // The session keeps the listener in its state, which timer threads and the recogniser's
    // callbacks reach. A listener that could not be sent would be made safe by the bound on the
    // trait, not by anything the session does: this fails to compile when the bound is gone.
    fn send_and_sync<T: ?Sized + Send + Sync>() {}
    send_and_sync::<dyn Listening>();
    send_and_sync::<Box<dyn Listening>>();
}

// --- B117: the microphone let go on every way out ------------------------------------------------

#[test]
fn the_microphone_is_let_go_on_every_way_out() {
    type Way = (&'static str, fn(&Rig));
    let ways: [Way; 7] = [
        ("a final text", |rig| rig.ears(0).result("t", true)),
        ("a recogniser error", |rig| rig.ears(0).task_error(203, "x")),
        ("a crashed callback", |rig| rig.ears(0).crashed()),
        ("a stop and its wait", |rig| {
            rig.core().stop_dictation();
            rig.timers.fire(1);
        }),
        ("the auto-stop and its wait", |rig| {
            rig.timers.fire(0);
            rig.standin.wait_for_call(Call::EndAudio(0), 1);
            rig.timers.fire(1);
        }),
        ("a cancel", |rig| rig.core().cancel_dictation()),
        ("a shutdown", |rig| rig.core().shutdown()),
    ];
    for (name, way) in ways {
        let rig = Rig::new();
        rig.listen();
        way(&rig);
        rig.settle();
        assert_eq!(rig.standin.count(&Call::LetGo(0)), 1, "{name}");
        assert!(!rig.running(), "{name}");
        assert_eq!(rig.timers.live(), 0, "{name}");
    }
}

#[test]
fn a_step_the_ui_thread_drops_ends_the_session_and_it_is_not_busy_for_ever() {
    // The window is gone before the session's first step runs.
    let rig = Rig::new();
    rig.main.drop_steps();
    rig.core().start_dictation().unwrap();
    assert!(!rig.running());
    assert_eq!(rig.terminals(), [error("failed", failed_message(None))]);
    rig.main.release();
    rig.listen();

    // The window is gone while the session is listening and is asked to stop: it ends with what
    // was heard, and is not left waiting for a final text that nothing will ask for.
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).result("heard", false);
    rig.main.drop_steps();
    rig.core().stop_dictation();
    assert!(!rig.running());
    assert_eq!(rig.terminals(), [final_text("heard")]);
    rig.main.release();
    rig.core().start_dictation().unwrap();
}

#[test]
fn a_shutdown_ends_the_session_and_does_not_wait_for_the_ui_thread() {
    let rig = Rig::new();
    rig.listen();
    rig.main.hold();
    let core = rig.core().clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        core.shutdown();
        let _ = done_tx.send(());
    });
    // The UI thread is held; a shutdown that waited for it would never return.
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("shutdown waited for the UI thread");
    thread.join().unwrap();
    assert!(!rig.running());
    // Nothing is sent to a window that is quitting, and nothing starts.
    assert_eq!(rig.events(), [DictationEvent::Listening]);
    let refused = busy(rig.core().start_dictation());
    assert_eq!(refused.message, "Arbor is quitting.");
    // The pane is not one of the three, so even a missing check could not open anything.
    assert_eq!(
        busy(rig.core().open_privacy_settings("camera")).message,
        "Arbor is quitting."
    );
    // Once the UI thread runs its steps, the microphone goes off.
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 0);
    rig.main.release();
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
}

#[test]
fn a_shutdown_that_overrides_a_stop_in_progress_ends_it_without_a_terminal_event() {
    let rig = Rig::new();
    rig.listen();
    rig.core().stop_dictation();
    rig.core().shutdown();
    rig.settle();
    assert!(!rig.running());
    assert_eq!(rig.events(), [DictationEvent::Listening]);
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
}

#[test]
fn a_session_started_inline_on_the_calling_thread_does_not_deadlock() {
    // With no UI thread of its own, every step runs inside the call that causes it.
    let timers = ManualTimers::new();
    let standin = Standin::new();
    let run = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(MainThread::inline())
        .start();
    run.core.start_dictation().unwrap();
    assert!(run.core.dictation_running());
    run.core.stop_dictation();
    standin.ears(0).result("inline", true);
    run.events.wait_until("the final text", |all| {
        all.iter()
            .any(|e| matches!(e, CoreEvent::Dictation(DictationEvent::Final { .. })))
    });
    assert!(!run.core.dictation_running());
    assert_eq!(standin.count(&Call::LetGo(0)), 1);
    run.core.start_dictation().unwrap();
}

#[test]
fn a_core_that_is_dropped_without_a_shutdown_still_ends_the_session() {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let main = FakeMain::new();
    let (_scratch, _events, _secrets, core) = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start_unguarded()
        .unwrap();
    core.start_dictation().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(0), 1);
    drop(core);
    main.flush();
    assert_eq!(standin.count(&Call::LetGo(0)), 1);
    assert_eq!(timers.live(), 0);
}

#[test]
fn a_thread_that_finds_another_in_the_sink_leaves_its_event_to_that_one() {
    let rig = Rig::new();
    rig.listen();
    // The first partial is held inside the app's sink, as a slow window would hold it.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let entered_tx = std::sync::Mutex::new(entered_tx);
    rig.run.events.on_event(move |event| {
        if matches!(event, CoreEvent::Dictation(DictationEvent::Partial { text }) if text == "one")
        {
            entered_tx.lock().unwrap().send(()).unwrap();
            let _ = release_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    let ears = rig.ears(0);
    let first = {
        let ears = ears.clone();
        std::thread::spawn(move || ears.result("one", false))
    };
    entered_rx
        .recv_timeout(WAIT)
        .expect("the first event reached the sink");
    // The second comes while the first is in the sink: its thread does not wait, and does not send
    // it before the first is done.
    ears.result("two", false);
    assert!(
        !rig.run
            .events
            .all()
            .contains(&CoreEvent::Dictation(partial("two"))),
        "an event was sent while the one before it was still in the sink"
    );
    release_tx.send(()).unwrap();
    first.join().unwrap();
    rig.wait_for_events("both partials", 3);
    assert_eq!(
        rig.events(),
        [DictationEvent::Listening, partial("one"), partial("two")]
    );
}

// --- a system that gives no thread for a wait ------------------------------------------------------

#[test]
fn a_stop_ends_at_once_with_what_was_heard_when_the_system_gives_no_timer() {
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).result("heard so far", false);
    rig.timers.refuse(true);
    rig.core().stop_dictation();
    rig.settle();
    // Nothing waits for a final text that no timer would stop waiting for.
    assert_eq!(
        rig.events(),
        [
            DictationEvent::Listening,
            partial("heard so far"),
            final_text("heard so far"),
        ]
    );
    assert!(!rig.running());
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    let log = rig.run.log();
    assert!(
        log.contains("no timer for the wait for the final text"),
        "{log}"
    );
    assert!(!log.contains("heard so far"), "{log}");
    // A cancel that follows does nothing, and the next session is not Busy.
    rig.core().cancel_dictation();
    rig.timers.refuse(false);
    rig.listen();
}

#[test]
fn a_session_whose_auto_stop_cannot_be_set_ends_as_failed_and_lets_the_microphone_go() {
    let rig = Rig::new();
    rig.timers.refuse(true);
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the failure", 1);
    rig.settle();
    // It does not listen without a limit.
    assert_eq!(rig.events(), [error("failed", failed_message(None))]);
    assert!(!rig.running());
    assert_eq!(rig.standin.count(&Call::MicrophoneOn(0)), 1);
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    let log = rig.run.log();
    assert!(log.contains("no timer for the auto-stop"), "{log}");
    rig.timers.refuse(false);
    rig.listen();
    assert_eq!(rig.timers.waits().len(), 1);
}

// --- timers of the app ---------------------------------------------------------------------------

#[test]
fn a_timer_that_is_dropped_never_runs_and_one_that_is_not_runs_once() {
    let timers = ThreadTimers::new();
    let ran = Arc::new(AtomicUsize::new(0));
    let count = ran.clone();
    let timer = timers
        .after(
            Duration::from_secs(60),
            Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    assert!(until(WAIT, || timers.running() == 1));
    drop(timer);
    assert!(until(WAIT, || timers.running() == 0));
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    let count = ran.clone();
    let _kept = timers
        .after(
            Duration::from_millis(10),
            Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    assert!(until(WAIT, || timers.running() == 0));
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[test]
fn no_timer_thread_outlives_its_session() {
    let timers = ThreadTimers::new();
    let standin = Standin::new();
    let main = FakeMain::new();
    let run = Setup::new()
        // The waits of the app: the thread would sleep for two minutes if nothing woke it.
        .with_timings(Timings::default())
        .with_dictation(arbor_core::dictation::Parts {
            platform: Arc::new(standin.clone()),
            timers: Arc::new(timers.clone()),
        })
        .with_main(main.handle())
        .start();
    run.core.start_dictation().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(0), 1);
    assert!(until(WAIT, || timers.running() == 1));
    // A cancel ends the thread at once.
    run.core.cancel_dictation();
    assert!(until(WAIT, || timers.running() == 0));

    // A stop swaps the auto-stop's thread for the wait's, and the final text ends that one.
    run.core.start_dictation().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(1), 1);
    assert!(until(WAIT, || timers.running() == 1));
    run.core.stop_dictation();
    assert!(until(WAIT, || timers.running() == 1));
    standin.ears(1).result("done", true);
    assert!(until(WAIT, || timers.running() == 0));
}

#[test]
fn with_the_real_timers_a_stop_with_no_final_text_ends_when_the_wait_is_over() {
    let standin = Standin::new();
    let main = FakeMain::new();
    let run = Setup::new()
        .with_dictation(arbor_core::dictation::Parts {
            platform: Arc::new(standin.clone()),
            timers: Arc::new(ThreadTimers::new()),
        })
        .with_main(main.handle())
        .start();
    run.core.start_dictation().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(0), 1);
    standin.ears(0).result("so far", false);
    run.core.stop_dictation();
    run.events.wait_until("the end of the wait", |all| {
        all.iter()
            .any(|e| matches!(e, CoreEvent::Dictation(DictationEvent::Final { .. })))
    });
    main.flush();
    let ended: Vec<_> = run
        .events
        .all()
        .into_iter()
        .filter(|e| matches!(e, CoreEvent::Dictation(DictationEvent::Final { .. })))
        .collect();
    assert_eq!(ended.len(), 1);
    assert_eq!(standin.count(&Call::LetGo(0)), 1);
}

/// Writes into a list, and panics once, at the first line that holds `at`.
struct PanicsOnce {
    lines: Arc<Mutex<Vec<String>>>,
    at: &'static str,
    done: bool,
}

impl arbor_core::log::LogOutput for PanicsOnce {
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        self.lines.lock().unwrap().push(line.to_string());
        if !self.done && line.contains(self.at) {
            self.done = true;
            panic!("the log output panicked");
        }
        Ok(())
    }
}

/// What a timer's closure does after the session has caught its own panic can panic too (the
/// line it logs, the event it sends): that is caught on the timer's thread, logged with the
/// thread's name and what it was doing, and the thread ends in its own way.
#[test]
fn a_panic_that_gets_out_of_a_dictation_timers_closure_is_logged_on_its_thread() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = arbor_core::log::LogWriter::with_output(
        Ok(Box::new(PanicsOnce {
            lines: Arc::clone(&lines),
            at: "a callback of the session panicked",
            done: false,
        })),
        "the test log",
        arbor_core::log::Level::Info,
        common::fixed_clock(),
        Box::new(|_| {}),
    );
    let standin = Standin::new();
    let main = FakeMain::new();
    let timers = ThreadTimers::new();
    let events = Arc::new(core_support::Events::default());
    // The event that ends the session panics in the app's code, once.
    let sent = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&sent);
    events.on_event(move |event| {
        if matches!(event, CoreEvent::Dictation(DictationEvent::Final { .. }))
            && counted.fetch_add(1, Ordering::SeqCst) == 0
        {
            panic!("the app's event handler panicked");
        }
    });
    let dictation = arbor_core::dictation::Dictation::new(
        main.handle(),
        events.clone(),
        log,
        arbor_core::dictation::Parts {
            platform: Arc::new(standin.clone()),
            timers: Arc::new(timers.clone()),
        },
        arbor_core::dictation::Waits {
            auto_stop: Duration::from_secs(60),
            final_wait: Duration::from_millis(30),
        },
    );
    dictation.start().unwrap();
    standin.wait_for_call(Call::MicrophoneOn(0), 1);
    standin.ears(0).result("so far", false);
    // No final text comes: the end of the wait that follows the stop is the timer's closure.
    dictation.stop();
    assert!(until(WAIT, || sent.load(Ordering::SeqCst) == 1));
    assert!(until(WAIT, || timers.running() == 0));
    let all = lines.lock().unwrap().join("\n");
    assert!(
        all.contains("a callback of the session panicked"),
        "the session's own catch: {all}"
    );
    assert!(
        all.contains(
            "thread 'arbor-dictation-timer' panicked while running a dictation timer: \
             the log output panicked"
        ),
        "{all}"
    );
}

#[test]
fn with_the_real_timers_the_auto_stop_asks_for_the_final_text() {
    let standin = Standin::new();
    let main = FakeMain::new();
    let mut timings = Timings::fast();
    timings.dictation_auto_stop = Duration::from_millis(20);
    // The final text is given before this wait is over, however slow the machine is.
    timings.dictation_final_wait = Duration::from_secs(60);
    let run = Setup::new()
        .with_timings(timings)
        .with_dictation(arbor_core::dictation::Parts {
            platform: Arc::new(standin.clone()),
            timers: Arc::new(ThreadTimers::new()),
        })
        .with_main(main.handle())
        .start();
    run.core.start_dictation().unwrap();
    standin.wait_for_call(Call::EndAudio(0), 1);
    standin.ears(0).result("auto", true);
    run.events.wait_until("the final text", |all| {
        all.iter().any(
            |e| matches!(e, CoreEvent::Dictation(DictationEvent::Final { text }) if text == "auto"),
        )
    });
}

// --- B18: what fails -----------------------------------------------------------------------------

#[test]
fn a_refused_question_ends_with_v063s_text_and_the_next_start_goes_through() {
    let rig = Rig::new();
    rig.standin.speech(Answer::Now(Permission::Denied));
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the refusal", 1);
    assert_eq!(
        rig.events(),
        [error("speech_denied", speech_denied_message())]
    );
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.count(&Call::MicrophoneAsked), 0);

    rig.standin.speech(Answer::Now(Permission::Granted));
    rig.standin.microphone(Answer::Now(Permission::Denied));
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the second refusal", 2);
    assert_eq!(
        rig.events()[1],
        error("microphone_denied", microphone_denied_message())
    );
    assert_eq!(rig.standin.microphone_switched_on(), 0);

    // A question the system gave nothing to ask with ends as failed.
    rig.standin.microphone(Answer::Now(Permission::Unusable));
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the third end", 3);
    assert_eq!(rig.events()[2], error("failed", failed_message(None)));
    rig.standin.microphone(Answer::Now(Permission::Granted));
    rig.listen();
}

#[test]
fn a_recogniser_error_ends_with_its_code_and_v063s_text() {
    let cases: [(i64, &str, DictationEvent); 4] = [
        (
            201,
            "dictation off",
            error("dictation_disabled", dictation_disabled_message()),
        ),
        (
            102,
            "no assets",
            error(
                "assets_missing",
                arbor_core::dictation::assets_missing_message(),
            ),
        ),
        (
            1700,
            "denied",
            error("speech_denied", speech_denied_message()),
        ),
        (
            203,
            "Network lost",
            error("failed", failed_message(Some("Network lost"))),
        ),
    ];
    for (code, detail, expected) in cases {
        let rig = Rig::new();
        rig.listen();
        rig.ears(0).task_error(code, detail);
        assert_eq!(rig.terminals(), [expected], "code {code}");
        rig.settle();
        assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    }
    // An error while nothing was heard yet and no stop was asked is not an end.
    let rig = Rig::new();
    rig.listen();
    rig.ears(0).task_error(1110, "no speech");
    assert_eq!(rig.terminals(), []);
    assert!(rig.running());
    // With words heard, any other error keeps them.
    rig.ears(0).result("kept", false);
    rig.ears(0).task_error(203, "boom");
    assert_eq!(rig.terminals(), [final_text("kept")]);
}

#[test]
fn a_listening_that_cannot_start_ends_with_its_error() {
    let rig = Rig::new();
    rig.standin
        .setup(ListenSetup::Fails("unavailable", unavailable_message()));
    rig.core().start_dictation().unwrap();
    rig.wait_for_events("the failure", 1);
    assert_eq!(rig.events(), [error("unavailable", unavailable_message())]);
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.microphone_switched_on(), 0);
    rig.standin.setup(ListenSetup::Works);
    rig.listen();
}

#[test]
fn a_system_without_dictation_refuses_every_start_and_ignores_stop_and_cancel() {
    let timers = ManualTimers::new();
    let run = Setup::new()
        .with_dictation(arbor_core::dictation::Parts {
            platform: Arc::new(Unsupported),
            timers: Arc::new(timers),
        })
        .start();
    let refused = run.core.start_dictation().unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Io);
    assert_eq!(refused.message, "Dictation is only available on macOS");
    run.core.stop_dictation();
    run.core.cancel_dictation();
    assert!(!run.core.dictation_running());
}

// --- callbacks -----------------------------------------------------------------------------------

#[test]
fn a_panic_in_a_callback_is_caught_logged_and_ends_the_session_as_failed() {
    let rig = Rig::new();
    rig.listen();
    // The app's sink panics on the first partial result, inside the recogniser's callback.
    let panics = Arc::new(AtomicUsize::new(0));
    let seen = panics.clone();
    rig.run.events.on_event(move |event| {
        if matches!(event, CoreEvent::Dictation(DictationEvent::Partial { .. }))
            && seen.fetch_add(1, Ordering::SeqCst) == 0
        {
            panic!("the app's sink failed");
        }
    });
    rig.ears(0).result("a secret phrase", false);
    assert_eq!(panics.load(Ordering::SeqCst), 1);
    // The failure is the session's end, and it was sent: the outbox did not stay stuck.
    assert_eq!(rig.terminals(), [error("failed", failed_message(None))]);
    assert!(!rig.running());
    rig.settle();
    assert_eq!(rig.standin.count(&Call::LetGo(0)), 1);
    assert!(rig.run.log().contains("callback of the session panicked"));
    // The next session works.
    rig.listen();
}

#[test]
fn no_heard_text_is_in_the_log_or_in_an_error() {
    let secret = "my secret phrase";
    let rig = Rig::new();
    rig.listen();
    let ears = rig.ears(0);
    ears.result(secret, false);
    ears.audio(true);
    ears.task_error(203, "boom");
    // Each way an error is made, with the text heard.
    let rig_two = Rig::new();
    rig_two.listen();
    rig_two.ears(0).result(secret, false);
    rig_two.core().cancel_dictation();
    rig_two.listen();
    rig_two.ears(1).crashed();
    rig_two.settle();
    rig.settle();
    for rig in [&rig, &rig_two] {
        assert!(!rig.run.log().contains(secret), "{}", rig.run.log());
        for event in rig.events() {
            if let DictationEvent::Error { message, .. } = event {
                assert!(!message.contains(secret));
            }
        }
    }
}
