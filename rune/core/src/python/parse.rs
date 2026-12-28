//! Reads what the Python worker printed, and says what went wrong in v0.6.3's words.

use serde_json::Value;

/// The most of the worker's standard error an error text shows.
pub const STDERR_TAIL_BYTES: usize = 600;

/// The last `max_bytes` of `trimmed`, never starting inside a character.
pub fn stderr_tail(trimmed: &str, max_bytes: usize) -> &str {
    if trimmed.len() <= max_bytes {
        return trimmed;
    }
    let mut start = trimmed.len() - max_bytes;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    &trimmed[start..]
}

/// Finds the worker's answer among its output lines: the last line that is JSON. Fed one line at
/// a time, so a streamed run never keeps its whole output.
#[derive(Default)]
pub struct ResultLine {
    last_valid: Option<Value>,
    last_line: Option<String>,
}

impl ResultLine {
    pub fn feed(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            self.last_valid = Some(value);
        }
        self.last_line = Some(line.to_string());
    }

    /// The answer, or why there is none. `exit_code` is the worker's own, `None` for a clean
    /// exit or one that ended by a signal.
    pub fn finish(self, stderr: &str, exit_code: Option<i32>) -> Result<Value, String> {
        if let Some(value) = self.last_valid {
            return Ok(value);
        }
        if let Some(last) = self.last_line {
            let reason = serde_json::from_str::<Value>(&last)
                .err()
                .map_or_else(String::new, |e| e.to_string());
            return Err(format!("invalid worker json: {reason}: {last}"));
        }
        if let Some(code) = exit_code.filter(|code| *code != 0) {
            let tail = stderr_tail(stderr.trim(), STDERR_TAIL_BYTES);
            return Err(format!("worker failed to start (exit {code}): {tail}"));
        }
        Err(format!("worker produced no output (stderr: {stderr})"))
    }
}

/// The worker's answer in `stdout`: its last JSON line. Errors are v0.6.3's:
/// `invalid worker json: <why>: <line>` when the last line isn't JSON and no earlier one is,
/// `worker failed to start (exit N): <the last 600 bytes of stderr>` when it printed nothing and
/// exited non-zero, and `worker produced no output (stderr: …)` otherwise.
pub fn parse_worker_json_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> Result<Value, String> {
    let mut result = ResultLine::default();
    for line in stdout.lines() {
        result.feed(line);
    }
    result.finish(stderr, exit_code)
}
