//! A worker command's whole answer: what it printed on each stream and how it ended, read as
//! v0.6.3 read the answer of a lecture command.
//!
//! The bridge's own JSON call gives its error in its own shape ("worker failed to start (exit 1):
//! <the last 600 bytes of standard error>"), which holds the build lines `uv` prints before a
//! refusal and loses the failure lines of a command that did part of its work. A lecture command
//! is asked through [`PythonBridge::run_captured`](crate::PythonBridge::run_captured) instead,
//! which keeps stdout, stderr and the exit code, and the words of an error come from here:
//!
//! * a refusal is exit 1 with the worker's one line last on standard error, and that line is the
//!   message;
//! * any other end names the exit code (or the stop) with that last line;
//! * the JSON is read only from a worker that exited 0.

use serde_json::Value;

use crate::api::worker_error;
use crate::error::ApiError;
use crate::python::parse::parse_worker_json_output;
use crate::python::rules::worker_deadline;
use crate::python::WorkerOutput;
use crate::Core;

/// The non-empty lines the worker wrote to standard error, trimmed.
pub(crate) fn stderr_lines(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// What a lecture command says when its worker did not succeed.
pub(crate) fn failure_message(output: &WorkerOutput) -> String {
    let lines = stderr_lines(&output.stderr);
    match (output.code, lines.last()) {
        (Some(1), Some(line)) => line.clone(),
        (Some(code), Some(line)) => format!("worker failed (exit {code}): {line}"),
        (None, Some(line)) => format!("worker was stopped: {line}"),
        (Some(code), None) => format!("worker failed (exit {code})"),
        (None, None) => "worker was stopped".to_string(),
    }
}

/// The error a lecture command's worker ended with: [`failure_message`] as `Io`, and the kinds
/// that come from the text of a worker's error (the viewer's refusal is `Invalid`, "The library
/// is busy" is `Busy`).
pub(crate) fn failure(output: &WorkerOutput) -> ApiError {
    worker_error(ApiError::io(failure_message(output)))
}

/// The JSON a lecture command printed, or what it refused with.
///
/// Errors: [`failure`] for a worker that did not exit 0; `Io` "invalid worker json: <why>" (and
/// the bridge's other texts for no output) for one that exited 0 and printed no JSON.
pub(crate) fn lecture_command_json(output: &WorkerOutput) -> Result<Value, ApiError> {
    if output.code != Some(0) {
        return Err(failure(output));
    }
    parse_worker_json_output(&output.stdout, &output.stderr, output.code).map_err(ApiError::io)
}

/// Runs one lecture command's worker to its end and keeps everything it said.
///
/// Errors: the bridge's, for a worker that can't be started, a deadline and the output limit.
pub(crate) fn run_captured(core: &Core, sub: &[String]) -> Result<WorkerOutput, ApiError> {
    core.bridge().run_captured(sub, worker_deadline(sub))
}
