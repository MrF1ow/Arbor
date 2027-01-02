//! The dictation group of `arbor_core::api`, through a started Core. A test program is not an app
//! bundle, so the system's own recogniser is never asked: the first test runs Core the ordinary way
//! and gets the denied event, and the rest give Core a stand-in for the system (see
//! `common::dictation`). `open_privacy_settings` is tested up to the link it would open: nothing
//! here opens a pane of System Settings.

mod common;
mod core_support;

use arbor_core::api::dictation::*;
use arbor_core::dictation::{privacy_command, speech_denied_message};
use arbor_core::events::{CoreEvent, DictationEvent};
use arbor_core::{ErrorKind, MainThread};
use common::dictation::{parts, FakeMain, ManualTimers, Standin};
use common::library_in;
use core_support::{Running, Setup};

fn dictation_events(run: &Running) -> Vec<DictationEvent> {
    run.events
        .all()
        .into_iter()
        .filter_map(|e| match e {
            CoreEvent::Dictation(event) => Some(event),
            _ => None,
        })
        .collect()
}

fn wait_for_events(run: &Running, what: &str, count: usize) {
    run.events.wait_until(what, |all| {
        all.iter()
            .filter(|e| matches!(e, CoreEvent::Dictation(_)))
            .count()
            >= count
    });
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "dictation is only on macOS")]
fn the_dictation_group_on_a_program_that_is_not_a_bundle_gets_the_denied_message_and_a_pane_is_checked_up_to_its_link(
) {
    // Core the ordinary way: its own platform, which looks at the bundle before it asks anything.
    let run = Setup::new().with_main(MainThread::inline()).start();
    // Dictation has nothing to do with a library: a call makes nothing in one.
    let root = library_in(&run.scratch, "lib");
    for round in 1..=2 {
        start_dictation(&run.core).unwrap();
        wait_for_events(&run, "the denied event", round);
        assert!(!run.core.dictation_running());
    }
    let denied = DictationEvent::Error {
        code: "speech_denied".into(),
        message: speech_denied_message(),
    };
    assert_eq!(dictation_events(&run), [denied.clone(), denied]);
    // With no session the two stops have nothing to end, and say so by doing nothing.
    stop_dictation(&run.core).unwrap();
    cancel_dictation(&run.core).unwrap();
    assert_eq!(dictation_events(&run).len(), 2);

    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);

    // A pane that is none of the three is refused before anything is started.
    let error = open_privacy_settings(
        &run.core,
        OpenPrivacySettingsArgs {
            pane: "camera".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Unknown privacy pane: camera")
    );
    // The three it would open, each as the program `open` with its link: described, not started.
    for (pane, link) in [
        (
            "microphone",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        ),
        (
            "speech",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition",
        ),
        (
            "dictation",
            "x-apple.systempreferences:com.apple.Keyboard-Settings.extension?Dictation",
        ),
    ] {
        assert_eq!(
            privacy_command(pane).unwrap().display(),
            format!("open {link}")
        );
    }
}

#[test]
fn a_second_start_is_busy_a_stop_gives_the_final_text_and_a_cancel_sends_nothing() {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let main = FakeMain::new();
    let run = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start();

    start_dictation(&run.core).unwrap();
    wait_for_events(&run, "the session to listen", 1);
    let busy = start_dictation(&run.core).unwrap_err();
    assert_eq!(
        (busy.kind, busy.message.as_str()),
        (ErrorKind::Busy, "Dictation is already running.")
    );

    // A stop asks for the recogniser's last word; it comes as the one `Final`.
    let ears = standin.ears(0);
    ears.result("hello wor", false);
    stop_dictation(&run.core).unwrap();
    ears.result("hello world", true);
    main.at_rest();
    assert_eq!(
        dictation_events(&run),
        [
            DictationEvent::Listening,
            DictationEvent::Partial {
                text: "hello wor".into()
            },
            DictationEvent::Final {
                text: "hello world".into()
            },
        ]
    );
    assert!(!run.core.dictation_running());

    // A cancel ends the next session and sends nothing more.
    start_dictation(&run.core).unwrap();
    wait_for_events(&run, "the second session to listen", 4);
    cancel_dictation(&run.core).unwrap();
    main.flush();
    assert!(!run.core.dictation_running());
    assert_eq!(dictation_events(&run).len(), 4);
    start_dictation(&run.core).unwrap();
}

#[test]
fn while_arbor_quits_the_stops_answer_and_a_start_or_a_pane_is_busy() {
    let standin = Standin::new();
    let timers = ManualTimers::new();
    let main = FakeMain::new();
    let run = Setup::new()
        .with_dictation(parts(&standin, &timers))
        .with_main(main.handle())
        .start();
    start_dictation(&run.core).unwrap();
    wait_for_events(&run, "the session to listen", 1);
    run.core.begin_quit();
    stop_dictation(&run.core).unwrap();
    cancel_dictation(&run.core).unwrap();
    for refused in [
        start_dictation(&run.core).unwrap_err(),
        open_privacy_settings(
            &run.core,
            OpenPrivacySettingsArgs {
                pane: "camera".into(),
            },
        )
        .unwrap_err(),
    ] {
        assert_eq!(
            (refused.kind, refused.message.as_str()),
            (ErrorKind::Busy, "Arbor is quitting.")
        );
    }
}
