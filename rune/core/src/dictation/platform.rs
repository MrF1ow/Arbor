//! What dictation asks of the system, as a small interface: whether the app may ask at all, the
//! two permission questions, starting to listen, ending the audio and letting go. The session's
//! rules (`session.rs`) are on this side of it and are tested with a stand-in; the real
//! implementation (`macos.rs`) is the only code that names the system's speech and audio classes.
//!
//! # No asking without the bundle check
//!
//! Asking macOS for speech recognition or the microphone from a program that is not an app
//! bundle with usage descriptions shows a permission prompt in the name of whatever started the
//! program (the terminal), or switches the microphone on where that program already has the
//! permission. So every method of [`Platform`] that asks takes a [`Cleared`], the proof that the
//! platform's own [`Platform::declared`] (the main bundle's `Info.plist`, which asks nobody) has
//! both usage descriptions, and [`clear`] makes it. A program without both gets the denied event
//! of the one that is missing (speech first, as the questions are asked) and nothing else
//! happens.
//!
//! A `Cleared` says what was read, not who read it: it carries no mark of the platform it was
//! made from, so one made from a stand-in's claim can be handed to another platform. The real
//! platform (`macos.rs`) therefore does not trust it. Each of its methods that asks or listens
//! looks at its own `declared()` through [`decide`] first and refuses before it names anything of
//! the system, so no caller, whatever it holds, can make it ask from a program that lacks the
//! descriptions.

use std::marker::PhantomData;
use std::sync::Arc;

use super::text::{error_event, microphone_denied_message, speech_denied_message};
use crate::error::ApiError;
use crate::events::DictationEvent;

/// Which usage descriptions the program's bundle declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declared {
    /// `NSSpeechRecognitionUsageDescription`.
    pub speech: bool,
    /// `NSMicrophoneUsageDescription`.
    pub microphone: bool,
}

/// The answer to a permission question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Granted,
    /// Refused, restricted, or a state the system has no name for.
    Denied,
    /// The system gave nothing to ask with.
    Unusable,
}

/// Proof that the platform it was made from declares what dictation asks for. It is not tied to
/// that platform; see the module's text.
#[derive(Clone, Debug)]
pub struct Cleared(());

/// The first usage description a program lacks: what a refusal to ask names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    Speech,
    Microphone,
}

impl Denied {
    /// The code of the denied event.
    pub fn code(self) -> &'static str {
        match self {
            Denied::Speech => "speech_denied",
            Denied::Microphone => "microphone_denied",
        }
    }

    /// The text of the denied event.
    pub fn message(self) -> String {
        match self {
            Denied::Speech => speech_denied_message(),
            Denied::Microphone => microphone_denied_message(),
        }
    }

    /// The denied event the screen gets.
    pub fn event(self) -> DictationEvent {
        error_event(self.code(), self.message())
    }
}

/// Whether a program that declares `declared` may be asked: it must declare both usage
/// descriptions.
///
/// Errors: the first one that is missing.
pub fn decide(declared: Declared) -> Result<(), Denied> {
    if !declared.speech {
        return Err(Denied::Speech);
    }
    if !declared.microphone {
        return Err(Denied::Microphone);
    }
    Ok(())
}

/// The proof that `platform` may be asked: its program declares both usage descriptions.
///
/// Errors: the first description that is missing.
pub fn clear(platform: &dyn Platform) -> Result<Cleared, Denied> {
    decide(platform.declared())?;
    Ok(Cleared(()))
}

/// A token that exists only inside a closure run on the UI thread, and is not `Send`: what must
/// be done there takes `&OnMain`.
pub struct OnMain(PhantomData<*const ()>);

impl OnMain {
    pub(super) fn here() -> OnMain {
        OnMain(PhantomData)
    }
}

/// What the recogniser and the microphone tap call. Any thread calls these.
pub trait Ears: Send + Sync {
    /// The microphone tap got a buffer, which is `audible` when it holds more than digital
    /// silence. Called on the audio thread: it takes no lock and logs nothing.
    fn audio(&self, audible: bool);
    /// The recogniser's best text so far, or its final text.
    fn result(&self, text: &str, is_final: bool);
    /// The recognition task failed or ended with the system's error `code`.
    fn task_error(&self, code: i64, detail: &str);
    /// A callback the system made panicked and was caught: the session ends as failed.
    fn crashed(&self);
}

/// The live recognition and audio of one session. Every method is called on the UI thread.
///
/// The session keeps it in its state, which timer threads and the recogniser's callbacks reach,
/// so it is `Send + Sync`. An implementation whose objects belong to the UI thread makes that
/// promise itself, where it can keep it: each of its methods looks at the thread before it
/// touches an object, whatever the caller does.
pub trait Listening: Send + Sync {
    /// Takes the microphone off, tells the request no more audio comes and asks the task for its
    /// final text.
    fn end_audio(&self, on: &OnMain);
    /// Lets go of everything: tap removed, engine stopped, task cancelled, objects dropped. Safe
    /// to call twice.
    fn let_go(&self, on: &OnMain);
}

/// Why listening did not start.
#[derive(Debug)]
pub enum ListenError {
    /// The session was ended while this was under way; nothing is left running and nothing is
    /// to be said.
    Aborted,
    /// A terminal error of the session, with v0.6.3's code and text.
    Failed { code: &'static str, message: String },
}

/// The system's side of dictation.
pub trait Platform: Send + Sync {
    /// An error that every start answers with, for a system that has no dictation.
    fn refusal(&self) -> Option<ApiError> {
        None
    }

    /// Which usage descriptions the program declares. Asks nobody.
    fn declared(&self) -> Declared;

    /// Asks whether speech recognition is allowed, and answers through `answer`, once: at once
    /// when the system already knows, otherwise after the user has answered, on any thread.
    fn speech_permission(
        &self,
        ok: &Cleared,
        on: &OnMain,
        answer: Box<dyn FnOnce(Permission) + Send>,
    );

    /// The same for the microphone.
    fn microphone_permission(
        &self,
        ok: &Cleared,
        on: &OnMain,
        answer: Box<dyn FnOnce(Permission) + Send>,
    );

    /// Makes the recogniser and the audio engine and starts them, handing every sound and result
    /// to `ears`. `wanted` is asked right before the microphone is switched on: when it says no,
    /// nothing is started and the answer is [`ListenError::Aborted`].
    fn listen(
        &self,
        ok: &Cleared,
        on: &OnMain,
        ears: Arc<dyn Ears>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<Box<dyn Listening>, ListenError>;
}

/// The platform of a system that has no dictation: every start is refused.
pub struct Unsupported;

impl Platform for Unsupported {
    fn refusal(&self) -> Option<ApiError> {
        Some(ApiError::io(super::text::dictation_unavailable_message()))
    }

    fn declared(&self) -> Declared {
        Declared {
            speech: false,
            microphone: false,
        }
    }

    fn speech_permission(&self, _: &Cleared, _: &OnMain, _: Box<dyn FnOnce(Permission) + Send>) {}

    fn microphone_permission(
        &self,
        _: &Cleared,
        _: &OnMain,
        _: Box<dyn FnOnce(Permission) + Send>,
    ) {
    }

    fn listen(
        &self,
        _: &Cleared,
        _: &OnMain,
        _: Arc<dyn Ears>,
        _: &dyn Fn() -> bool,
    ) -> Result<Box<dyn Listening>, ListenError> {
        Err(ListenError::Aborted)
    }
}
