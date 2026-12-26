//! The sign-in status of the active provider, kept fresh in the background: when it looks, what
//! it announces, and what it leaves alone after the Keychain refused a key.
//!
//! The provider's tool is a stand-in that logs each `check-auth` and answers with what a file
//! holds. The keys are in memory; a refused Keychain read is `MemorySecretStore::deny`, and the
//! reads the store was asked for are counted.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use arbor_core::events::CoreEvent;
use arbor_core::{ProviderOverride, SecretStore, Settings, SignInCheck};
use common::standin::{pid_in, wait_until_dead, Fifo};
use core_support::{edit, switch_to, until, Running, Setup, NOTHING, WAIT};
use serde_json::Map;

const KEY: &str = "sk-test-arbor-not-a-real-key";

fn changed(provider: &'static str) -> impl Fn(&CoreEvent) -> bool {
    move |event| matches!(event, CoreEvent::AuthChanged { provider: p } if p == provider)
}

/// A Core whose active provider is `provider`, looking every `every`.
fn signed_in_with(provider: &str, every: Duration) -> Running {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = provider.to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(every);
    setup.start()
}

/// How many calls the worker was asked for `provider`'s status.
fn asked(run: &Running, provider: &str) -> usize {
    run.calls_to("check-auth")
        .iter()
        .filter(|call| call.contains(&format!("--provider {provider}")))
        .count()
}

#[test]
fn the_active_provider_is_looked_at_from_the_start_and_an_answer_is_announced_once() {
    let run = signed_in_with("claude", Duration::from_millis(40));
    run.events.wait_until("the first answer", |events| {
        events.iter().any(changed("claude"))
    });
    // It goes on looking, and says nothing while the answer is the same.
    assert!(until(WAIT, || asked(&run, "claude") >= 4));
    assert_eq!(run.events.count(changed("claude")), 1);
    assert!(run.log().contains("Claude is signed in"), "{}", run.log());

    // A different answer is announced, once more.
    run.answer_auth(r#"{"authenticated":false,"reason":"no login"}"#);
    run.events.wait_until("the changed answer", |events| {
        events.iter().filter(|e| changed("claude")(e)).count() == 2
    });
    assert!(until(WAIT, || run
        .log()
        .contains("Claude is not signed in")));
    let before = asked(&run, "claude");
    assert!(until(WAIT, || asked(&run, "claude") >= before + 3));
    assert_eq!(run.events.count(changed("claude")), 2);
}

#[test]
fn a_check_that_could_not_run_is_no_answer_and_announces_nothing() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings: Settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_millis(40));
    let scratch_root = setup.scratch.root.clone();
    fs::write(scratch_root.join("auth-fails"), "x").unwrap();
    let run = setup.start();
    assert!(until(WAIT, || asked(&run, "claude") >= 3));
    assert_eq!(run.events.count(changed("claude")), 0);
    let forced = run.core.check_sign_in("claude", SignInCheck::Forced);
    assert!(matches!(forced, Some(Err(_))), "{forced:?}");

    // Once the tool answers, the answer is announced.
    run.fail_auth(false);
    run.events.wait_until("the first answer", |events| {
        events.iter().any(changed("claude"))
    });
}

#[test]
fn a_change_of_provider_or_key_is_looked_at_at_once_and_not_after_a_minute() {
    // The refresh would look again in an hour; only a change can make it look sooner.
    let run = signed_in_with("claude", Duration::from_secs(3600));
    run.events.wait_until("the first answer", |events| {
        events.iter().any(changed("claude"))
    });
    assert_eq!(asked(&run, "claude"), 1);

    edit(&run.core, |settings| {
        settings.provider_id = "codex".to_string()
    })
    .unwrap();
    run.events
        .wait_until("the new provider's answer", |events| {
            events.iter().any(changed("codex"))
        });
    assert_eq!(asked(&run, "codex"), 1);

    // A key that was saved or cleared: what was known of it is gone, and the answer is announced
    // again.
    run.core.key_changed("codex");
    run.events
        .wait_until("the answer after the key's change", |events| {
            events.iter().filter(|e| changed("codex")(e)).count() == 2
        });
    assert_eq!(asked(&run, "codex"), 2);
}

