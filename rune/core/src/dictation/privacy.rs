//! The privacy panes of System Settings that dictation points the user to, and opening one.

use std::time::Duration;

use super::text::dictation_unavailable_message;
use crate::error::ApiError;
use crate::log::{Level, LogWriter};
use crate::process::{self, Command, End, RunOptions};

/// The program that opens a link in the app that handles it.
pub const OPENER: &str = "open";

/// How long `open` may take to hand the link over before it is killed. It returns at once.
pub const OPEN_DEADLINE: Duration = Duration::from_secs(10);

/// The link of the System Settings pane named `pane` (`microphone`, `speech` or `dictation`).
///
/// Errors: `Invalid` with v0.6.3's text for any other name.
pub fn privacy_settings_url(pane: &str) -> Result<&'static str, ApiError> {
    match pane {
        "microphone" => {
            Ok("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        }
        "speech" => {
            Ok("x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition")
        }
        "dictation" => {
            Ok("x-apple.systempreferences:com.apple.Keyboard-Settings.extension?Dictation")
        }
        _ => Err(ApiError::invalid(format!("Unknown privacy pane: {pane}"))),
    }
}

/// The child that opens the pane named `pane`. Nothing is started.
pub fn privacy_command(pane: &str) -> Result<Command, ApiError> {
    Ok(Command::new(OPENER).arg(privacy_settings_url(pane)?))
}

/// Opens the pane named `pane` in System Settings, and waits for the child that did it, so none
/// is left behind.
///
/// Errors: `Invalid` for a pane that isn't one of the three; `Io` when the program can't be
/// started, and everywhere but macOS.
pub fn open_privacy_settings(pane: &str, log: &LogWriter) -> Result<(), ApiError> {
    if !cfg!(target_os = "macos") {
        return Err(ApiError::io(dictation_unavailable_message()));
    }
    run_opener(privacy_command(pane)?, log)
}

/// Runs `command` to its end through the process module, as the opener of a pane. A child that
/// ends badly is logged; v0.6.3 never looked, and the call has answered by then.
#[doc(hidden)]
pub fn run_opener(command: Command, log: &LogWriter) -> Result<(), ApiError> {
    let finished = process::run(command, RunOptions::new().deadline(OPEN_DEADLINE))
        .map_err(|e| ApiError::io(e.to_string()))?;
    match finished.end {
        End::Exited(status) if status.success() => {}
        End::Exited(status) => log.log(
            Level::Warn,
            "dictation",
            &format!("opening System Settings ended with {status}"),
        ),
        _ => log.log(
            Level::Warn,
            "dictation",
            "opening System Settings was stopped before it ended",
        ),
    }
    Ok(())
}
