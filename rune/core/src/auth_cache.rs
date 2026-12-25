//! The last sign-in answer of each provider, and what the background refresh may ask about.
//!
//! Every check is numbered when it starts. An answer is kept only if no later check has answered
//! and nothing has dropped the provider's answer since the check started, so a slow check can't
//! bring back the sign-in state of a key that has been replaced.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const AUTH_CACHE_TTL: Duration = Duration::from_secs(60);

/// The cache is a value the caller owns, so two backends in one process never share answers.
#[derive(Default)]
pub struct AuthCache {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The number of the last check that started.
    checks: u64,
    providers: HashMap<String, Provider>,
}

#[derive(Default)]
struct Provider {
    answer: Option<Answer>,
    /// Checks numbered up to this one started before the answer was last dropped.
    stale_up_to: u64,
    /// Checks numbered up to this one started before the provider or its key last changed. A
    /// refusal they meet was for what has been replaced. A dropped answer doesn't make one
    /// stale: the key is the same and asking for it would bring the prompt back.
    changed_up_to: u64,
    running: usize,
    /// A Keychain read was refused: asking again in the background would bring the prompt back.
    keychain_denied: bool,
}

struct Answer {
    check: u64,
    at: Instant,
    value: Value,
}

/// One running sign-in check. Dropping it ends the check, with or without an answer.
pub struct Check<'a> {
    cache: &'a AuthCache,
    provider: String,
    number: u64,
}

impl AuthCache {
    pub fn new() -> AuthCache {
        AuthCache::default()
    }

    /// The answer kept for `provider`, unless it is older than the TTL or `force` asks for a
    /// fresh one.
    pub fn get(&self, provider: &str, now: Instant, force: bool) -> Option<Value> {
        if force {
            return None;
        }
        let state = self.state();
        let answer = state.providers.get(provider)?.answer.as_ref()?;
        if now.duration_since(answer.at) > AUTH_CACHE_TTL {
            return None;
        }
        Some(answer.value.clone())
    }

    /// Starts a check somebody is waiting for, such as the one before a job. It always runs.
    pub fn check(&self, provider: &str) -> Check<'_> {
        Self::start(self, &mut self.state(), provider)
    }

    /// Starts the background refresh's check: `None` while another check of `provider` runs, or
    /// after a refused Keychain read until the provider or its key changes.
    pub fn refresh(&self, provider: &str) -> Option<Check<'_>> {
        let mut state = self.state();
        if let Some(p) = state.providers.get(provider) {
            if p.running > 0 || p.keychain_denied {
                return None;
            }
        }
        Some(Self::start(self, &mut state, provider))
    }

    fn start<'a>(cache: &'a AuthCache, state: &mut State, provider: &str) -> Check<'a> {
        state.checks += 1;
        let number = state.checks;
        state
            .providers
            .entry(provider.to_string())
            .or_default()
            .running += 1;
        Check {
            cache,
            provider: provider.to_string(),
            number,
        }
    }

    /// The key of `provider` was saved or cleared.
    pub fn key_changed(&self, provider: &str) {
        let mut state = self.state();
        Self::forget(&mut state, provider);
    }

    /// The settings' provider was saved as `to` where it was `from`.
    pub fn provider_changed(&self, from: &str, to: &str) {
        let (from, to) = (from.trim(), to.trim());
        if from == to {
            return;
        }
        let mut state = self.state();
        Self::forget(&mut state, from);
        Self::forget(&mut state, to);
    }

    /// Drops the answer kept for `provider`, whatever it was: its worker said it is not signed in.
    pub fn invalidate(&self, provider: &str) {
        let mut state = self.state();
        Self::drop_answer(&mut state, provider);
    }

    /// Drops the answer of a provider whose job or chat failed for want of a sign-in.
    pub fn invalidate_if_auth_failure(&self, summary: Option<&str>, provider: &str) {
        if summary.is_some_and(|text| text.contains("is not authenticated")) {
            let mut state = self.state();
            Self::drop_answer(&mut state, provider);
        }
    }

    fn forget(state: &mut State, provider: &str) {
        Self::drop_answer(state, provider);
        let checks = state.checks;
        if let Some(p) = state.providers.get_mut(provider) {
            p.changed_up_to = checks;
            p.keychain_denied = false;
        }
    }

    fn drop_answer(state: &mut State, provider: &str) {
        let checks = state.checks;
        if let Some(p) = state.providers.get_mut(provider) {
            p.answer = None;
            p.stale_up_to = checks;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while the lock is held, and a half-written map can't be left behind.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Check<'_> {
    /// Keeps the answer, if it says whether the provider is signed in.
    pub fn finish(self, now: Instant, value: Value) {
        if value.get("authenticated").is_none() {
            return;
        }
        let mut state = self.cache.state();
        let Some(p) = state.providers.get_mut(&self.provider) else {
            return;
        };
        let newer_answer = p.answer.as_ref().is_some_and(|a| a.check > self.number);
        if self.number <= p.stale_up_to || newer_answer {
            return;
        }
        p.answer = Some(Answer {
            check: self.number,
            at: now,
            value,
        });
    }

    /// The check found that the Keychain read of this provider's key was refused.
    pub fn keychain_denied(&self) {
        let mut state = self.cache.state();
        if let Some(p) = state.providers.get_mut(&self.provider) {
            if self.number > p.changed_up_to {
                p.keychain_denied = true;
            }
        }
    }
}

impl Drop for Check<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.cache.state().providers.get_mut(&self.provider) {
            p.running -= 1;
        }
    }
}