#[test]
fn a_refused_keychain_read_is_not_asked_again_by_the_refresh_until_the_provider_or_key_changes() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "openai_api".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_millis(30));
    // Keys reach the worker only when remote APIs are not blocked; the worker is a stand-in.
    setup.block_remote_api = false;
    setup.secrets.set("openai_api", KEY).unwrap();
    setup.secrets.deny(true);
    let run = setup.start();
    assert!(until(WAIT, || asked(&run, "openai_api") >= 1));
    // The first look was refused, and the refresh settles: no more reads, and no more calls.
    let settled = settle(&run);
    let (reads, calls) = (run.secrets.reads(), asked(&run, "openai_api"));
    assert_eq!(settled, (reads, calls));
    assert!(
        !until(Duration::from_millis(600), || {
            run.secrets.reads() != reads || asked(&run, "openai_api") != calls
        }),
        "the refresh asked again: {} reads, {} calls (were {reads}, {calls})",
        run.secrets.reads(),
        asked(&run, "openai_api")
    );

    // A background check made by hand is skipped; a forced one asks, and is refused again.
    assert!(run
        .core
        .check_sign_in("openai_api", SignInCheck::Background)
        .is_none());
    assert_eq!(run.secrets.reads(), reads);
    assert!(run
        .core
        .check_sign_in("openai_api", SignInCheck::Forced)
        .is_some());
    assert_eq!(run.secrets.reads(), reads + 1);

    // A changed key lets the refresh ask again, and it goes on once the Keychain answers.
    run.secrets.deny(false);
    run.core.key_changed("openai_api");
    assert!(until(WAIT, || run.secrets.reads() >= reads + 2));
    let after = asked(&run, "openai_api");
    assert!(until(WAIT, || asked(&run, "openai_api") >= after + 3));
}

/// Waits until the refresh has asked nothing for a while, and returns the reads and calls then.
fn settle(run: &Running) -> (usize, usize) {
    let end = Instant::now() + WAIT;
    let mut last = (run.secrets.reads(), asked(run, "openai_api"));
    while Instant::now() < end {
        let moved = until(Duration::from_millis(250), || {
            (run.secrets.reads(), asked(run, "openai_api")) != last
        });
        if !moved {
            return last;
        }
        last = (run.secrets.reads(), asked(run, "openai_api"));
    }
    panic!("the refresh never settled: {last:?}");
}

#[test]
fn a_change_of_provider_lets_the_refresh_ask_again_after_a_refused_read() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "openai_api".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.block_remote_api = false;
    setup.secrets.set("openai_api", KEY).unwrap();
    setup.secrets.deny(true);
    let run = setup.start();
    assert!(until(WAIT, || asked(&run, "openai_api") == 1));
    let reads = run.secrets.reads();

    // Away and back: the refusal belonged to the provider as it was.
    edit(&run.core, |settings| {
        settings.provider_id = "claude".to_string()
    })
    .unwrap();
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    edit(&run.core, |settings| {
        settings.provider_id = "openai_api".to_string()
    })
    .unwrap();
    assert!(until(WAIT, || asked(&run, "openai_api") == 2));
    assert!(run.secrets.reads() > reads);
}

#[test]
fn a_check_that_hangs_holds_up_neither_a_save_nor_shutdown() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_millis(40));
    // The stand-in opens a pipe nobody writes to when it is asked about Claude, and waits there
    // with no child of its own. It answers for any other provider.
    let never = Fifo::new(&setup.scratch.root, "never");
    let worker = format!(
        "echo \"$*\" >> \"$here/calls\"\n\
         case \"$1\" in\n  check-auth)\n    case \"$*\" in\n      *claude*) echo $$ > \"$here/check-pid\"; read x < '{}' ;;\n      *) echo '{{\"authenticated\":true}}' ;;\n    esac ;;\nesac",
        never.path().display()
    );
    let run = setup.with_worker(&worker).start();
    assert!(until(WAIT, || pid_in(&run.scratch.root.join("check-pid"))
        .is_some()));
    let pid = pid_in(&run.scratch.root.join("check-pid")).unwrap();

    let begun = Instant::now();
    edit(&run.core, |settings| settings.max_running_jobs = 5).unwrap();
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "a save waited for the check"
    );
    // No second look piles up behind the one that hangs.
    assert!(!until(NOTHING, || run.calls_to("check-auth").len() > 1));

    // Another provider is looked at while the first look hangs: the refresh is not stuck in it.
    edit(&run.core, |settings| {
        settings.provider_id = "codex".to_string()
    })
    .unwrap();
    assert!(
        run.events.wait_for(Duration::from_secs(5), |events| events
            .iter()
            .any(changed("codex"))),
        "the refresh waited for the check that hangs"
    );

    let begun = Instant::now();
    run.core.shutdown();
    assert!(
        begun.elapsed() < Duration::from_secs(4),
        "shutdown waited for the check"
    );
    // The bridge ends what it runs when it is told to, and does not wait for the worker's own
    // deadline (fifteen seconds).
    assert!(
        wait_until_dead(pid, Duration::from_secs(8)),
        "the check's worker still runs"
    );
    assert_eq!(run.core.background_threads(), 0);
}

