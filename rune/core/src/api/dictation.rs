//! The dictation group: speech to text for the chat composer. [`Core`] owns the one session
//! ([`crate::dictation`]); these functions are its calls, typed. What the session says
//! (`Listening`, `Partial`, one `Final` or `Error`) goes out as events, never as an answer here.
//!
//! All four are on a thread of their own, so a full pool never delays them. The two stops answer
//! while Arbor quits; starting and opening a pane are refused as `Busy` "Arbor is quitting.".

use crate::api::{call, CANCEL_DICTATION, OPEN_PRIVACY_SETTINGS, START_DICTATION, STOP_DICTATION};
use crate::error::ApiError;
use crate::Core;

/// Starts listening and turning speech into events. A program that is not an app bundle with both
/// usage descriptions gets the denied event of the first one it lacks, and nothing is asked of the
/// system.
///
/// Errors: `Busy` "Dictation is already running." while a session is.
pub fn start_dictation(core: &Core) -> Result<(), ApiError> {
    call(core, &START_DICTATION, (), |core, ()| {
        core.start_dictation()
    })
}

/// Asks the session for its final text. Does nothing when none runs.
pub fn stop_dictation(core: &Core) -> Result<(), ApiError> {
    call(core, &STOP_DICTATION, (), |core, ()| {
        core.stop_dictation();
        Ok(())
    })
}

/// Ends the session and sends nothing. Does nothing when none runs.
pub fn cancel_dictation(core: &Core) -> Result<(), ApiError> {
    call(core, &CANCEL_DICTATION, (), |core, ()| {
        core.cancel_dictation();
        Ok(())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPrivacySettingsArgs {
    /// `microphone`, `speech` or `dictation`.
    pub pane: String,
}

/// Opens that pane of System Settings.
///
/// Errors: `Invalid` "Unknown privacy pane: <pane>" for any other name; `Io` when the pane can't
/// be opened, and everywhere but macOS.
pub fn open_privacy_settings(core: &Core, args: OpenPrivacySettingsArgs) -> Result<(), ApiError> {
    call(core, &OPEN_PRIVACY_SETTINGS, args, |core, args| {
        core.open_privacy_settings(&args.pane)
    })
}
