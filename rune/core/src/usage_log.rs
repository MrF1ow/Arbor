//! Weekly provider usage, summed from this machine's `provider_calls.jsonl`.
//!
//! The worker's provider registry appends one line per provider call to
//! `<root>/.arbor/users/<user>/local/provider_calls.jsonl`:
//! `{"ts", "provider", "model", "input_tokens", "output_tokens", "source"}`. Core never writes
//! that file and never keeps a line of it: a summary holds the provider's name and four counts,
//! and the errors here name the file and the system's reason, nothing a line says.
//!
//! How the file reads when it isn't what it should be, as v0.6.3 reads it: a line that doesn't
//! parse, has no provider or has no readable `ts` is skipped; a missing file is no usage; one that
//! can't be read (not text, no access) fails the call as `Io`. Calls made on an SSH worker are
//! logged on that worker's root and are not counted here.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ApiError;
use crate::library_paths::{resolve_for_write, UserArea, UserNames};

/// The days a summary covers when none is asked for.
pub const DEFAULT_DAYS: u32 = 7;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsageSummary {
    pub provider: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Calls where the provider reported both counts.
    pub tokens_known: u64,
}

/// Sum the calls in `log` whose `ts` is in the rolling window
/// `now - days*24h < ts <= now`, per provider, sorted by provider.
/// Malformed lines and lines without a provider or a readable `ts` are skipped.
pub fn summarize_calls(log: &str, now: DateTime<Utc>, days: u32) -> Vec<ProviderUsageSummary> {
    let oldest = now
        .checked_sub_signed(Duration::days(i64::from(days)))
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    let mut by_provider: BTreeMap<String, ProviderUsageSummary> = BTreeMap::new();
    for line in log.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(provider) = entry.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let Some(ts) = entry
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|parsed| parsed.with_timezone(&Utc))
        else {
            continue;
        };
        if ts <= oldest || ts > now {
            continue;
        }
        let input = entry.get("input_tokens").and_then(Value::as_u64);
        let output = entry.get("output_tokens").and_then(Value::as_u64);
        let summary =
            by_provider
                .entry(provider.to_string())
                .or_insert_with(|| ProviderUsageSummary {
                    provider: provider.to_string(),
                    requests: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    tokens_known: 0,
                });
        summary.requests += 1;
        summary.input_tokens = summary.input_tokens.saturating_add(input.unwrap_or(0));
        summary.output_tokens = summary.output_tokens.saturating_add(output.unwrap_or(0));
        if input.is_some() && output.is_some() {
            summary.tokens_known += 1;
        }
    }
    by_provider.into_values().collect()
}

/// The calls of the last `days` days up to `now`, per provider.
pub fn usage_summary_at(
    names: &dyn UserNames,
    root: &Path,
    days: u32,
    now: DateTime<Utc>,
) -> Result<Vec<ProviderUsageSummary>, ApiError> {
    // A library that isn't there has made no calls.
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let area = UserArea::open(names, root)?;
    let path = resolve_for_write(root, area.relative("local").join("provider_calls.jsonl"))?;
    let log = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ApiError::io(format!(
                "could not read {}: {err}",
                path.display()
            )))
        }
    };
    Ok(summarize_calls(&log, now, days))
}