// --- the provider the active library uses ---------------------------------------------------------

fn overriding(root: &Path, provider: &str) -> ProviderOverride {
    ProviderOverride {
        path: root.to_string_lossy().into_owned(),
        provider_id: provider.to_string(),
        model_id: None,
        extra: Map::new(),
    }
}

/// A Core on `settings_provider` whose libraries `one` (active) and `two` each override it with
/// the provider given, and that looks only when asked. A library given `None` has no override.
fn with_overrides(
    settings_provider: &str,
    one: Option<&str>,
    two: Option<&str>,
) -> (Running, std::path::PathBuf, std::path::PathBuf) {
    with_keychain(settings_provider, one, two, false)
}

/// As [`with_overrides`], with the Keychain refusing every read when `denied`.
fn with_keychain(
    settings_provider: &str,
    one: Option<&str>,
    two: Option<&str>,
    denied: bool,
) -> (Running, std::path::PathBuf, std::path::PathBuf) {
    let (setup, first) = Setup::new().with_library("one", true);
    let (setup, second) = setup.with_library("two", false);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = settings_provider.to_string();
    for (root, provider) in [(&first, one), (&second, two)] {
        if let Some(provider) = provider {
            settings.provider_overrides.push(overriding(root, provider));
        }
    }
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    // Keys reach the worker only when remote APIs are not blocked; the worker is a stand-in.
    setup.block_remote_api = false;
    setup.secrets.set("openai_api", KEY).unwrap();
    setup.secrets.deny(denied);
    (setup.start(), first, second)
}

#[test]
fn the_refresh_looks_at_the_provider_the_active_library_overrides_and_not_the_settings_one() {
    let (run, _first, _second) = with_overrides("codex", Some("claude"), None);
    assert!(until(WAIT, || !run.calls_to("check-auth").is_empty()));
    assert_eq!(asked(&run, "claude"), 1, "{:?}", run.calls());
    assert_eq!(asked(&run, "codex"), 0, "{:?}", run.calls());
    run.events
        .wait_until("the answer of the override", |events| {
            events.iter().any(changed("claude"))
        });
}

#[test]
fn a_library_with_no_override_is_looked_at_with_the_settings_provider() {
    let (run, _first, _second) = with_overrides("codex", None, Some("claude"));
    assert!(until(WAIT, || !run.calls_to("check-auth").is_empty()));
    assert_eq!(asked(&run, "codex"), 1, "{:?}", run.calls());
    assert_eq!(asked(&run, "claude"), 0, "{:?}", run.calls());
}

#[test]
fn a_change_of_the_active_librarys_override_is_looked_at_at_once() {
    let (run, _first, _second) = with_overrides("codex", Some("claude"), None);
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    edit(&run.core, |settings| {
        settings.provider_overrides[0].provider_id = "grok".to_string()
    })
    .unwrap();
    assert!(
        until(WAIT, || asked(&run, "grok") == 1),
        "the new override was not looked at: {:?}",
        run.calls()
    );
    // An override of a library that is not active changes nothing that is looked at.
    let (run, _first, second) = with_overrides("codex", None, None);
    assert!(until(WAIT, || asked(&run, "codex") == 1));
    edit(&run.core, |settings| {
        settings
            .provider_overrides
            .push(overriding(&second, "claude"))
    })
    .unwrap();
    assert!(!until(NOTHING, || run.calls_to("check-auth").len() > 1));
}

