//! The job rows and their event lines in a library's `.arbor/arbor.db`.
//!
//! Every method opens its own connection through [`with_connection`] and closes it before it
//! returns; no row writer, job or thread keeps one. A method that writes many rows does it on
//! one connection.
//!
//! When another connection holds the database's write lock (the Python worker's reindex does,
//! for as long as its transaction lasts), a write waits [`crate::db::BUSY_TIMEOUT`] and then
//! fails as `Io` with SQLite's text "database is locked". A read never waits for a writer: the
//! database runs in WAL mode. A library folder that is gone fails as `NotFound`.
//! [`JobRows::reconcile`] asks for the write lock once, however many rows it ends, and not at all
//! when it has none to end.
//!
//! The job's row is written before any of its event lines: `job_events.job_id` is a foreign key.
//! A row takes the end written to it by id, as in v0.6.3; which end is a job's own is the job
//! hub's to decide.

use std::cell::Cell;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

use crate::clock::Clock;
use crate::db::with_connection;
use crate::error::ApiError;
use crate::events::{JobId, JobStatus};
use crate::job_trigger::JobTrigger;
use crate::log::{Level, LogWriter};

/// Where a job is in its life, as the row says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowStatus {
    /// Waiting in the scheduler's queue; no worker process yet.
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl RowStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RowStatus::Queued => "queued",
            RowStatus::Running => "running",
            RowStatus::Succeeded => "succeeded",
            RowStatus::Failed => "failed",
            RowStatus::Cancelled => "cancelled",
        }
    }
}

impl From<JobStatus> for RowStatus {
    fn from(status: JobStatus) -> Self {
        match status {
            JobStatus::Succeeded => RowStatus::Succeeded,
            JobStatus::Failed => RowStatus::Failed,
            JobStatus::Cancelled => RowStatus::Cancelled,
        }
    }
}

/// One row of the Jobs list.
#[derive(Debug, serde::Serialize, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub id: String,
    pub status: String,
    pub trigger_kind: String,
    pub skill: Option<String>,
    pub model_id: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub error_summary: Option<String>,
    pub exit_code: Option<i32>,
    /// The class a job covered, from `plan_json`; `None` for legacy rows and mixed-class updates.
    pub course: Option<String>,
    /// Digest paths (study jobs) or source paths (update jobs) the job covered; `None` when
    /// unknown or whole-class.
    pub digests: Option<Vec<String>>,
}

/// One stored line of a job's output, as the worker printed it with the job's keys hidden (a
/// line that holds none is exactly as printed).
#[derive(Debug, serde::Serialize, Clone, PartialEq, Eq)]
pub struct JobEventRow {
    pub line: String,
    pub created_at: String,
}

/// Shown as the error of a job whose app closed before the job finished.
pub const ARBOR_CLOSED_SUMMARY: &str = "Arbor closed before this job finished";

/// Shown as the summary of a queued job that never started because the app closed.
pub const ARBOR_CLOSED_NOT_STARTED_SUMMARY: &str = "Not started: Arbor was closed";

/// The job ids and the process start that [`JobRows::reconcile`] spares and measures by.
pub struct Spared<'a> {
    /// Jobs this process runs: their rows are never ended as stale.
    pub running: &'a [String],
    /// Jobs this process has queued.
    pub queued: &'a [String],
    /// When this process started, in epoch seconds. A `running` or `queued` row that began
    /// before it belongs to a process that is gone.
    pub app_started_at: i64,
}

/// The job rows of any library. It holds the log and the clock and nothing of a database.
#[derive(Clone)]
pub struct JobRows {
    log: Arc<LogWriter>,
    clock: Arc<dyn Clock>,
}

impl JobRows {
    pub fn new(log: Arc<LogWriter>, clock: Arc<dyn Clock>) -> JobRows {
        JobRows { log, clock }
    }

    fn stamp(&self) -> String {
        self.clock.now().timestamp().to_string()
    }

