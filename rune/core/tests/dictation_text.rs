//! What dictation says and decides, apart from the session that uses it: the texts, how a
//! recogniser's answer or error becomes an event, and where the privacy panes are. These are
//! v0.6.3's tests of `dictation.rs`, kept as they were except where a function's result changed
//! type.

mod common;

use arbor_core::dictation::{
    apply_recognizer_result, assets_missing_message, channel_is_audible,
    dictation_disabled_message, dictation_unavailable_message, error_event, failed_message,
    finish_event, microphone_denied_message, no_audio_message, no_speech_message,
    privacy_settings_url, speech_denied_message, speech_task_terminal, terminal_for_task_error,
    unavailable_message,
};
use arbor_core::events::DictationEvent;
use arbor_core::ErrorKind;
use serde_json::json;

#[test]
fn event_json_shapes() {
    let listening = serde_json::to_value(DictationEvent::Listening).unwrap();
    assert_eq!(listening, json!({"kind":"listening"}));

    let partial = serde_json::to_value(DictationEvent::Partial {
        text: "hello".into(),
    })
    .unwrap();
    assert_eq!(partial, json!({"kind":"partial","text":"hello"}));

    let final_ev = serde_json::to_value(DictationEvent::Final {
        text: "done".into(),
    })
    .unwrap();
    assert_eq!(final_ev, json!({"kind":"final","text":"done"}));

    let error = serde_json::to_value(DictationEvent::Error {
        code: "failed".into(),
        message: "Dictation stopped unexpectedly.".into(),
    })
    .unwrap();
    assert_eq!(
        error,
        json!({
            "kind":"error",
            "code":"failed",
            "message":"Dictation stopped unexpectedly."
        })
    );
}

#[test]
fn error_message_mapping() {
    assert_eq!(
        microphone_denied_message(),
        "Arbor needs microphone access for dictation. Turn it on in System Settings › Privacy & Security › Microphone."
    );
    assert_eq!(
        speech_denied_message(),
        "Arbor needs speech recognition access for dictation. Turn it on in System Settings › Privacy & Security › Speech Recognition."
    );
    assert_eq!(
        unavailable_message(),
        "Speech recognition isn't available for your language right now."
    );
    assert_eq!(failed_message(None), "Dictation stopped unexpectedly.");
    assert_eq!(
        failed_message(Some("Network lost")),
        "Dictation stopped unexpectedly. (Network lost)"
    );
}

/// The texts v0.6.3 has besides the five its own test names.
#[test]
fn the_other_texts_are_v063s() {
    assert_eq!(
        dictation_unavailable_message(),
        "Dictation is only available on macOS"
    );
    assert_eq!(
        no_audio_message(),
        "Arbor didn't get any sound from the microphone. Check the input device in System Settings › Sound."
    );
    assert_eq!(
        no_speech_message(),
        "Arbor didn't catch any words. Try again, speaking a little closer to the microphone."
    );
    assert_eq!(
        dictation_disabled_message(),
        "Dictation is turned off in macOS. Turn it on in System Settings › Keyboard › Dictation."
    );
    assert_eq!(
        assets_missing_message(),
        "The speech recognition language isn't downloaded. Turn on Dictation in System Settings › Keyboard › Dictation and download your language."
    );
    assert_eq!(failed_message(Some("")), "Dictation stopped unexpectedly.");
}

#[test]
fn privacy_settings_url_mapping() {
    assert_eq!(
        privacy_settings_url("microphone").unwrap(),
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
    );
    assert_eq!(
        privacy_settings_url("speech").unwrap(),
        "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition"
    );
    assert_eq!(
        privacy_settings_url("dictation").unwrap(),
        "x-apple.systempreferences:com.apple.Keyboard-Settings.extension?Dictation"
    );
    // An argument that must be one of a fixed set and isn't fails as `Invalid`, with v0.6.3's text.
    let refused = privacy_settings_url("camera").unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Invalid);
    assert_eq!(refused.message, "Unknown privacy pane: camera");
}

#[test]
fn channel_is_audible_ignores_digital_silence() {
    assert!(!channel_is_audible(&[]));
    assert!(!channel_is_audible(&[0.0, 0.0, 0.001]));
    assert!(channel_is_audible(&[0.0, 0.0, 0.2]));
}