#[test]
fn a_change_of_the_active_librarys_override_lets_the_refresh_ask_again_after_a_refused_read() {
    let (run, _first, _second) = with_keychain("codex", Some("openai_api"), None, true);
    assert!(until(WAIT, || asked(&run, "openai_api") >= 1));
    let settled = settle_on(&run, "openai_api");
    run.secrets.deny(false);

    // Away and back: the refusal belonged to the override as it was.
    edit(&run.core, |settings| {
        settings.provider_overrides[0].provider_id = "claude".to_string()
    })
    .unwrap();
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    edit(&run.core, |settings| {
        settings.provider_overrides[0].provider_id = "openai_api".to_string()
    })
    .unwrap();
    assert!(until(WAIT, || asked(&run, "openai_api") > settled.1));
}

#[test]
fn a_change_of_provider_that_an_override_hides_ends_a_refusal_once_a_switch_shows_it() {
    let (run, first, second) = with_keychain("openai_api", None, Some("grok"), true);
    assert!(until(WAIT, || asked(&run, "openai_api") >= 1));
    let settled = settle_on(&run, "openai_api");
    run.secrets.deny(false);

    // Away and back while the second library's override is what the refresh follows.
    switch_to(&run.core, &second).unwrap();
    assert!(until(WAIT, || asked(&run, "grok") >= 1));
    for provider in ["claude", "openai_api"] {
        edit(&run.core, |settings| {
            settings.provider_id = provider.to_string()
        })
        .unwrap();
    }
    switch_to(&run.core, &first).unwrap();
    assert!(
        until(WAIT, || asked(&run, "openai_api") > settled.1),
        "the refusal from before the change still holds: {:?}",
        run.calls()
    );
}

#[test]
fn a_switch_to_a_library_that_uses_another_provider_is_looked_at_at_once() {
    let (run, first, second) = with_overrides("grok", Some("claude"), Some("codex"));
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    switch_to(&run.core, &second).unwrap();
    assert!(
        until(WAIT, || asked(&run, "codex") == 1),
        "the provider of the library switched to was not looked at: {:?}",
        run.calls()
    );
    switch_to(&run.core, &first).unwrap();
    assert!(
        until(WAIT, || asked(&run, "claude") == 2),
        "{:?}",
        run.calls()
    );
    assert_eq!(asked(&run, "grok"), 0, "{:?}", run.calls());
}

#[test]
fn a_switch_between_libraries_does_not_bring_back_a_refused_keychain_read() {
    let (run, first, second) = with_keychain("grok", Some("openai_api"), Some("codex"), true);
    assert!(until(WAIT, || asked(&run, "openai_api") >= 1));
    let (reads, calls) = settle_on(&run, "openai_api");

    // Away to the library that uses `codex`, which is looked at, and back to the refused one.
    switch_to(&run.core, &second).unwrap();
    assert!(until(WAIT, || asked(&run, "codex") == 1));
    switch_to(&run.core, &first).unwrap();
    assert!(
        !until(Duration::from_millis(600), || {
            run.secrets.reads() != reads || asked(&run, "openai_api") != calls
        }),
        "a switch asked the Keychain again: {} reads (were {reads})",
        run.secrets.reads()
    );
}

/// Waits until the refresh has asked nothing about `provider` for a while, and returns the reads
/// and calls then.
fn settle_on(run: &Running, provider: &str) -> (usize, usize) {
    let end = Instant::now() + WAIT;
    let mut last = (run.secrets.reads(), asked(run, provider));
    while Instant::now() < end {
        if !until(Duration::from_millis(250), || {
            (run.secrets.reads(), asked(run, provider)) != last
        }) {
            return last;
        }
        last = (run.secrets.reads(), asked(run, provider));
    }
    panic!("the refresh never settled: {last:?}");
}

// --- a change that comes while a check runs ------------------------------------------------------------

/// A worker whose `check-auth` takes its answer from `auth-answer` when it starts, and, while
/// `hold` exists, waits for `fifo` once before it gives it.
fn holds_one_check(fifo: &Fifo) -> String {
    format!(
        "echo \"$*\" >> \"$here/calls\"\n\
         case \"$1\" in\n  check-auth)\n    \
         if [ -e \"$here/auth-answer\" ]; then ans=$(cat \"$here/auth-answer\"); else ans='{{\"authenticated\":true}}'; fi\n    \
         if [ -e \"$here/hold\" ] && [ ! -e \"$here/held\" ]; then : > \"$here/held\"; read x < '{}'; fi\n    \
         echo \"$ans\" ;;\nesac",
        fifo.path().display()
    )
}

