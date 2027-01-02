//! Arbor's backend for the Rune app: the types the app and Core share, the event stream between
//! them, and the log file. Core takes every folder from the [`CoreConfig`] it is started with and
//! never looks for a home folder itself.

pub mod api;
pub mod atomic_file;
pub mod auth_cache;
pub mod backend;
pub mod backlog;
pub mod calls;
pub mod casefold;
pub mod chat_request;
pub mod chat_threads;
pub mod clock;
pub mod config;
pub(crate) mod conflict_session;
pub mod course_meta;
pub mod db;
pub mod dictation;
pub mod error;
pub mod events;
// Only macOS needs the step; elsewhere the tests alone use it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod fork_ready;
pub mod git;
pub mod grade_queue;
pub mod guard;
pub mod import;
pub mod job_args;
pub mod job_hub;
pub mod job_lines;
pub mod job_rows;
pub mod job_runner;
pub mod job_scheduler;
pub mod job_terminal;
pub mod job_trigger;
pub mod json_keys;
pub mod lecture_env;
pub mod lecture_names;
pub(crate) mod lecture_sources;
pub mod library_paths;
pub mod library_remote;
pub mod log;
pub mod names;
pub mod pending_writes;
pub mod process;
pub mod progress_files;
pub mod provider_choice;
pub mod python;
pub(crate) mod python_json;
pub mod reading_state;
pub mod redact;
pub mod remote_address;
pub mod repo_locks;
pub mod role;
pub mod search;
pub mod secrets;
pub mod settings;
pub mod source_flags;
pub mod sync_result;
pub mod usage_cache;
pub mod usage_log;
pub mod worker_env;

pub use auth_cache::AuthCache;
pub use backend::{Core, CoreUserNames, GradeHold, SignInCheck, WatchFeed, WatchSetup};
pub use backlog::EventBacklog;
pub use calls::{Call, Calls, How, Spawner, Thread};
pub use clock::{Clock, FixedClock, SystemClock};
pub use config::{CoreConfig, MainThread, Notifier, PythonBridge, Timings, QUIT_GRACE};
pub use error::{ApiError, ErrorKind};
pub use events::{CoreEvent, EventSink};
pub use git::{Git, GitOutput};
pub use job_hub::JobHub;
pub use job_rows::JobRows;
pub use job_runner::JobRunner;
pub use job_runner::RunnerConfig;
pub use log::{Level, LogWriter};
pub use pending_writes::PendingWrites;
pub use secrets::{MemorySecretStore, SecretError, SecretStore};
pub use settings::{
    Appearance, KnowledgeKind, KnowledgeRootEntry, ProviderOverride, SaveSettingsArgs, Saved,
    Settings, SettingsStore,
};
pub use usage_cache::UsageCache;
pub use worker_env::{KeyAccess, WorkerEnv};

/// Starts the unit tests with a scratch `HOME`, as every integration test binary does.
#[cfg(test)]
#[path = "../tests/common/scratch_home.rs"]
mod scratch_home;
