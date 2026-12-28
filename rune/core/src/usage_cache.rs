//! The last usage answer of each provider, kept for [`USAGE_CACHE_TTL`]. The cache is a value the
//! caller owns, so two backends in one process never share answers.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const USAGE_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct UsageCache {
    entries: Mutex<HashMap<String, (Instant, Value)>>,
}

impl UsageCache {
    pub fn new() -> UsageCache {
        UsageCache::default()
    }

    /// The answer kept for `provider`, unless it is older than the TTL or `force` asks for a
    /// fresh one.
    pub fn get(&self, provider: &str, now: Instant, force: bool) -> Option<Value> {
        if force {
            return None;
        }
        let entries = self.entries();
        let (at, value) = entries.get(provider)?;
        if now.duration_since(*at) > USAGE_CACHE_TTL {
            return None;
        }
        Some(value.clone())
    }

    pub fn store(&self, provider: &str, now: Instant, value: Value) {
        self.entries().insert(provider.to_string(), (now, value));
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<String, (Instant, Value)>> {
        // Nothing panics while the lock is held, and a half-written map can't be left behind.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}