/// A Core on `claude` that looks only when asked, with one check held by the worker.
fn with_a_check_held() -> (Running, Fifo) {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    // The refresh would look again in an hour; only a change can make it look sooner.
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let fifo = Fifo::new(&setup.scratch.root, "release");
    fs::write(setup.scratch.root.join("hold"), "x").unwrap();
    let run = setup.with_worker(&holds_one_check(&fifo)).start();
    (run, fifo)
}

#[test]
fn a_check_overtaken_by_a_change_is_told_to_nobody_and_the_new_state_is_looked_at_when_it_ends() {
    let (run, fifo) = with_a_check_held();
    // The first look begins, and the worker has its answer (signed in) and waits.
    assert!(until(WAIT, || run.scratch.root.join("held").exists()));
    assert_eq!(asked(&run, "claude"), 1);

    // The key is replaced meanwhile, and the tool would now say it is not signed in. The look the
    // change asks for is turned away, as a check of the provider is running.
    run.answer_auth(r#"{"authenticated":false,"reason":"no login"}"#);
    run.core.key_changed("claude");
    assert!(!until(NOTHING, || asked(&run, "claude") > 1));

    // The first check ends with its old answer. Nobody is told of it; the new state is looked at
    // at once and announced.
    fifo.signal(WAIT);
    assert!(
        until(WAIT, || asked(&run, "claude") == 2),
        "the new state was not looked at when the old check ended"
    );
    run.events
        .wait_until("the answer of the new state", |events| {
            events.iter().any(changed("claude"))
        });
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    assert_eq!(run.events.count(changed("claude")), 1);
    let log = run.log();
    assert!(log.contains("Claude is not signed in"), "{log}");
    assert!(
        !log.contains("Claude is signed in"),
        "the old answer was logged: {log}"
    );
}

/// A worker whose first `check-auth` waits on `fifo` and then fails (the tool died), and whose
/// later ones say the provider is not signed in.
fn holds_one_check_that_fails(fifo: &Fifo) -> String {
    format!(
        "echo \"$*\" >> \"$here/calls\"\n\
         case \"$1\" in\n  check-auth)\n    \
         if [ -e \"$here/hold\" ] && [ ! -e \"$here/held\" ]; then : > \"$here/held\"; read x < '{}'; echo 'gone' >&2; exit 3; fi\n    \
         echo '{{\"authenticated\":false,\"reason\":\"no login\"}}' ;;\nesac",
        fifo.path().display()
    )
}

#[test]
fn a_check_that_fails_after_a_change_has_the_new_state_looked_at_when_it_ends() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    // The refresh would look again in an hour; only the end of the check can make it look sooner.
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let fifo = Fifo::new(&setup.scratch.root, "release");
    fs::write(setup.scratch.root.join("hold"), "x").unwrap();
    let run = setup
        .with_worker(&holds_one_check_that_fails(&fifo))
        .start();
    assert!(until(WAIT, || run.scratch.root.join("held").exists()));
    run.core.key_changed("claude");
    assert!(!until(NOTHING, || asked(&run, "claude") > 1));

    // The check ends in an error, which is no answer, and the change is looked at all the same.
    fifo.signal(WAIT);
    assert!(
        until(WAIT, || asked(&run, "claude") == 2),
        "the key change was not looked at when the check that failed ended"
    );
    run.events
        .wait_until("the answer of the new state", |events| {
            events.iter().any(changed("claude"))
        });
    assert_eq!(run.events.count(changed("claude")), 1);
}

