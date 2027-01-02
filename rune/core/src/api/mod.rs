//! `arbor_core::api`: one typed function for each command the screens call, grouped as the
//! commands are. Each is `fn(&Core, <Function>Args) -> Result<T, ApiError>`, with the command's
//! argument names in snake_case; a command that takes nothing takes no `Args` at all
//! ([`settings::get_settings`], [`sync::sync_states`], [`jobs::cancel_all_jobs`] and three of
//! [`dictation`]'s). `T` keeps the field names of the JSON
//! the command gave, and a result that is JSON the screens only show (a study file) keeps the
//! fields this code does not know in `extra`, so a later write puts them back.
//!
//! # How a function runs
//!
//! Every function goes through [`Core::call`](crate::Core::call) itself and waits for the answer:
//! the thread it runs on, the catch of a panic and the refusal at a quit hold for each caller. The
//! UI calls these through its task spawner, since they block; a test calls them directly.
//!
//! [`FUNCTIONS`] is the one table that says, for each function, which thread it runs on and
//! whether it answers while Arbor quits. Every function takes its row from the table by the
//! [`Function`] constant it is declared with, and [`ANSWERS_WHILE_QUITTING`] is the list a quit
//! reads. A test reads the sources of this folder and fails for a function that has no row.
//!
//! A call on the pool never waits for another call on the pool: a body here calls the helper
//! another function shares, never the function itself.
//!
//! # Arguments
//!
//! An argument that names a class, a digest or a file is checked before anything is read or made
//! ([`paths::course`], [`paths::component`]): `..`, a separator and an absolute path are refused as
//! `Invalid`, so a refused call has done no file work. Every path below a library goes through the
//! resolvers of [`crate::library_paths`], so a link that leaves the library is "Invalid path".
//! A library path that is not absolute is `Invalid`; one that is not there is `NotFound`.
//!
//! # Errors
//!
//! The kind is set where the error starts. A worker's JSON that lacks a field the worker always
//! prints is `Io` "invalid worker json: <why>".

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::calls::{How, Thread};
use crate::error::ApiError;
use crate::Core;

pub mod chat;
pub mod courses;
pub mod dictation;
pub mod digests;
pub mod export;
pub mod jobs;
pub mod lectures;
pub mod library;
pub mod paths;
pub mod providers;
pub mod search;
pub mod settings;
mod shared;
pub mod study;
pub mod sync;
mod worker_files;
pub(crate) mod worker_output;

/// Where an api function runs and whether it answers while Arbor quits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Function {
    pub name: &'static str,
    /// The group the function is in (`library`, `digests`, `courses` and so on).
    pub group: &'static str,
    pub thread: Thread,
    pub answers_while_quitting: bool,
}

impl Function {
    const fn new(name: &'static str, group: &'static str) -> Function {
        Function {
            name,
            group,
            thread: Thread::Pool,
            answers_while_quitting: false,
        }
    }

    /// On a thread of its own: it starts a child (a function that asks the library's user is one:
    /// that is `git config`), waits for a person (the Keychain) or may take 20 s or more.
    const fn own(self) -> Function {
        Function {
            thread: Thread::Own,
            ..self
        }
    }

    /// A lookup that still answers while Arbor quits.
    const fn answers(self) -> Function {
        Function {
            answers_while_quitting: true,
            ..self
        }
    }

    pub const fn how(&self) -> How {
        let how = match self.thread {
            Thread::Pool => How::pool(),
            Thread::Own => How::own(),
        };
        if self.answers_while_quitting {
            how.answering_while_quitting()
        } else {
            how
        }
    }
}

// library
pub(crate) const OPEN_FOLDER: Function = Function::new("open_folder", "library").own();
pub(crate) const INIT_KNOWLEDGE_REPO: Function =
    Function::new("init_knowledge_repo", "library").own();
pub(crate) const INIT_ARBOR_DB: Function = Function::new("init_arbor_db", "library");
pub(crate) const START_FOLDER_WATCH: Function = Function::new("start_folder_watch", "library");
pub(crate) const LIST_COURSES: Function = Function::new("list_courses", "library").answers();
pub(crate) const CREATE_COURSE: Function = Function::new("create_course", "library");
pub(crate) const LIBRARY_SHOW: Function = Function::new("library_show", "library").own().answers();
pub(crate) const GET_KNOWLEDGE_SETTINGS: Function =
    Function::new("get_knowledge_settings", "library").answers();
pub(crate) const SAVE_KNOWLEDGE_SETTINGS: Function =
    Function::new("save_knowledge_settings", "library");