    /// A row for a job in `status`: `Queued` when the scheduler could not start it yet,
    /// `Running` when it starts at once. A queued row's `started_at` is its selection time until
    /// [`JobRows::mark_started`] resets it. Returns the new job's id.
    pub fn create(
        &self,
        root: &Path,
        trigger: JobTrigger,
        model_id: &str,
        plan_json: &str,
        status: RowStatus,
    ) -> Result<JobId, ApiError> {
        let id = new_job_id();
        with_connection(root, &self.log, |conn| {
            conn.execute(
                "INSERT INTO jobs (id, knowledge_root, status, trigger_kind, model_id, plan_json, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id.as_str(),
                    root.to_string_lossy(),
                    status.as_str(),
                    trigger.as_str(),
                    model_id,
                    plan_json,
                    self.stamp(),
                ],
            )
            .map_err(io)?;
            Ok(())
        })?;
        Ok(id)
    }

    /// A queued job's worker is about to launch: the row becomes `running` and its `started_at`
    /// becomes now. A row that is no longer `queued` (already finished or cancelled) is left as
    /// it is; the answer is whether the row changed.
    pub fn mark_started(&self, root: &Path, job_id: &str) -> Result<bool, ApiError> {
        with_connection(root, &self.log, |conn| {
            let changed = conn
                .execute(
                    "UPDATE jobs SET status = ?1, started_at = ?2 WHERE id = ?3 AND status = ?4",
                    params![
                        RowStatus::Running.as_str(),
                        self.stamp(),
                        job_id,
                        RowStatus::Queued.as_str(),
                    ],
                )
                .map_err(io)?;
            Ok(changed > 0)
        })
    }

    /// Adds one line to the job's output.
    pub fn append_event(&self, root: &Path, job_id: &str, line: &str) -> Result<(), ApiError> {
        self.append_events(root, job_id, &[line])
    }

    /// Adds lines to the job's output, in order, on one connection and in one transaction: the
    /// lines all land or none does.
    pub fn append_events(&self, root: &Path, job_id: &str, lines: &[&str]) -> Result<(), ApiError> {
        self.try_append_events(root, job_id, lines)
            .map_err(|failure| failure.error)
    }

    /// [`JobRows::append_events`], saying whether the write failed because another connection
    /// holds the database, which lets go by itself. A write says so with SQLite's busy or locked
    /// code. A connection can meet the lock while it opens, when the library isn't in WAL mode;
    /// that error has only SQLite's text by the time it is here.
    pub fn try_append_events(
        &self,
        root: &Path,
        job_id: &str,
        lines: &[&str],
    ) -> Result<(), AppendFailure> {
        let locked = Cell::new(false);
        let failed = |error: rusqlite::Error| {
            locked.set(is_locked(&error));
            io(error)
        };
        with_connection(root, &self.log, |conn| {
            let at = self.stamp();
            conn.execute_batch("BEGIN IMMEDIATE").map_err(failed)?;
            let written = lines.iter().try_for_each(|line| {
                conn.execute(
                    "INSERT INTO job_events (job_id, line, created_at) VALUES (?1, ?2, ?3)",
                    params![job_id, line, at],
                )
                .map(|_| ())
            });
            match written {
                Ok(()) => conn.execute_batch("COMMIT").map_err(failed),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(failed(error))
                }
            }
        })
        .map_err(|error| AppendFailure {
            locked: locked.get() || error.message == LOCKED_TEXT,
            error,
        })
    }

    /// Ends a job's row: its status, when it ended, its exit code and the error it shows. The row
    /// takes the end whatever it said before, as in v0.6.3: another Arbor on the same library
    /// ends the `running` rows older than itself as closed (see [`JobRows::reconcile`]), this
    /// process's jobs included, and the job's own end then replaces that one. A job with no row
    /// is no error.
    pub fn finish(
        &self,
        root: &Path,
        job_id: &str,
        status: JobStatus,
        exit_code: i32,
        error_summary: Option<&str>,
    ) -> Result<(), ApiError> {
        with_connection(root, &self.log, |conn| {
            conn.execute(
                "UPDATE jobs SET status = ?1, finished_at = ?2, exit_code = ?3, error_summary = ?4
                 WHERE id = ?5",
                params![
                    RowStatus::from(status).as_str(),
                    self.stamp(),
                    exit_code,
                    error_summary,
                    job_id,
                ],
            )
            .map_err(io)?;
            Ok(())
        })
    }

    /// The newest `limit` rows, newest first.
    pub fn list(&self, root: &Path, limit: u32) -> Result<Vec<JobSummary>, ApiError> {
        with_connection(root, &self.log, |conn| list_jobs(conn, limit))
    }

    /// A job's output lines, oldest first.
    pub fn events(&self, root: &Path, job_id: &str) -> Result<Vec<JobEventRow>, ApiError> {
        with_connection(root, &self.log, |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT line, created_at FROM job_events WHERE job_id = ?1 ORDER BY id ASC",
                )
                .map_err(io)?;
            let rows = stmt
                .query_map(params![job_id], |row| {
                    Ok(JobEventRow {
                        line: row.get(0)?,
                        created_at: row.get(1)?,
                    })
                })
                .map_err(io)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(io)
        })
    }

    /// Ends every `running` or `queued` row left by an app that closed: those that began before
    /// this process, other than the jobs it still owns. A `running` row whose events include
    /// `cancelled` ends Cancelled, any other Failed, both with [`ARBOR_CLOSED_SUMMARY`]. A
    /// `queued` row never started: it ends Cancelled with [`ARBOR_CLOSED_NOT_STARTED_SUMMARY`].
    /// Returns how many rows it ended.
    ///
    /// The rows are looked for first, on a read that waits for no writer. With none left once
    /// the jobs this process owns are spared, the answer is 0 and the database's write lock is
    /// not asked for. Otherwise one write transaction ends all of them: when another connection
    /// holds the write lock for longer than [`crate::db::BUSY_TIMEOUT`] the answer is `Io`
    /// "database is locked" and nothing has changed, after one wait whatever the number of rows.
    /// Each update names the status the search found, so a row that ended between the search and
    /// the transaction is not touched. A row that can't be ended is logged and skipped. A search
    /// or a commit that fails is an `Io` error, and a failed commit is rolled back.
    pub fn reconcile(&self, root: &Path, spared: &Spared<'_>) -> Result<usize, ApiError> {
        with_connection(root, &self.log, |conn| {
            let stale = stale_rows(conn, spared)?;
            if stale.is_empty() {
                return Ok(0);
            }
            self.end_stale_rows(conn, &stale)
        })
    }

    /// Ends `stale` (id and status of each row) in one write transaction.
    fn end_stale_rows(
        &self,
        conn: &Connection,
        stale: &[(String, String)],
    ) -> Result<usize, ApiError> {
        conn.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
        let mut ended = 0;
        for (id, status) in stale {
            let result = if status == RowStatus::Queued.as_str() {
                conn.execute(
                    "UPDATE jobs SET status = ?1, finished_at = ?2, error_summary = ?3
                     WHERE id = ?4 AND status = 'queued'",
                    params![
                        RowStatus::Cancelled.as_str(),
                        self.stamp(),
                        ARBOR_CLOSED_NOT_STARTED_SUMMARY,
                        id
                    ],
                )
            } else {
                let ended_as = if has_cancelled_event(conn, id) {
                    RowStatus::Cancelled
                } else {
                    RowStatus::Failed
                };
                conn.execute(
                    "UPDATE jobs SET status = ?1, finished_at = ?2, error_summary = ?3
                     WHERE id = ?4 AND status = 'running'",
                    params![ended_as.as_str(), self.stamp(), ARBOR_CLOSED_SUMMARY, id],
                )
            };
            match result {
                Ok(changed) => ended += changed,
                Err(error) => self.log.log(
                    Level::Warn,
                    "jobs",
                    &format!("could not end stale job {id}: {error}"),
                ),
            }
        }
        match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(ended),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(io(error))
            }
        }
    }
}