#[test]
fn speech_task_terminal_cases() {
    assert_eq!(speech_task_terminal(false, "", 1110, "no speech"), None);
    assert_eq!(
        speech_task_terminal(true, "", 1110, "no speech"),
        Some(DictationEvent::Final { text: "".into() })
    );
    assert_eq!(
        speech_task_terminal(false, "hello", 1110, "no speech"),
        Some(DictationEvent::Final {
            text: "hello".into()
        })
    );
    assert_eq!(
        speech_task_terminal(true, "hi", 301, "canceled"),
        Some(DictationEvent::Final { text: "hi".into() })
    );
    assert_eq!(
        speech_task_terminal(false, "", 201, "disabled"),
        Some(DictationEvent::Error {
            code: "dictation_disabled".into(),
            message: dictation_disabled_message(),
        })
    );
    assert_eq!(
        speech_task_terminal(false, "", 102, "assets"),
        Some(DictationEvent::Error {
            code: "assets_missing".into(),
            message: assets_missing_message(),
        })
    );
    assert_eq!(
        speech_task_terminal(false, "", 1700, "denied"),
        Some(DictationEvent::Error {
            code: "speech_denied".into(),
            message: speech_denied_message(),
        })
    );
    assert_eq!(
        speech_task_terminal(false, "kept", 203, "boom"),
        Some(DictationEvent::Final {
            text: "kept".into()
        })
    );
}

#[test]
fn terminal_for_task_error_cases() {
    assert_eq!(
        terminal_for_task_error(false, "", Some("x")),
        DictationEvent::Error {
            code: "failed".into(),
            message: "Dictation stopped unexpectedly. (x)".into(),
        }
    );
    assert_eq!(
        terminal_for_task_error(false, "hello", Some("x")),
        DictationEvent::Final {
            text: "hello".into(),
        }
    );
    assert_eq!(
        terminal_for_task_error(true, "", Some("x")),
        DictationEvent::Final { text: "".into() }
    );
    assert_eq!(
        terminal_for_task_error(true, "hi", None),
        DictationEvent::Final { text: "hi".into() }
    );
}

#[test]
fn finish_event_cases() {
    assert_eq!(
        finish_event(DictationEvent::Final { text: "hi".into() }, 0),
        DictationEvent::Final { text: "hi".into() }
    );
    assert_eq!(
        finish_event(DictationEvent::Final { text: "  ".into() }, 0),
        DictationEvent::Error {
            code: "no_audio".into(),
            message: no_audio_message(),
        }
    );
    assert_eq!(
        finish_event(DictationEvent::Final { text: "".into() }, 12),
        DictationEvent::Error {
            code: "no_speech".into(),
            message: no_speech_message(),
        }
    );
    let failed = error_event("failed", failed_message(None));
    assert_eq!(finish_event(failed.clone(), 0), failed);
}

#[test]
fn apply_recognizer_result_cases() {
    let d = apply_recognizer_result("", "hello", false);
    assert_eq!(d.last_partial, "hello");
    assert_eq!(
        d.event,
        Some(DictationEvent::Partial {
            text: "hello".into()
        })
    );

    let d = apply_recognizer_result("hel", "hello", true);
    assert_eq!(d.last_partial, "hello");
    assert_eq!(
        d.event,
        Some(DictationEvent::Final {
            text: "hello".into()
        })
    );

    let d = apply_recognizer_result("hello", "  ", false);
    assert_eq!(d.last_partial, "hello");
    assert_eq!(d.event, None);

    let d = apply_recognizer_result("hello", "", true);
    assert_eq!(d.last_partial, "hello");
    assert_eq!(
        d.event,
        Some(DictationEvent::Final {
            text: "hello".into()
        })
    );

    let d = apply_recognizer_result("hello", "   ", true);
    assert_eq!(d.last_partial, "hello");
    assert_eq!(
        d.event,
        Some(DictationEvent::Final {
            text: "hello".into()
        })
    );

    let d = apply_recognizer_result("", "", true);
    assert_eq!(d.last_partial, "");
    assert_eq!(d.event, Some(DictationEvent::Final { text: "".into() }));

    let d = apply_recognizer_result("", "", false);
    assert_eq!(d.last_partial, "");
    assert_eq!(d.event, None);

    let d = apply_recognizer_result("", "   ", true);
    assert_eq!(d.last_partial, "");
    assert_eq!(d.event, Some(DictationEvent::Final { text: "".into() }));
}