// digests
pub(crate) const LIST_DIGESTS: Function = Function::new("list_digests", "digests").answers();
pub(crate) const READ_MARKDOWN: Function = Function::new("read_markdown", "digests").answers();
pub(crate) const READ_STUDY_JSON: Function = Function::new("read_study_json", "digests").answers();
pub(crate) const STUDY_ARTIFACT_STALE: Function =
    Function::new("study_artifact_stale", "digests").answers();
// The two reading-state functions can start `git config` (the library's user: up to 120 s), so they
// are on threads of their own: the pool of four must stay free for the short calls.
pub(crate) const READ_READING_STATE: Function = Function::new("read_reading_state", "digests")
    .own()
    .answers();
pub(crate) const WRITE_READING_STATE: Function =
    Function::new("write_reading_state", "digests").own();
// courses
pub(crate) const READ_COURSE_META: Function =
    Function::new("read_course_meta", "courses").answers();
// Both start a child (git for the library's user; the worker for the check), wait for a lock and
// read files of any size: on threads of their own, and neither answers while Arbor quits.
pub(crate) const IMPORT_SOURCES: Function = Function::new("import_sources", "courses").own();
pub(crate) const CLASSIFY_IMPORT: Function = Function::new("classify_import", "courses").own();
// Runs the worker, which commits.
pub(crate) const SET_COURSE_META: Function = Function::new("set_course_meta", "courses").own();
// The three that act on a lecture or its source. Replace and split ask who the user is (git), wait
// for the library's lock and run the worker, which commits; keep progress waits for two locks. None
// answers while Arbor quits: a quit ends the worker a Replace or a split runs.
pub(crate) const REPLACE_LECTURE: Function = Function::new("replace_lecture", "courses").own();
pub(crate) const SPLIT_SOURCE: Function = Function::new("split_source", "courses").own();
pub(crate) const KEEP_PROGRESS: Function = Function::new("keep_progress", "courses").own();
// The two that name a source or a lecture: each waits for the library's lock and runs the worker,
// which moves files and commits. Neither answers while Arbor quits.
pub(crate) const APPLY_AUTO_NAMES: Function = Function::new("apply_auto_names", "courses").own();
pub(crate) const RENAME_LECTURE: Function = Function::new("rename_lecture", "courses").own();
// study: each starts the worker or may start `git config`, so none is on the pool of four.
pub(crate) const READ_FLASHCARD_PROGRESS: Function =
    Function::new("read_flashcard_progress", "study")
        .own()
        .answers();
pub(crate) const WRITE_FLASHCARD_PROGRESS: Function =
    Function::new("write_flashcard_progress", "study").own();
pub(crate) const READ_QUIZ_PROGRESS: Function =
    Function::new("read_quiz_progress", "study").own().answers();
pub(crate) const WRITE_QUIZ_PROGRESS: Function =
    Function::new("write_quiz_progress", "study").own();
pub(crate) const APPEND_CARD: Function = Function::new("append_card", "study").own();
pub(crate) const STUDY_TODAY: Function = Function::new("study_today", "study").own().answers();
pub(crate) const STUDY_PLAN_TOGGLE: Function = Function::new("study_plan_toggle", "study").own();
pub(crate) const STUDY_PLAN_STATUS: Function =
    Function::new("study_plan_status", "study").own().answers();
// study_progress asks the worker for a read and only queues a grade, which needs no child at
// all; the one row is on a thread of its own and answers while Arbor quits, as the reads do and
// as a grade is queued then too. flush_grades waits for the queue (up to the time it is given)
// and answers while Arbor quits.
pub(crate) const STUDY_PROGRESS: Function =
    Function::new("study_progress", "study").own().answers();
pub(crate) const FLUSH_GRADES: Function = Function::new("flush_grades", "study").own().answers();
// study_plan makes a plan with a provider, in the worker, which commits.
pub(crate) const STUDY_PLAN: Function = Function::new("study_plan", "study").own();
// export: short local file read + atomic temp-write/rename.
pub(crate) const ANKI: Function = Function::new("anki", "export");
// jobs: the plan runs a child, and the two cancels always get a thread of their own so that a full
// pool never delays them. The two reads are short and still answer while Arbor quits.
pub(crate) const PLAN_UPDATE: Function = Function::new("plan_update", "jobs").own();
// Both ask the library's user (git), wait for a sign-in check and write the job's row and files:
// on threads of their own, and neither answers while Arbor quits.
pub(crate) const START_UPDATE: Function = Function::new("start_update", "jobs").own();
pub(crate) const START_STUDY_JOB: Function = Function::new("start_study_job", "jobs").own();
pub(crate) const LIST_JOBS: Function = Function::new("list_jobs", "jobs").answers();
pub(crate) const GET_JOB_EVENTS: Function = Function::new("get_job_events", "jobs").answers();
pub(crate) const CANCEL_JOB: Function = Function::new("cancel_job", "jobs").own().answers();
pub(crate) const CANCEL_ALL_JOBS: Function =
    Function::new("cancel_all_jobs", "jobs").own().answers();