/// The id and status of every `running` or `queued` row that began before `spared.app_started_at`
/// and is not one of the jobs `spared` names.
fn stale_rows(conn: &Connection, spared: &Spared<'_>) -> Result<Vec<(String, String)>, ApiError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, status FROM jobs
             WHERE status IN ('running', 'queued') AND CAST(started_at AS INTEGER) < ?1",
        )
        .map_err(io)?;
    let found = stmt
        .query_map(params![spared.app_started_at], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(io)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io)?;
    Ok(found
        .into_iter()
        .filter(|(id, _)| !spared.running.contains(id) && !spared.queued.contains(id))
        .collect())
}

fn io(error: rusqlite::Error) -> ApiError {
    ApiError::io(error.to_string())
}

/// Why [`JobRows::try_append_events`] failed.
#[derive(Debug)]
pub struct AppendFailure {
    pub error: ApiError,
    /// Another connection held the database for longer than the busy timeout: writing again
    /// later can work.
    pub locked: bool,
}

/// SQLite's text for its busy code.
const LOCKED_TEXT: &str = "database is locked";

/// Whether SQLite refused because another connection holds the database.
fn is_locked(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// A job id: `job-` and the time in nanoseconds in hex, as v0.6.3 makes it. The time is the
/// system's, not Core's clock: an id has to differ from every other, and a clock that stands
/// still (a test's) would hand out one id twice. It is raised past the last id this process made,
/// so two calls in one nanosecond differ too.
pub fn new_job_id() -> JobId {
    static LAST: Mutex<u128> = Mutex::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let nanos = nanos.max(*last + 1);
    *last = nanos;
    JobId(format!("job-{nanos:x}"))
}

/// When the user selected the work, in nanoseconds of Core's clock: orders the queue.
pub fn selected_at(clock: &dyn Clock) -> u128 {
    let now = clock.now();
    let seconds = u128::try_from(now.timestamp()).unwrap_or(0);
    seconds * 1_000_000_000 + u128::from(now.timestamp_subsec_nanos())
}

fn list_jobs(conn: &Connection, limit: u32) -> Result<Vec<JobSummary>, ApiError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, status, trigger_kind, plan_json, model_id, started_at, finished_at, error_summary, exit_code
             FROM jobs ORDER BY started_at DESC LIMIT ?1",
        )
        .map_err(io)?;
    let rows = stmt
        .query_map(params![limit], |row| {
            let trigger_kind: String = row.get(2)?;
            // A row with no plan text fails the whole list, as in v0.6.3: Core writes a plan for
            // every row it makes.
            let plan_json: String = row.get(3)?;
            let (course, digests) = scope_from_plan(&trigger_kind, &plan_json);
            Ok(JobSummary {
                id: row.get(0)?,
                status: row.get(1)?,
                skill: skill_from_plan(&trigger_kind, &plan_json),
                trigger_kind,
                model_id: row.get(4)?,
                started_at: row.get(5)?,
                finished_at: row.get(6)?,
                error_summary: row.get(7)?,
                exit_code: row.get(8)?,
                course,
                digests,
            })
        })
        .map_err(io)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(io)
}

