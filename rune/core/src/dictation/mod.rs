//! Dictation: speech to text for the chat composer, as v0.6.3 does it, with one session at a time
//! per Core.
//!
//! * [`Dictation`] is the session and its rules (`session.rs`); Core owns one and its calls are
//!   `Core::start_dictation`, `stop_dictation`, `cancel_dictation` and `open_privacy_settings`.
//! * [`Platform`] is what the session asks of the system (`platform.rs`): the real one is the
//!   macOS speech and audio code (`macos.rs`), which looks at its own program's bundle before it
//!   asks or listens, as `platform.rs` describes; tests use a stand-in.
//! * The texts and the recogniser's decisions (`text.rs`) and the privacy panes (`privacy.rs`)
//!   are v0.6.3's.
//!
//! What each call sends is [`DictationEvent`]s, through Core's sink.

#[cfg(target_os = "macos")]
mod macos;
mod platform;
mod privacy;
mod session;
mod text;
mod timers;

use std::sync::Arc;

pub use platform::{
    clear, decide, Cleared, Declared, Denied, Ears, ListenError, Listening, OnMain, Permission,
    Platform, Unsupported,
};
pub use privacy::{
    open_privacy_settings, privacy_command, privacy_settings_url, run_opener, OPENER, OPEN_DEADLINE,
};
pub use session::{Dictation, Parts, Waits};
pub use text::{
    apply_recognizer_result, assets_missing_message, channel_is_audible,
    dictation_disabled_message, dictation_unavailable_message, error_event, failed_message,
    finish_event, microphone_denied_message, no_audio_message, no_speech_message,
    speech_denied_message, speech_task_terminal, terminal_for_task_error, unavailable_message,
    RecognizerResultDecision,
};
pub use timers::{ThreadTimers, Timer, Timers};

pub use crate::events::DictationEvent;

/// The system's platform and clock: what the app runs with.
pub fn system_parts() -> Parts {
    #[cfg(target_os = "macos")]
    let platform: Arc<dyn Platform> = Arc::new(macos::System);
    #[cfg(not(target_os = "macos"))]
    let platform: Arc<dyn Platform> = Arc::new(Unsupported);
    Parts {
        platform,
        timers: Arc::new(ThreadTimers::new()),
    }
}
