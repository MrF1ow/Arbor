//! What a panic is allowed to take with it: only the call, job or event it happened in.
//!
//! Core runs other people's code (a sink, a notifier, a worker's lines) on its own threads, and a
//! bug in one of those must fail one thing, not the app. Everything that runs a call, a job or one
//! event of a long-lived thread goes through one of the three functions here:
//!
//! * [`catch_call`] runs a call and turns a panic into the error the caller gets, `Io` "Internal
//!   error: <message>";
//! * [`catch`] runs anything and hands back the panic, for a job that must end in its own way;
//! * [`catch_event`] runs one event of a thread that serves many (a watcher, the sign-in refresh),
//!   logs a panic and lets the thread go on.
//!
//! Each of them logs the panic itself, with the thread's name, so a test or a log never depends on
//! the process-wide panic hook (which the app installs once and which chains with whatever else
//! was installed). The message is the panic's own text when it is a string and a fixed text when
//! it is not, and goes through the log's redaction before it is logged or shown, so a key a panic
//! message happens to hold never reaches either.
//!
//! [`lock`] takes a mutex that a panic may have poisoned: the lock is taken back, the poison is
//! cleared so it is not met again, and the first meeting is logged. What the lock guards is as the
//! panicking code left it, so it is whole only where a change cannot be cut in two by a panic.
//! That is kept for the locks taken through it (and the ones a quit takes with a limit, which take
//! a poisoned one back the same way):
//!
//! * the pending writes' queue is changed on a copy, which replaces it only when the change
//!   returns, and the number of the state on disk moves only after the write has ended; the file's
//!   own lock guards no data at all;
//! * the call pool's queue and counts change in steps with no code of the app's between them; the
//!   one call out is the thread maker, which returns an error where it fails and does not panic.
//!
//! The locks Core takes back with `into_inner` (the same, without a line in the log) guard a flag,
//! a count, a list or a table, each changed by the code that holds it, and none is held while the
//! app's sink, notifier or UI-thread closure runs: events wait in an outbox, or are sent after the
//! lock is let go. What a panic in the code that holds one of them leaves there is the
//! consequence of that code, not something the lock restores.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard};

use crate::error::ApiError;
use crate::log::{Level, LogWriter};

/// What an error says before the panic's own text.
pub const INTERNAL_ERROR: &str = "Internal error: ";

/// What a panic that carried no string says.
pub const NO_MESSAGE: &str = "a panic with no message";

/// The most of a panic's text that is kept: a message is shown to the user and logged on one line.
pub const MESSAGE_CHARS: usize = 500;

/// A panic that [`catch`] stopped: what it said, cleaned and cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Panicked {
    message: String,
}

impl Panicked {
    /// The panic's own text, with every key hidden.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The error a caller gets for it: `Io` "Internal error: <message>".
    pub fn into_error(self) -> ApiError {
        ApiError::io(format!("{INTERNAL_ERROR}{}", self.message))
    }
}

/// The text of a panic's payload: the string it carried, or [`NO_MESSAGE`].
fn payload_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| NO_MESSAGE.to_string())
}

/// The thread's name for a log line.
fn thread_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string()
}

/// Cleans and cuts what a panic said.
fn clean(log: &LogWriter, payload: &(dyn Any + Send)) -> String {
    let text = log.cleaned(&payload_text(payload));
    if text.chars().count() > MESSAGE_CHARS {
        let cut: String = text.chars().take(MESSAGE_CHARS).collect();
        format!("{cut}…")
    } else {
        text
    }
}

/// Runs `f`. A panic is logged as `<what>` (with the thread's name) and returned. The closure is
/// taken to be unwind safe: what a panic leaves behind is dropped with the frames it unwinds, and
/// every lock is taken back through [`lock`].
pub fn catch<T>(log: &LogWriter, what: &str, f: impl FnOnce() -> T) -> Result<T, Panicked> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let message = clean(log, payload.as_ref());
            // The payload is let go after the line is written.
            log.log(
                Level::Error,
                "panic",
                &format!(
                    "thread '{}' panicked while {what}: {message}",
                    thread_name()
                ),
            );
            // That drop is the panicking code's too: one that panics itself would leave this function
            // and end the thread, so it is stopped here, and what it carried is never dropped.
            if let Err(again) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                std::mem::forget(again);
            }
            Err(Panicked { message })
        }
    }
}

/// Runs a call. A panic fails only this call, as `Io` "Internal error: <message>".
pub fn catch_call<T>(
    log: &LogWriter,
    what: &str,
    f: impl FnOnce() -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    catch(log, what, f).unwrap_or_else(|panicked| Err(panicked.into_error()))
}

/// Runs one event of a thread that serves many. A panic is logged and the thread goes on to the
/// next event. True when the event ran to its end.
pub fn catch_event(log: &LogWriter, what: &str, f: impl FnOnce()) -> bool {
    match catch(log, what, f) {
        Ok(()) => true,
        Err(_) => {
            log.log(
                Level::Warn,
                "panic",
                &format!(
                    "thread '{}' goes on after the panic while {what}",
                    thread_name()
                ),
            );
            false
        }
    }
}

/// Takes `mutex`. One that a panic poisoned is taken back, its poison cleared, and the first
/// meeting is logged as `what`.
pub fn lock<'a, T>(mutex: &'a Mutex<T>, log: &LogWriter, what: &str) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            mutex.clear_poison();
            log.log(
                Level::Warn,
                "panic",
                &format!("took back the lock of {what}, which a panic left poisoned"),
            );
            poisoned.into_inner()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_its_string_or_the_fixed_text() {
        assert_eq!(payload_text(&"plain"), "plain");
        assert_eq!(payload_text(&String::from("formatted 7")), "formatted 7");
        assert_eq!(payload_text(&42_u8), NO_MESSAGE);
    }
}