fn has_cancelled_event(conn: &Connection, job_id: &str) -> bool {
    let Ok(mut stmt) =
        conn.prepare("SELECT line FROM job_events WHERE job_id = ?1 AND line LIKE '%cancelled%'")
    else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![job_id], |row| row.get::<_, String>(0)) else {
        return false;
    };
    let found = rows.flatten().any(|line| {
        serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|value| {
                value
                    .get("type")
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
            })
            .as_deref()
            == Some("cancelled")
    });
    found
}

/// Class and lecture scope of a job, parsed from `plan_json` like [`skill_from_plan`].
/// Study rows carry `{course, digests}`. Update rows carry `{selections: [{path}]}`: the
/// paths are the scope and the class is the first path component when all agree.
pub fn scope_from_plan(
    trigger_kind: &str,
    plan_json: &str,
) -> (Option<String>, Option<Vec<String>>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(plan_json) else {
        return (None, None);
    };
    if trigger_kind == "study" {
        let course = value
            .get("course")
            .and_then(|c| c.as_str())
            .map(str::to_string);
        let digests = value
            .get("digests")
            .and_then(|d| d.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|d| d.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .filter(|items| !items.is_empty());
        return (course, digests);
    }
    // A job for exactly one class says so (every Update job the scheduler starts does).
    let single_course = value
        .get("courses")
        .and_then(|c| c.as_array())
        .filter(|courses| courses.len() == 1)
        .and_then(|courses| courses[0].as_str())
        .map(str::to_string);
    let Some(selections) = value.get("selections").and_then(|s| s.as_array()) else {
        return (single_course, None);
    };
    let paths: Vec<String> = selections
        .iter()
        .filter_map(|s| s.get("path").and_then(|p| p.as_str()).map(str::to_string))
        .collect();
    if paths.is_empty() {
        return (single_course, None);
    }
    let mut classes = paths
        .iter()
        .map(|p| p.split('/').next().unwrap_or(p.as_str()));
    let first = classes.next();
    let course = match first {
        Some(first) if classes.all(|c| c == first) && paths.iter().any(|p| p.contains('/')) => {
            Some(first.to_string())
        }
        _ => single_course,
    };
    (course, Some(paths))
}

/// The skill a job ran: a study job's own, or `embed` for the reindex job.
pub fn skill_from_plan(trigger_kind: &str, plan_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(plan_json).ok()?;
    if trigger_kind == "study" {
        return value
            .get("skill")
            .and_then(|skill| skill.as_str())
            .map(str::to_string);
    }
    if value.get("op").and_then(|op| op.as_str()) == Some("embed") {
        return Some("embed".to_string());
    }
    None
}

/// How a worker's last line and exit code end a job: its status and the error to show.
pub fn resolve_terminal_status(
    line: &str,
    exit_code: i32,
    provider_label: &str,
) -> (JobStatus, Option<String>) {
    let auth_fallback = || format!("{provider_label} is not authenticated");
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
        if value.get("type").and_then(|t| t.as_str()) == Some("cancelled") {
            return (JobStatus::Cancelled, None);
        }
        if value.get("type").and_then(|t| t.as_str()) == Some("auth_failed") {
            let reason = value
                .get("reason")
                .and_then(|r| r.as_str())
                .map(str::to_string)
                .unwrap_or_else(auth_fallback);
            return (JobStatus::Failed, Some(reason));
        }
        if value.get("type").and_then(|t| t.as_str()) == Some("error") {
            let message = value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("worker error")
                .to_string();
            return (JobStatus::Failed, Some(message));
        }
    }
    if exit_code == 3 {
        return (JobStatus::Failed, Some(auth_fallback()));
    }
    if exit_code != 0 {
        return (
            JobStatus::Failed,
            Some(format!("worker exited with code {exit_code}")),
        );
    }
    (JobStatus::Succeeded, None)
}

