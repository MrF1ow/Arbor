//! What Core tells the UI: one [`CoreEvent`] enum, sent through an [`EventSink`].
//!
//! Events reach the sink in order per job and per chat thread. The payloads carry the same
//! fields the Tauri app's events did.

use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                $name(value.to_string())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                $name(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(
    /// The id of one job: `job-` and the time in nanoseconds in hex, as v0.6.3 makes it.
    JobId
);
string_id!(
    /// The id of one chat thread.
    ThreadId
);

/// Where Core's events go. `send` never blocks and never fails: a sink with nobody listening
/// drops the event.
pub trait EventSink: Send + Sync {
    fn send(&self, ev: CoreEvent);
}

#[derive(Clone, Debug, PartialEq)]
pub enum CoreEvent {
    /// One line of a job's output. `job` is `None` for a line that belongs to no job, such as
    /// the lines of a sync the scheduler ran on its own.
    Progress {
        job: Option<JobId>,
        root: PathBuf,
        line: WorkerEvent,
    },
    JobQueued(JobStart),
    JobStarted(JobStart),
    JobFinished {
        job: JobId,
        status: JobStatus,
        summary: String,
        operation: String,
        root: PathBuf,
        course: Option<String>,
    },
    SyncState(SyncStateRow),
    SyncWarning {
        root: PathBuf,
        message: String,
    },
    WatchError {
        root: PathBuf,
        message: String,
    },
    FilesChanged {
        root: PathBuf,
    },
    ChatRetrieved {
        thread: ThreadId,
    },
    ChatDelta {
        thread: ThreadId,
        text: String,
    },
    ChatDone {
        thread: ThreadId,
        answer: ChatLine,
    },
    ChatFailed {
        thread: ThreadId,
        message: String,
    },
    Dictation(DictationEvent),
    /// A line for the activity log about what Core did after a job ended or a file changed: a
    /// study job it could not start, or a follow-up that took too long. Never a toast.
    FollowUpLog {
        root: PathBuf,
        course: String,
        message: String,
    },
    /// An auto-naming call ended with something to show: the sources it renamed (each as the path
    /// it had and the path it has, from the library) and one line for each source it could not
    /// name, as the worker wrote it. Not sent for a call that renamed and failed nothing.
    AutoNamed {
        root: PathBuf,
        moves: Vec<(PathBuf, PathBuf)>,
        failures: Vec<String>,
    },
    /// A class's grade queue changed: `unsaved` writes are still waiting, the oldest one
    /// having first failed at `oldest_failed_at`.
    GradesChanged {
        root: PathBuf,
        course: String,
        unsaved: usize,
        oldest_failed_at: Option<DateTime<Utc>>,
    },
    GradeDropped {
        message: String,
    },
    /// A provider's sign-in status changed.
    AuthChanged {
        provider: String,
    },
    ReviewNeeded {
        root: PathBuf,
        course: String,
        plan: UpdatePlan,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobStart {
    pub job: JobId,
    pub root: PathBuf,
    pub course: Option<String>,
    pub kind: String,
    pub trigger: JobTrigger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobTrigger {
    Manual,
    Watch,
    Study,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    Idle,
    Queued,
    Syncing,
    Conflict,
}

/// One library's sync state: `running` is the number of its jobs that are running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncStateRow {
    pub root: PathBuf,
    pub state: SyncState,
    pub running: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictationEvent {
    Listening,
    Partial { text: String },
    Final { text: String },
    Error { code: String, message: String },
}

/// What the update planner found. Fields this version doesn't know are kept, so a write puts
/// them back.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlan {
    pub pending: Vec<PendingSource>,
    /// Classes whose notebook a cancelled update left unbuilt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synthesis_pending: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSource {
    pub path: String,
    pub course: String,
    pub source_type: String,
    pub page_count: u64,
    pub suggested_ranges: Vec<(u64, u64)>,
    pub alignment_status: String,
    pub previously_digested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lecture_count: Option<u64>,
    /// Sent as `null` for a source with no stored entry, so it is always written.
    #[serde(default)]
    pub content_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shifted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_pending: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The assistant (or user) line a chat thread's file holds. Unknown fields are kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The answer, in markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<ChatCitation>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCitation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_range: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Declares [`WorkerEvent`]: one variant per `type` of a progress line, each with its optional
/// fields, the `ts` the worker puts on every line, and `extra`, which keeps every field the
/// variant doesn't name so a newer worker's field is never lost.
macro_rules! worker_events {
    ($($variant:ident { $($field:ident : $ty:ty),* $(,)? }),* $(,)?) => {
        /// One progress line. A line whose `type` isn't listed here, whose fields don't fit, or
        /// that isn't JSON at all is [`WorkerEvent::Other`].
        ///
        /// Every `type` the Python worker writes has a variant (`tests/types.rs` reads the
        /// worker's sources to check). `WorkerExit` is the one Core writes itself, when the worker
        /// process ends.
        #[derive(Clone, Debug, PartialEq, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum WorkerEvent {
            $($variant {
                ts: Option<String>,
                $($field: Option<$ty>,)*
                #[serde(flatten)]
                extra: Map<String, Value>,
            },)*
            #[serde(skip)]
            Other(Value),
        }

        impl WorkerEvent {
            /// The fields of the line that this version has no name for, in the order they came;
            /// `None` for [`WorkerEvent::Other`], which keeps the whole line.
            pub fn extra(&self) -> Option<&Map<String, Value>> {
                match self {
                    $(WorkerEvent::$variant { extra, .. } => Some(extra),)*
                    WorkerEvent::Other(_) => None,
                }
            }
        }
    };
}

worker_events! {
    RunStarted { root: String, model_id: String, provider: String },
    Planned { total: u64 },
    NothingToProcess { already_digested: Vec<String> },
    SkippedAlreadyDigested { paths: Vec<String> },
    CommitPaths { paths: Vec<String> },
    CourseStarted { course_dir: String, sources: u64 },
    CourseDone { course_dir: String, digests: u64 },
    SourceStarted { course_dir: String, source: String, ranges: Vec<(u64, u64)>, index: u64, total: u64 },
    SourceDone { course_dir: String, source: String, digest: String },
    SourceFailed { course_dir: String, source: String, message: String, kind: String, exit_code: i64 },
    SourceDeleted { course_dir: String, source: String },
    SkillStarted { course: String, skill: String },
    SkillProgress { course: String, skill: String, attempt: u64, attempts: u64, message: String },
    SkillDone { course: String, skill: String, file: String, added_ids: Vec<String> },
    SkillFailed { course: String, skill: String, message: String, kind: String, exit_code: i64 },
    SkillStaleSkipped { course: String, skill: String, content_sha256: String },
    CitationFailed { path: String, id: String, reason: String },
    CourseSynthesisStarted { course_dir: String, digest_count: u64 },
    CourseSynthesisDone { course_dir: String },
    CourseSynthesisFailed { course_dir: String, code: Value, message: String, kind: String, exit_code: i64 },
    Stage {
        course_dir: String, source: String, stage: String, status: String, detail: String,
        action: String, page_start: u64, page_end: u64, digest: String,
    },
    Warning {
        code: Value, n: u64, message: String, course: String, skill: String, course_dir: String,
    },
    Cancelled { course: String, skill: String, after_sources: u64 },
    Committed { commit: String, courses: Vec<String>, skill: String },
    SyncDeferred { message: String },
    SyncConflict { files: Vec<String>, message: String },
    SyncDone { action: String, commit: String },
    RunDone { processed: u64, failed: u64, skipped: u64 },
    AuthFailed { reason: String, docs_url: String },
    Error { message: String, kind: String, exit_code: i64 },
    ChunkStarted { course_dir: String, chunk_id: Value, page_start: u64, page_end: u64, index: u64, total: u64 },
    ChunkDone { course_dir: String, chunk_id: Value, page_start: u64, page_end: u64, index: u64, total: u64 },
    ChunkFailed {
        course_dir: String, chunk_id: Value, page_start: u64, page_end: u64, code: Value,
        message: String, kind: String, exit_code: i64,
    },
    SynthesisStarted { course_dir: String, chunk_count: u64, part_count: u64 },
    SynthesisDone { course_dir: String },
    SynthesisFailed { course_dir: String, code: Value, message: String, kind: String, exit_code: i64 },
    PartsDropped { course_dir: String, digest_file: String, count: u64 },
    PartsReseeded { course_dir: String, digest_file: String },
    ChatRetrieved {
        course: String, mode: String, budget_chars: u64, lecture_count: u64, chunks: Value,
    },
    ChatDelta { delta: String },
    ChatDone { mode: String, supported: bool, markdown: String, citations: Vec<ChatCitation> },
    WorkerExit { code: i64 },
}

impl WorkerEvent {
    /// Reads one line the worker printed.
    pub fn parse(line: &str) -> WorkerEvent {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::String(_)) | Err(_) => WorkerEvent::Other(Value::String(line.to_string())),
            Ok(value) => Self::from_value(value),
        }
    }

    pub fn from_value(value: Value) -> WorkerEvent {
        serde_json::from_value::<WorkerEvent>(value.clone()).unwrap_or(WorkerEvent::Other(value))
    }

    /// What to show for a line Core couldn't read, or `None` for an event that was read. Text
    /// that isn't JSON, or is only a JSON string, comes back as it came. Any other JSON is
    /// written out again, so its spacing and the form of its numbers can differ: code that must
    /// keep the exact line keeps the line itself.
    pub fn raw_line(&self) -> Option<String> {
        match self {
            WorkerEvent::Other(Value::String(line)) => Some(line.clone()),
            WorkerEvent::Other(value) => Some(value.to_string()),
            _ => None,
        }
    }
}