// chat: each asks the library's user (`git config`), so none is on the pool. The two reads still
// answer while Arbor quits. `start_chat` also waits for a sign-in check and starts the worker.
pub(crate) const START_CHAT: Function = Function::new("start_chat", "chat").own();
pub(crate) const LIST_CHAT_THREADS: Function =
    Function::new("list_chat_threads", "chat").own().answers();
pub(crate) const CREATE_CHAT_THREAD: Function = Function::new("create_chat_thread", "chat").own();
pub(crate) const READ_CHAT_THREAD: Function =
    Function::new("read_chat_thread", "chat").own().answers();
pub(crate) const APPEND_CHAT_THREAD_LINES: Function =
    Function::new("append_chat_thread_lines", "chat").own();
pub(crate) const RENAME_CHAT_THREAD: Function = Function::new("rename_chat_thread", "chat").own();
pub(crate) const SET_CHAT_THREAD_MODE: Function =
    Function::new("set_chat_thread_mode", "chat").own();
pub(crate) const DELETE_CHAT_THREAD: Function = Function::new("delete_chat_thread", "chat").own();
pub(crate) const DELETE_ALL_CHAT_THREADS: Function =
    Function::new("delete_all_chat_threads", "chat").own();
// dictation: always a thread of its own, so a full pool never delays them. The two stops answer
// while Arbor quits.
pub(crate) const START_DICTATION: Function = Function::new("start_dictation", "dictation").own();
pub(crate) const STOP_DICTATION: Function =
    Function::new("stop_dictation", "dictation").own().answers();
pub(crate) const CANCEL_DICTATION: Function = Function::new("cancel_dictation", "dictation")
    .own()
    .answers();
pub(crate) const OPEN_PRIVACY_SETTINGS: Function =
    Function::new("open_privacy_settings", "dictation").own();
// settings
pub(crate) const GET_SETTINGS: Function = Function::new("get_settings", "settings").answers();
pub(crate) const SAVE_SETTINGS: Function = Function::new("save_settings", "settings");
pub(crate) const SET_PROVIDER_SECRET: Function =
    Function::new("set_provider_secret", "settings").own();
pub(crate) const CLEAR_PROVIDER_SECRET: Function =
    Function::new("clear_provider_secret", "settings").own();
pub(crate) const PROVIDER_SECRET_STATUS: Function =
    Function::new("provider_secret_status", "settings")
        .own()
        .answers();
// search
pub(crate) const SEARCH_KNOWLEDGE: Function = Function::new("search_knowledge", "search").answers();
pub(crate) const REINDEX_KNOWLEDGE: Function = Function::new("reindex_knowledge", "search").own();
// providers
pub(crate) const CHECK_AUTH: Function = Function::new("check_auth", "providers").own().answers();
pub(crate) const READ_PROVIDER_USAGE: Function = Function::new("read_provider_usage", "providers")
    .own()
    .answers();
pub(crate) const LIST_MODELS: Function = Function::new("list_models", "providers").own();
pub(crate) const LIST_PROVIDERS: Function =
    Function::new("list_providers", "providers").own().answers();
pub(crate) const USAGE_SUMMARY: Function =
    Function::new("usage_summary", "providers").own().answers();

// sync: each but the two reads of a file asks the worker (or git for the library's user), so the
// pool of four is never held by one. The lookups answer while Arbor quits; Sync now, a conflict's
// Continue, Abort and Resolve, and the two writes of the sync's own settings do not.
pub(crate) const SYNC_SHOW: Function = Function::new("sync_show", "sync").own().answers();
pub(crate) const SYNC_SET_REMOTE: Function = Function::new("sync_set_remote", "sync").own();
pub(crate) const SYNC_SET_SHARED: Function = Function::new("sync_set_shared", "sync").own();
pub(crate) const SYNC_NOW: Function = Function::new("sync_now", "sync").own();
pub(crate) const SYNC_STATES: Function = Function::new("sync_states", "sync").answers();
pub(crate) const SYNC_RESOLVE: Function = Function::new("sync_resolve", "sync").own();
pub(crate) const SYNC_CONTINUE: Function = Function::new("sync_continue", "sync").own();
pub(crate) const SYNC_ABORT: Function = Function::new("sync_abort", "sync").own();
pub(crate) const READ_SYNC_CONFLICT: Function =
    Function::new("read_sync_conflict", "sync").answers();