#[test]
fn a_check_whose_answer_says_nothing_is_told_to_nobody_after_a_change_and_the_new_state_is_looked_at(
) {
    let (setup, _root) = Setup::new().with_library("bio", true);
    // The held check's answer does not say whether the provider is signed in.
    fs::write(
        setup.scratch.root.join("auth-answer"),
        r#"{"detail":"none"}"#,
    )
    .unwrap();
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let fifo = Fifo::new(&setup.scratch.root, "release");
    fs::write(setup.scratch.root.join("hold"), "x").unwrap();
    let run = setup.with_worker(&holds_one_check(&fifo)).start();
    assert!(until(WAIT, || run.scratch.root.join("held").exists()));

    run.answer_auth(r#"{"authenticated":false,"reason":"no login"}"#);
    run.core.key_changed("claude");
    assert!(!until(NOTHING, || asked(&run, "claude") > 1));
    fifo.signal(WAIT);
    assert!(
        until(WAIT, || asked(&run, "claude") == 2),
        "the new state was not looked at when the old check ended"
    );
    run.events
        .wait_until("the answer of the new state", |events| {
            events.iter().any(changed("claude"))
        });
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    // Only the new state was announced: the old answer, which said nothing, was not.
    assert_eq!(run.events.count(changed("claude")), 1);
}

#[test]
fn a_check_that_fails_with_no_change_in_between_is_not_looked_at_again_at_once() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    fs::write(setup.scratch.root.join("auth-fails"), "x").unwrap();
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let run = setup.start();
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    // Waiting for something that must not happen: a look that would go on for ever.
    assert!(
        !until(NOTHING, || asked(&run, "claude") > 1),
        "a check that failed was looked at again at once"
    );
    // A check somebody waits for that fails does not ask for a look either.
    assert!(matches!(
        run.core.check_sign_in("claude", SignInCheck::Forced),
        Some(Err(_))
    ));
    assert_eq!(asked(&run, "claude"), 2);
    assert!(
        !until(NOTHING, || asked(&run, "claude") > 2),
        "a check that failed was looked at again at once"
    );
}

#[test]
fn a_forced_check_overtaken_by_a_change_still_gets_its_answer_and_the_window_is_not_told() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "claude".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let fifo = Fifo::new(&setup.scratch.root, "release");
    let run = setup.with_worker(&holds_one_check(&fifo)).start();
    // The first look at start is not held, and is announced.
    run.events.wait_until("the first answer", |events| {
        events.iter().any(changed("claude"))
    });
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    fs::write(run.scratch.root.join("hold"), "x").unwrap();

    let forced = std::thread::scope(|scope| {
        let asking = scope.spawn(|| run.core.check_sign_in("claude", SignInCheck::Forced));
        assert!(until(WAIT, || run.scratch.root.join("held").exists()));
        run.answer_auth(r#"{"authenticated":false}"#);
        run.core.key_changed("claude");
        fifo.signal(WAIT);
        asking.join().unwrap()
    });
    // The caller has the answer the check saw, as it asked.
    assert_eq!(
        forced.and_then(Result::ok),
        Some(serde_json::json!({"authenticated": true}))
    );
    // The window is told of the new state, once, and of nothing the old check saw.
    run.events
        .wait_until("the answer of the new state", |events| {
            events.iter().filter(|e| changed("claude")(e)).count() == 2
        });
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    assert_eq!(run.events.count(changed("claude")), 2);
    assert!(
        run.log().contains("Claude is not signed in"),
        "{}",
        run.log()
    );
}

#[test]
fn an_older_check_that_ends_last_does_not_replace_what_a_later_one_said() {
    let (run, fifo) = with_a_check_held();
    assert!(until(WAIT, || run.scratch.root.join("held").exists()));

    // While the first check waits with its answer (signed in), a later one is made and says the
    // provider is not signed in.
    run.answer_auth(r#"{"authenticated":false,"reason":"no login"}"#);
    let later = run.core.check_sign_in("claude", SignInCheck::Forced);
    assert_eq!(
        later.and_then(Result::ok),
        Some(serde_json::json!({"authenticated": false, "reason": "no login"}))
    );
    run.events.wait_until("the later answer", |events| {
        events.iter().any(changed("claude"))
    });

    // The first check ends now, with the older news: nobody is told of it.
    fifo.signal(WAIT);
    assert!(until(WAIT, || run.core.background_threads() <= 1));
    assert_eq!(run.events.count(changed("claude")), 1);
    let log = run.log();
    assert!(log.contains("Claude is not signed in"), "{log}");
    assert!(
        !log.contains("Claude is signed in"),
        "the older answer was logged: {log}"
    );
}