/// Job summary for a `skill_failed` event, used when the worker then exits nonzero. Without it
/// the Jobs row only says "worker exited with code 1".
pub fn skill_failure_summary(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|t| t.as_str()) != Some("skill_failed") {
        return None;
    }
    let skill = value
        .get("skill")
        .and_then(|s| s.as_str())
        .unwrap_or("skill");
    Some(match value.get("message").and_then(|m| m.as_str()) {
        Some(message) if !message.trim().is_empty() => {
            format!("Study {skill} failed: {}", message.trim())
        }
        _ => format!("Study {skill} failed"),
    })
}

/// A nonzero exit without its own summary takes the last skill failure instead.
pub fn prefer_skill_failure(
    resolved: (JobStatus, Option<String>),
    exit_code: i32,
    skill_failure: Option<String>,
) -> (JobStatus, Option<String>) {
    match (resolved, skill_failure) {
        ((JobStatus::Failed, _), Some(summary)) if exit_code != 0 && exit_code != 3 => {
            (JobStatus::Failed, Some(summary))
        }
        (resolved, _) => resolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;

    /// The search and the transaction are two steps, and a job can end between them. The rows
    /// the search found are ended only if they still have the status it saw.
    #[test]
    fn a_row_that_ended_between_the_search_and_the_transaction_is_left_as_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let clock = Arc::new(FixedClock(chrono::DateTime::UNIX_EPOCH));
        let log = LogWriter::with_output(
            Err(std::io::Error::other("no log in these tests")),
            "the test log",
            Level::Debug,
            clock.clone(),
            Box::new(|_| {}),
        );
        let rows = JobRows::new(log.clone(), clock);
        let make = |status| {
            rows.create(&root, JobTrigger::Manual, "m", "{}", status)
                .unwrap()
        };
        let (running, still_running, queued) = (
            make(RowStatus::Running),
            make(RowStatus::Running),
            make(RowStatus::Queued),
        );
        let spared = Spared {
            running: &[],
            queued: &[],
            app_started_at: 1000,
        };

        let ended = with_connection(&root, &log, |conn| {
            let stale = stale_rows(conn, &spared)?;
            assert_eq!(stale.len(), 3);
            rows.finish(&root, running.as_str(), JobStatus::Succeeded, 0, None)?;
            rows.finish(&root, queued.as_str(), JobStatus::Cancelled, 0, None)?;
            rows.end_stale_rows(conn, &stale)
        })
        .unwrap();

        assert_eq!(ended, 1);
        let status = |id: &JobId| {
            rows.list(&root, 10)
                .unwrap()
                .into_iter()
                .find(|job| job.id == id.as_str())
                .map(|job| (job.status, job.error_summary))
                .unwrap()
        };
        assert_eq!(status(&running), ("succeeded".to_string(), None));
        assert_eq!(status(&queued), ("cancelled".to_string(), None));
        assert_eq!(
            status(&still_running),
            ("failed".to_string(), Some(ARBOR_CLOSED_SUMMARY.to_string()))
        );
    }
}
