//! The sign-in and usage caches.

mod common;

use std::time::{Duration, Instant};

use arbor_core::auth_cache::Finish;
use arbor_core::{AuthCache, UsageCache};
use serde_json::{json, Value};

fn signed_in() -> Value {
    json!({ "authenticated": true })
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A cache that holds `provider`'s answer, checked at `t0`.
fn cached(provider: &str, t0: Instant) -> AuthCache {
    let cache = AuthCache::new();
    cache.check(provider).finish(t0, signed_in());
    cache
}

#[test]
fn ttl_returns_fresh_and_expires_stale() {
    let t0 = Instant::now();
    let cache = cached("codex", t0);
    assert_eq!(cache.get("codex", t0 + secs(30), false), Some(signed_in()));
    assert_eq!(cache.get("codex", t0 + secs(60), false), Some(signed_in()));
    assert_eq!(cache.get("codex", t0 + secs(61), false), None);
    assert_eq!(cache.get("grok", t0, false), None);
}

#[test]
fn force_skips_cache() {
    let t0 = Instant::now();
    let cache = cached("grok", t0);
    assert_eq!(cache.get("grok", t0, true), None);
}

#[test]
fn invalidate_drops_matching_provider() {
    let t0 = Instant::now();
    let cache = cached("codex", t0);
    cache.check("grok").finish(t0, signed_in());
    cache.key_changed("grok");
    assert_eq!(cache.get("codex", t0, false), Some(signed_in()));
    assert_eq!(cache.get("grok", t0, false), None);
}

#[test]
fn finish_says_what_became_of_the_answer() {
    let t0 = Instant::now();
    let cache = AuthCache::new();
    // Kept: nothing came in between.
    assert_eq!(cache.check("claude").finish(t0, signed_in()), Finish::Kept);
    // Unusable: it does not say whether the provider is signed in.
    assert_eq!(
        cache.check("claude").finish(t0, json!({ "error": "boom" })),
        Finish::Unusable
    );
    // Newer: a check that started later has answered first.
    let early = cache.check("codex");
    let late = cache.check("codex");
    assert_eq!(late.finish(t0, signed_in()), Finish::Kept);
    assert_eq!(early.finish(t0, signed_in()), Finish::Newer);
    // Dropped: the key changed, or the worker said it is not signed in, while the check ran.
    let overtaken = cache.check("grok");
    cache.key_changed("grok");
    assert_eq!(overtaken.finish(t0, signed_in()), Finish::Dropped);
    let refused = cache.check("grok");
    cache.invalidate("grok");
    assert_eq!(refused.finish(t0, signed_in()), Finish::Dropped);
    let switched = cache.check("claude");
    cache.provider_changed("claude", "codex");
    assert_eq!(switched.finish(t0, signed_in()), Finish::Dropped);
    // Dropped too when the answer says nothing: an answer of what was replaced is not news.
    let silent = cache.check("grok");
    cache.key_changed("grok");
    assert_eq!(
        silent.finish(t0, json!({ "error": "boom" })),
        Finish::Dropped
    );
    // Nothing of the dropped answers was kept, and a check that starts after the change is kept.
    assert_eq!(cache.get("grok", t0, false), None);
    assert_eq!(cache.check("grok").finish(t0, signed_in()), Finish::Kept);
}

#[test]
fn a_check_says_when_it_ends_that_it_was_overtaken_however_it_ends() {
    use std::cell::Cell;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    let t0 = Instant::now();
    let cache = AuthCache::new();
    let told = Cell::new(0);
    let check = |provider: &str| {
        let told = &told;
        cache
            .check(provider)
            .when_overtaken(move || told.set(told.get() + 1))
    };
    let answers = [signed_in(), json!({ "error": "boom" })];

    // Nothing came in between: no look is asked for, with an answer or without one (a check that
    // fails by itself is not looked at again at once).
    for answer in &answers {
        check("claude").finish(t0, answer.clone());
    }
    drop(check("claude"));
    assert_eq!(
        told.get(),
        0,
        "a check that nothing overtook asked for a look"
    );

    // A change before the check began is not what the check missed.
    cache.key_changed("claude");
    check("claude").finish(t0, signed_in());
    assert_eq!(told.get(), 0);

    // A change while it ran: asked for when it ends, whichever way it ends.
    let mut expected = 0;
    for answer in &answers {
        let running = check("claude");
        cache.key_changed("claude");
        assert_eq!(running.finish(t0, answer.clone()), Finish::Dropped);
        expected += 1;
        assert_eq!(told.get(), expected, "ended with {answer}");
    }
    let running = check("claude");
    cache.provider_changed("claude", "codex");
    drop(running);
    expected += 1;
    assert_eq!(told.get(), expected, "ended with no answer");
    let running = check("claude");
    cache.invalidate("claude");
    drop(running);
    expected += 1;
    assert_eq!(told.get(), expected, "ended after the answer was dropped");
    let running = check("claude");
    cache.key_changed("claude");
    let ended = catch_unwind(AssertUnwindSafe(move || {
        let _running = running;
        panic!("the worker died");
    }));
    assert!(ended.is_err());
    expected += 1;
    assert_eq!(told.get(), expected, "ended in a panic");
}

#[test]
fn what_runs_when_a_check_ends_overtaken_may_ask_the_cache() {
    let t0 = Instant::now();
    let cache = AuthCache::new();
    let asked = std::cell::Cell::new(false);
    let running = cache.check("claude").when_overtaken(|| {
        // The cache's own lock is not held: this would wait for ever on it otherwise.
        cache.check("codex").finish(t0, signed_in());
        asked.set(true);
    });
    cache.key_changed("claude");
    drop(running);
    assert!(asked.get());
}

#[test]
fn an_answer_that_does_not_say_whether_it_is_signed_in_is_not_kept() {
    let t0 = Instant::now();
    let cache = AuthCache::new();
    cache.check("codex").finish(t0, json!({ "error": "boom" }));
    assert_eq!(cache.get("codex", t0, false), None);
}

#[test]
fn invalidate_drops_the_answer_of_one_provider_and_a_check_that_began_before_cannot_bring_it_back()
{
    let t0 = Instant::now();
    let cache = cached("claude", t0);
    cache.check("grok").finish(t0, signed_in());
    // A check that is under way when the worker says the provider is not signed in answers for
    // what that report has just replaced.
    let late = cache.check("claude");
    cache.invalidate("claude");
    assert_eq!(cache.get("claude", t0, false), None);
    assert_eq!(cache.get("grok", t0, false), Some(signed_in()));
    late.finish(t0, signed_in());
    assert_eq!(cache.get("claude", t0, false), None);
    // Unlike a key change, it does not stop the next check from being kept, and asking for
    // a provider the cache never saw is no error.
    cache.check("claude").finish(t0, signed_in());
    assert_eq!(cache.get("claude", t0, false), Some(signed_in()));
    cache.invalidate("never-seen");
}

#[test]
fn only_a_sign_in_failure_drops_the_answer() {
    let t0 = Instant::now();
    let cache = cached("grok", t0);
    cache.invalidate_if_auth_failure(None, "grok");
    cache.invalidate_if_auth_failure(Some("network error"), "grok");
    cache.invalidate_if_auth_failure(Some("the proxy was not authenticated"), "grok");
    assert_eq!(cache.get("grok", t0, false), Some(signed_in()));
    cache.invalidate_if_auth_failure(Some("Grok is not authenticated"), "grok");
    assert_eq!(cache.get("grok", t0, false), None);
}

#[test]
fn changing_provider_drops_both_answers_and_saving_the_same_one_drops_none() {
    let t0 = Instant::now();
    let cache = cached("codex", t0);
    cache.check("grok").finish(t0, signed_in());
    cache.check("claude").finish(t0, signed_in());
    cache.provider_changed("codex", " codex ");
    assert_eq!(cache.get("codex", t0, false), Some(signed_in()));
    cache.provider_changed("codex", " grok");
    assert_eq!(cache.get("codex", t0, false), None);
    assert_eq!(cache.get("grok", t0, false), None);
    assert_eq!(cache.get("claude", t0, false), Some(signed_in()));
}

#[test]
fn the_background_refresh_skips_while_a_check_runs() {
    let cache = AuthCache::new();
    let first = cache.check("codex");
    let second = cache.check("codex");
    assert!(cache.refresh("codex").is_none());
    assert!(cache.refresh("grok").is_some(), "another provider is free");
    drop(first);
    assert!(cache.refresh("codex").is_none(), "one check still runs");
    second.finish(Instant::now(), signed_in());
    let refresh = cache.refresh("codex").expect("nothing runs now");
    assert!(cache.refresh("codex").is_none(), "the refresh runs");
    drop(refresh);
    assert!(cache.refresh("codex").is_some());
}

#[test]
fn a_check_that_started_earlier_does_not_replace_a_later_answer() {
    let t0 = Instant::now();
    let cache = AuthCache::new();
    let refresh = cache.refresh("codex").unwrap();
    let forced = cache.check("codex");
    forced.finish(t0, json!({ "authenticated": false }));
    refresh.finish(t0 + secs(1), signed_in());
    assert_eq!(
        cache.get("codex", t0 + secs(1), false),
        Some(json!({ "authenticated": false }))
    );
    cache.check("codex").finish(t0 + secs(2), signed_in());
    assert_eq!(cache.get("codex", t0 + secs(2), false), Some(signed_in()));
}

#[test]
fn an_answer_asked_for_before_a_key_change_is_not_kept() {
    let t0 = Instant::now();
    let cache = AuthCache::new();
    let before = cache.check("openai_api");
    cache.key_changed("openai_api");
    before.finish(t0, signed_in());
    assert_eq!(cache.get("openai_api", t0, false), None);
    cache.check("openai_api").finish(t0, signed_in());
    assert_eq!(cache.get("openai_api", t0, false), Some(signed_in()));
}

#[test]
fn a_refused_keychain_read_stops_the_refresh_until_the_provider_or_key_changes() {
    let cache = AuthCache::new();
    let refresh = cache.refresh("openai_api").unwrap();
    refresh.keychain_denied();
    drop(refresh);
    assert!(cache.refresh("openai_api").is_none());
    assert!(cache.refresh("anthropic_api").is_some());
    // Jobs and chats still check it, and neither a check nor a failed job lifts the mark.
    cache
        .check("openai_api")
        .finish(Instant::now(), signed_in());
    cache.invalidate_if_auth_failure(Some("is not authenticated"), "openai_api");
    cache.provider_changed("openai_api", "openai_api");
    assert!(cache.refresh("openai_api").is_none());

    cache.key_changed("openai_api");
    assert!(cache.refresh("openai_api").is_some());

    cache.check("openai_api").keychain_denied();
    assert!(cache.refresh("openai_api").is_none());
    cache.provider_changed("openai_api", "codex");
    assert!(cache.refresh("openai_api").is_some());
}

#[test]
fn a_refusal_from_before_a_key_change_does_not_stop_the_refresh() {
    let cache = AuthCache::new();
    let before = cache.check("openai_api");
    cache.key_changed("openai_api");
    before.keychain_denied();
    drop(before);
    assert!(cache.refresh("openai_api").is_some());
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Around {
    Start,
    Refusal,
    SignInFailure,
    KeyChange,
}

fn orders(events: &[Around]) -> Vec<Vec<Around>> {
    if events.is_empty() {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for (i, &first) in events.iter().enumerate() {
        let mut rest = events.to_vec();
        rest.remove(i);
        for mut order in orders(&rest) {
            order.insert(0, first);
            all.push(order);
        }
    }
    all
}

/// Every order of a refusal, a job's sign-in failure and a key or provider change around one
/// check. Only a change made after the check started may lift the refusal: the check then
/// asked about the old key, or the change came after it was refused.
#[test]
fn only_a_key_or_provider_change_makes_a_refusal_stale() {
    use Around::{KeyChange, Refusal, SignInFailure, Start};
    let changes: [fn(&AuthCache); 2] = [
        |cache| cache.key_changed("openai_api"),
        |cache| cache.provider_changed("openai_api", "codex"),
    ];
    let at = |order: &[Around], event| order.iter().position(|&e| e == event);
    let mut tried = 0;
    for events in [
        &[Start, Refusal, SignInFailure, KeyChange][..],
        &[Start, Refusal, SignInFailure],
    ] {
        // A check can only be refused once it runs.
        for order in orders(events)
            .into_iter()
            .filter(|order| at(order, Start) < at(order, Refusal))
        {
            for (which, change) in changes.iter().enumerate() {
                let cache = AuthCache::new();
                let mut check = None;
                for event in &order {
                    match event {
                        Start => check = cache.refresh("openai_api"),
                        Refusal => check.as_ref().unwrap().keychain_denied(),
                        SignInFailure => cache.invalidate_if_auth_failure(
                            Some("OpenAI API is not authenticated"),
                            "openai_api",
                        ),
                        KeyChange => change(&cache),
                    }
                }
                drop(check.expect("the check started"));
                let lifted = at(&order, KeyChange) > at(&order, Start);
                assert_eq!(
                    cache.refresh("openai_api").is_some(),
                    lifted,
                    "{order:?}, change {which}"
                );
                tried += 1;
            }
        }
    }
    assert_eq!(tried, (12 + 3) * 2);
}

#[test]
fn ttl_and_force() {
    let cache = UsageCache::new();
    let t0 = Instant::now();
    let answer = json!({ "windows": [] });
    cache.store("grok", t0, answer.clone());
    assert_eq!(
        cache.get("grok", t0 + secs(30), false),
        Some(answer.clone())
    );
    assert_eq!(
        cache.get("grok", t0 + secs(60), false),
        Some(answer.clone())
    );
    assert_eq!(cache.get("grok", t0 + secs(61), false), None);
    assert_eq!(cache.get("grok", t0, true), None);
    assert_eq!(cache.get("codex", t0, false), None);
}

#[test]
fn a_newer_usage_answer_replaces_the_older_one() {
    let cache = UsageCache::new();
    let t0 = Instant::now();
    cache.store("grok", t0, json!({ "windows": ["old"] }));
    let new = json!({ "windows": ["new"] });
    cache.store("grok", t0 + secs(61), new.clone());
    assert_eq!(cache.get("grok", t0 + secs(62), false), Some(new));
}