// The four shared-library functions each start the worker or git, and wait for the library's lock
// or for a clone: on threads of their own, and none answers while Arbor quits.
pub(crate) const CREATE_SHARED_LIBRARY: Function =
    Function::new("create_shared_library", "sync").own();
pub(crate) const JOIN_LIBRARY: Function = Function::new("join_library", "sync").own();
pub(crate) const LIBRARY_SET_MEMBERS: Function = Function::new("library_set_members", "sync").own();
pub(crate) const LIBRARY_SET_PROVIDER: Function =
    Function::new("library_set_provider", "sync").own();

/// Every api function, with the thread it runs on.
pub const FUNCTIONS: &[Function] = &[
    OPEN_FOLDER,
    INIT_KNOWLEDGE_REPO,
    INIT_ARBOR_DB,
    START_FOLDER_WATCH,
    LIST_COURSES,
    CREATE_COURSE,
    LIBRARY_SHOW,
    GET_KNOWLEDGE_SETTINGS,
    SAVE_KNOWLEDGE_SETTINGS,
    LIST_DIGESTS,
    READ_MARKDOWN,
    READ_STUDY_JSON,
    STUDY_ARTIFACT_STALE,
    READ_READING_STATE,
    WRITE_READING_STATE,
    GET_SETTINGS,
    SAVE_SETTINGS,
    SET_PROVIDER_SECRET,
    CLEAR_PROVIDER_SECRET,
    PROVIDER_SECRET_STATUS,
    SEARCH_KNOWLEDGE,
    REINDEX_KNOWLEDGE,
    CHECK_AUTH,
    READ_PROVIDER_USAGE,
    LIST_MODELS,
    LIST_PROVIDERS,
    USAGE_SUMMARY,
    IMPORT_SOURCES,
    CLASSIFY_IMPORT,
    READ_COURSE_META,
    SET_COURSE_META,
    REPLACE_LECTURE,
    SPLIT_SOURCE,
    KEEP_PROGRESS,
    APPLY_AUTO_NAMES,
    RENAME_LECTURE,
    READ_FLASHCARD_PROGRESS,
    WRITE_FLASHCARD_PROGRESS,
    READ_QUIZ_PROGRESS,
    WRITE_QUIZ_PROGRESS,
    APPEND_CARD,
    STUDY_TODAY,
    STUDY_PLAN_TOGGLE,
    STUDY_PLAN_STATUS,
    STUDY_PLAN,
    STUDY_PROGRESS,
    FLUSH_GRADES,
    ANKI,
    PLAN_UPDATE,
    START_UPDATE,
    START_STUDY_JOB,
    LIST_JOBS,
    GET_JOB_EVENTS,
    CANCEL_JOB,
    CANCEL_ALL_JOBS,
    SYNC_SHOW,
    SYNC_SET_REMOTE,
    SYNC_SET_SHARED,
    SYNC_NOW,
    SYNC_STATES,
    SYNC_RESOLVE,
    SYNC_CONTINUE,
    SYNC_ABORT,
    READ_SYNC_CONFLICT,
    CREATE_SHARED_LIBRARY,
    JOIN_LIBRARY,
    LIBRARY_SET_MEMBERS,
    LIBRARY_SET_PROVIDER,
    START_CHAT,
    LIST_CHAT_THREADS,
    CREATE_CHAT_THREAD,
    READ_CHAT_THREAD,
    APPEND_CHAT_THREAD_LINES,
    RENAME_CHAT_THREAD,
    SET_CHAT_THREAD_MODE,
    DELETE_CHAT_THREAD,
    DELETE_ALL_CHAT_THREADS,
    START_DICTATION,
    STOP_DICTATION,
    CANCEL_DICTATION,
    OPEN_PRIVACY_SETTINGS,
];

/// The functions that still answer while Arbor quits, as the list of the quit names them. A test
/// holds it equal to the rows of [`FUNCTIONS`] that say so.
pub const ANSWERS_WHILE_QUITTING: &[&str] = &[
    "list_courses",
    "library_show",
    "get_knowledge_settings",
    "list_digests",
    "read_markdown",
    "read_study_json",
    "study_artifact_stale",
    "read_reading_state",
    "get_settings",
    "provider_secret_status",
    "search_knowledge",
    "read_provider_usage",
    "list_providers",
    "usage_summary",
    "check_auth",
    "read_course_meta",
    "read_flashcard_progress",
    "read_quiz_progress",
    "study_today",
    "study_plan_status",
    "study_progress",
    "flush_grades",
    "list_jobs",
    "get_job_events",
    "cancel_job",
    "cancel_all_jobs",
    "sync_show",
    "sync_states",
    "read_sync_conflict",
    "list_chat_threads",
    "read_chat_thread",
    "stop_dictation",
    "cancel_dictation",
];

