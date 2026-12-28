//! How a job ended, read from the lines its worker printed and the code it exited with.

use serde_json::Value;

use crate::events::JobStatus;
use crate::job_rows::{prefer_skill_failure, resolve_terminal_status, skill_failure_summary};

/// What the worker's lines say about how the job ended, tracked as they stream by.
#[derive(Default)]
pub struct TerminalTracker {
    status: Option<JobStatus>,
    summary: Option<String>,
    skill_failure: Option<String>,
}

impl TerminalTracker {
    /// Reads one line. Says whether the worker reported that its provider is not signed in, so
    /// that the caller drops the sign-in answer it has kept.
    pub fn see(&mut self, line: &str, provider_label: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        if let Some(summary) = skill_failure_summary(&value) {
            self.skill_failure = Some(summary);
        }
        match value.get("type").and_then(Value::as_str) {
            Some("cancelled") => self.status = Some(JobStatus::Cancelled),
            Some("auth_failed") => {
                self.status = Some(JobStatus::Failed);
                self.summary = value
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(format!("{provider_label} is not authenticated")));
                return true;
            }
            Some("error") => {
                self.status = Some(JobStatus::Failed);
                self.summary = value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            _ => {}
        }
        false
    }

    /// The job's final status and summary once the worker has exited. A line the worker printed
    /// that says how it ended wins; otherwise the last line and the exit code decide. A commit
    /// that failed turns a job that didn't fail into a failed one: its files are on disk but not
    /// in git.
    pub fn resolve(
        self,
        terminal_line: &str,
        exit_code: i32,
        provider_label: &str,
        commit_error: Option<String>,
    ) -> (JobStatus, Option<String>) {
        let (status, summary) = match self.status {
            Some(status) => (status, self.summary),
            None => prefer_skill_failure(
                resolve_terminal_status(terminal_line, exit_code, provider_label),
                exit_code,
                self.skill_failure,
            ),
        };
        match commit_error {
            Some(error) if status != JobStatus::Failed => (JobStatus::Failed, Some(error)),
            _ => (status, summary),
        }
    }
}

/// The paths a `commit_paths` line lists, added to `into`. Any other line adds nothing.
pub fn parse_commit_paths(line: &str, into: &mut Vec<String>) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if value.get("type").and_then(Value::as_str) != Some("commit_paths") {
        return;
    }
    if let Some(paths) = value.get("paths").and_then(Value::as_array) {
        into.extend(paths.iter().filter_map(|p| p.as_str().map(str::to_string)));
    }
}
