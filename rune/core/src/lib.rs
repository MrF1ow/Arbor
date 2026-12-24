//! Arbor's backend for the Rune app: the types the app and Core share, the event stream between
//! them, and the log file. Core takes every folder from the [`CoreConfig`] it is started with and
//! never looks for a home folder itself.

pub mod backlog;
pub mod clock;
pub mod config;
pub mod error;
pub mod events;
pub mod log;
pub mod redact;
pub mod secrets;

pub use backlog::EventBacklog;
pub use clock::{Clock, FixedClock, SystemClock};
pub use config::{CoreConfig, MainThread, Notifier, PythonBridge, Timings};
pub use error::{ApiError, ErrorKind};
pub use events::{CoreEvent, EventSink};
pub use log::{Level, LogWriter};
pub use secrets::{MemorySecretStore, SecretError, SecretStore};

/// Starts the unit tests with a scratch `HOME`, as every integration test binary does.
#[cfg(test)]
#[path = "../tests/common/scratch_home.rs"]
mod scratch_home;