/// The row of `name`.
pub fn function(name: &str) -> Option<&'static Function> {
    FUNCTIONS.iter().find(|row| row.name == name)
}

/// Runs `body` as the call `function` names, with `args`, and waits for its answer. The body gets
/// a handle to Core that does not end it when dropped.
pub(crate) fn call<A, T>(
    core: &Core,
    function: &'static Function,
    args: A,
    body: fn(&Core, A) -> Result<T, ApiError>,
) -> Result<T, ApiError>
where
    A: Send + 'static,
    T: Send + 'static,
{
    let handle = core.share();
    core.call(function.name, function.how(), move || body(&handle, args))
        .wait()
}

/// `value` as the `T` a worker's answer is meant to be, or `Io` "invalid worker json: <why>".
/// Fields `T` doesn't have are ignored; a field `T` requires and the answer lacks, or has of the
/// wrong type, is the error.
pub(crate) fn typed<T: DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value)
        .map_err(|error| ApiError::io(format!("invalid worker json: {error}")))
}

/// Runs one worker command and gives its answer, with the kind of its error set from its text:
/// see [`worker_error`]. What it returned is told to the hub ([`run_noting_the_hub`]).
pub(crate) fn worker_json(core: &Core, sub: &[String]) -> Result<Value, ApiError> {
    run_noting_the_hub(core, sub).map_err(worker_error)
}

/// Runs one worker command and gives what the bridge gave, and tells the hub of the library the
/// command names with `--root` what it returned, whether it worked or not. A command that runs in
/// a library may have committed and synced (a grade, a card, the class settings): when the sync
/// stopped on a conflict, the worker says so on its standard error and leaves the session file,
/// and the library is held from here, before anything else could start in it, and the app is told
/// at once. A command that names no library tells nobody.
///
/// The caller holds no lock the hub takes: the hub's own is taken for the note and let go, and the
/// events the note queued are sent on this thread after that, as for any change of the hub's.
pub(crate) fn run_noting_the_hub(core: &Core, sub: &[String]) -> Result<Value, ApiError> {
    let result = core
        .bridge()
        .run_json(sub, crate::python::rules::worker_deadline(sub));
    if let Some(root) = crate::python::rules::library_of(sub, None) {
        core.runner().hub().note_worker_result(
            &root,
            result
                .as_ref()
                .is_ok_and(crate::sync_result::reports_sync_conflict),
        );
    }
    result
}

/// `error` of the bridge with its kind set from its text: the viewer's refusal is `Invalid` (a role
/// taken away between Core's check and the worker's), and text that starts "The library is busy"
/// is `Busy`. Any other error keeps the kind the bridge gave it.
pub(crate) fn worker_error(error: ApiError) -> ApiError {
    if error.kind != crate::error::ErrorKind::Io {
        return error;
    }
    let text = error
        .message
        .split_once("): ")
        .filter(|(head, _)| head.starts_with("worker failed to start (exit "))
        .map_or(error.message.as_str(), |(_, rest)| rest);
    if text == crate::role::VIEWER_WRITE_DENIED {
        ApiError::invalid(error.message)
    } else if text.starts_with("The library is busy") {
        ApiError::busy(error.message)
    } else {
        error
    }
}

/// The provider a job, a chat or a study plan of the library at `root` runs with: the one the
/// caller named, else, when the caller named none or a blank one, the choice of
/// [`crate::provider_choice`]: the library's override in the settings, the provider the shared
/// library names, the settings' own. Either must be one of [`providers::PROVIDER_IDS`] (`Invalid`
/// otherwise): the library's file may come from a newer Arbor.
///
/// Reads the settings and the library's file: not for a call on the pool that must not wait for the
/// disk.
pub(crate) fn provider_for(
    core: &Core,
    root: &std::path::Path,
    given: Option<&str>,
) -> Result<String, ApiError> {
    if given.map(str::trim).is_some_and(|id| !id.is_empty()) {
        return providers::provider_id(given);
    }
    let chosen = crate::provider_choice::choose(&core.settings()?, root).provider_id;
    providers::provider_id(Some(&chosen))
}

/// How long a call may wait for the system's file manager to take a folder.
pub(crate) const OPEN_DEADLINE: Duration = Duration::from_secs(20);
