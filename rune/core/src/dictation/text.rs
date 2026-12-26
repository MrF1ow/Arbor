//! What dictation says and decides, with no session and no system call: the texts the screen
//! shows, and how the recogniser's results and errors become events.

use crate::events::DictationEvent;

pub fn dictation_unavailable_message() -> String {
    "Dictation is only available on macOS".into()
}

pub fn microphone_denied_message() -> String {
    "Arbor needs microphone access for dictation. Turn it on in System Settings › Privacy & Security › Microphone.".into()
}

pub fn speech_denied_message() -> String {
    "Arbor needs speech recognition access for dictation. Turn it on in System Settings › Privacy & Security › Speech Recognition.".into()
}

pub fn unavailable_message() -> String {
    "Speech recognition isn't available for your language right now.".into()
}

pub fn failed_message(detail: Option<&str>) -> String {
    match detail {
        Some(d) if !d.is_empty() => format!("Dictation stopped unexpectedly. ({d})"),
        _ => "Dictation stopped unexpectedly.".into(),
    }
}

pub fn no_audio_message() -> String {
    "Arbor didn't get any sound from the microphone. Check the input device in System Settings › Sound.".into()
}

pub fn no_speech_message() -> String {
    "Arbor didn't catch any words. Try again, speaking a little closer to the microphone.".into()
}

pub fn dictation_disabled_message() -> String {
    "Dictation is turned off in macOS. Turn it on in System Settings › Keyboard › Dictation.".into()
}

pub fn assets_missing_message() -> String {
    "The speech recognition language isn't downloaded. Turn on Dictation in System Settings › Keyboard › Dictation and download your language.".into()
}

/// True when a PCM channel has a sample louder than digital silence.
/// The step keeps the microphone tap from scanning every frame.
pub fn channel_is_audible(samples: &[f32]) -> bool {
    if samples.is_empty() {
        return false;
    }
    let step = (samples.len() / 32).max(1);
    let mut index = 0;
    while index < samples.len() {
        if samples[index].abs() > 0.015 {
            return true;
        }
        index += step;
    }
    false
}

/// Maps an `SFSpeechRecognitionTask` error onto a terminal event.
/// `None` means the session should keep listening.
pub fn speech_task_terminal(
    stopping: bool,
    last_partial: &str,
    code: i64,
    detail: &str,
) -> Option<DictationEvent> {
    match code {
        // The task was canceled. Keep whatever was already heard.
        301 => Some(DictationEvent::Final {
            text: last_partial.to_string(),
        }),
        // "Failed to recognize any speech." Ignore this while still listening
        // so a spurious early error does not wipe the session.
        1110 if stopping || !last_partial.trim().is_empty() => Some(DictationEvent::Final {
            text: last_partial.to_string(),
        }),
        1110 => None,
        // Siri or Dictation is disabled.
        201 => Some(error_event(
            "dictation_disabled",
            dictation_disabled_message(),
        )),
        // Speech assets are not installed for this language.
        102 => Some(error_event("assets_missing", assets_missing_message())),
        // The recognition request is not authorized.
        1700 => Some(error_event("speech_denied", speech_denied_message())),
        _ => Some(terminal_for_task_error(
            stopping,
            last_partial,
            Some(detail),
        )),
    }
}

/// An empty final transcript becomes an error that says why, so a silent session never ends quietly.
pub fn finish_event(event: DictationEvent, audio_buffers: u64) -> DictationEvent {
    match event {
        DictationEvent::Final { ref text } if text.trim().is_empty() => {
            if audio_buffers == 0 {
                error_event("no_audio", no_audio_message())
            } else {
                error_event("no_speech", no_speech_message())
            }
        }
        other => other,
    }
}

pub fn error_event(code: &str, message: String) -> DictationEvent {
    DictationEvent::Error {
        code: code.into(),
        message,
    }
}

/// Maps Speech task errors to a terminal event (final transcript vs hard failure).
pub fn terminal_for_task_error(
    stopping: bool,
    last_partial: &str,
    detail: Option<&str>,
) -> DictationEvent {
    if stopping || !last_partial.is_empty() {
        DictationEvent::Final {
            text: last_partial.to_string(),
        }
    } else {
        error_event("failed", failed_message(detail))
    }
}

/// What a recogniser result changes: the text heard so far, and the event it gives, if any.
pub struct RecognizerResultDecision {
    pub last_partial: String,
    pub event: Option<DictationEvent>,
}

pub fn apply_recognizer_result(
    last_partial: &str,
    text: &str,
    is_final: bool,
) -> RecognizerResultDecision {
    let incoming_blank = text.trim().is_empty();
    let prior_non_blank = !last_partial.trim().is_empty();

    if incoming_blank {
        if is_final {
            if prior_non_blank {
                let kept = last_partial.to_string();
                RecognizerResultDecision {
                    last_partial: kept.clone(),
                    event: Some(DictationEvent::Final { text: kept }),
                }
            } else {
                RecognizerResultDecision {
                    last_partial: String::new(),
                    event: Some(DictationEvent::Final {
                        text: String::new(),
                    }),
                }
            }
        } else {
            RecognizerResultDecision {
                last_partial: last_partial.to_string(),
                event: None,
            }
        }
    } else {
        let updated = text.to_string();
        let event = if is_final {
            DictationEvent::Final {
                text: updated.clone(),
            }
        } else {
            DictationEvent::Partial {
                text: updated.clone(),
            }
        };
        RecognizerResultDecision {
            last_partial: updated,
            event: Some(event),
        }
    }
}
