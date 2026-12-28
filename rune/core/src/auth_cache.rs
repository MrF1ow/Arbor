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

impl State {
    /// Whether the check numbered `number` of `provider` is overtaken: the answer of the provider
    /// was dropped after the check started, because its key or the settings' provider changed, or
    /// its worker said it is not signed in. What the check finds is of what was replaced. This is
    /// the one place that says it, for the answer that is turned away and for the look that is
    /// asked for.
    fn overtaken(&self, provider: &str, number: u64) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|p| number <= p.stale_up_to)
    }
}

/// One running sign-in check. Dropping it ends the check, with or without an answer.
pub struct Check<'a> {
    cache: &'a AuthCache,
    provider: String,
    number: u64,
    /// Run when the check ends overtaken.
    overtaken: Option<Box<dyn FnOnce() + 'a>>,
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
            overtaken: None,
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

/// What became of the answer of a check that ended ([`Check::finish`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// The answer is kept as the provider's.
    Kept,
    /// The answer does not say whether the provider is signed in, so nothing is kept. Nothing is
    /// known about it either, so it is no older than anything.
    Unusable,
    /// A check that started later has answered already, and its answer is kept: this one is older.
    Newer,
    /// What the check saw is no longer how things are: the provider or its key changed, or its
    /// worker said it is not signed in, after the check started. The answer is not kept, and a
    /// caller that tells anybody of answers should not tell of this one.
    Dropped,
}

impl<'a> Check<'a> {
    /// Has `then` run when the check ends overtaken (see [`Check::finish`]): with an answer, with
    /// an answer that says nothing, with no answer (an error) or in a panic, since it runs when the
    /// check is dropped. Nothing is run for a check that nothing overtook, so a check that fails
    /// on its own is not looked at again by it.
    pub fn when_overtaken(mut self, then: impl FnOnce() + 'a) -> Check<'a> {
        self.overtaken = Some(Box::new(then));
        self
    }

    /// Keeps the answer, if it says whether the provider is signed in and is not out of date, and
    /// says which it was. The check has ended when this returns.
    pub fn finish(self, now: Instant, value: Value) -> Finish {
        let mut state = self.cache.state();
        if state.overtaken(&self.provider, self.number) {
            return Finish::Dropped;
        }
        if value.get("authenticated").is_none() {
            return Finish::Unusable;
        }
        let Some(p) = state.providers.get_mut(&self.provider) else {
            return Finish::Dropped;
        };
        if p.answer.as_ref().is_some_and(|a| a.check > self.number) {
            return Finish::Newer;
        }
        p.answer = Some(Answer {
            check: self.number,
            at: now,
            value,
        });
        Finish::Kept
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
        let overtaken = {
            let mut state = self.cache.state();
            if let Some(p) = state.providers.get_mut(&self.provider) {
                p.running -= 1;
            }
            state.overtaken(&self.provider, self.number)
        };
        // With the cache's lock let go: what runs may ask the cache.
        if let Some(then) = self.overtaken.take().filter(|_| overtaken) {
            then();
        }
    }
}
