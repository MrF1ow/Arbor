//! The providers group of `arbor_core::api`, through a started Core whose worker is a stand-in
//! script: who is signed in, what a plan has left, which models and providers there are, and what
//! this machine has asked of each provider.
//!
//! No provider's real program is started: the worker is the script, and it logs each call.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::time::{Duration, Instant};

use api_support::{put, text};
use arbor_core::api::providers::*;
use arbor_core::{ApiError, ErrorKind};
use common::api_values::{HOME, UP_LIB, UP_X};
use common::library_in;
use core_support::{Running, Setup};

const SIGNED_IN: &str =
    r#"{"authenticated":true,"reason":"","docs_url":"https://docs.example/codex"}"#;
const USAGE: &str = r#"{"checked_at":"2026-12-23T10:00:00Z","windows":[{"id":"s","kind":"session","label":"5 h","used_percent":12.5,"resets_at":"2026-12-23T15:00:00Z","window_minutes":300},{"id":"w","kind":"weekly","label":"Week","used_percent":3}],"future":1}"#;
const MODELS: &str =
    r#"{"models":[{"id":"m1","label":"Model one"},{"id":"m2","label":"Two","extra":0}]}"#;
const PROVIDERS: &str = r#"[{"id":"codex","label":"Codex","available":true,"reason":"","docs_url":"https://d/c","models":[{"id":"m1","label":"One"}]},{"id":"fake","label":"Fake","available":false,"reason":"no","docs_url":"","models":[]}]"#;

/// A worker that logs each call and answers every command the group asks.
fn worker(auth: &str, usage: &str, models: &str, providers: &str) -> Running {
    Setup::new()
        .with_worker(&format!(
            r#"echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{auth}' ;;
  usage) cat > "$here/usage-stdin"; echo '{usage}' ;;
  list-models) echo '{models}' ;;
  list-providers) echo '{providers}' ;;
esac"#
        ))
        .start()
}

fn standard() -> Running {
    worker(SIGNED_IN, USAGE, MODELS, PROVIDERS)
}

fn auth(
    run: &Running,
    provider: Option<&str>,
    force: Option<bool>,
) -> Result<AuthStatus, ApiError> {
    check_auth(
        &run.core,
        CheckAuthArgs {
            provider: provider.map(str::to_string),
            force,
        },
    )
}

// --- check_auth --------------------------------------------------------------------------------

#[test]
fn check_auth_gives_the_workers_answer_typed_and_asks_it_about_the_provider() {
    let run = standard();
    let status = auth(&run, Some("claude"), None).unwrap();
    assert!(status.authenticated);
    assert_eq!(status.docs_url, "https://docs.example/codex");
    assert!(run
        .calls_to("check-auth")
        .iter()
        .any(|call| call.contains("--provider claude")));
}

#[test]
fn check_auth_with_no_provider_or_an_empty_one_asks_about_codex_and_one_with_spaces_is_trimmed() {
    for provider in [
        None,
        Some(""),
        Some("   "),
        Some(" codex "),
        Some("codex\n"),
    ] {
        let run = standard();
        auth(&run, provider, Some(true)).unwrap();
        let calls = run.calls_to("check-auth");
        assert!(
            calls.iter().any(|call| call.contains("--provider codex")),
            "{provider:?}: {calls:?}"
        );
        assert!(calls.iter().all(|call| !call.contains("--provider  ")));
    }
}

#[test]
fn an_unknown_provider_is_invalid_for_every_function_that_takes_one_and_asks_the_worker_nothing() {
    let run = standard();
    for provider in [
        "Codex",
        "gpt",
        UP_X,
        "codex --root /",
        "a\0b",
        "claude code",
    ] {
        for error in [
            auth(&run, Some(provider), None).unwrap_err(),
            read_provider_usage(
                &run.core,
                ReadProviderUsageArgs {
                    provider: provider.into(),
                    force: None,
                },
            )
            .unwrap_err(),
            list_models(
                &run.core,
                ListModelsArgs {
                    root: None,
                    provider: Some(provider.into()),
                },
            )
            .unwrap_err(),
        ] {
            assert_eq!(error.kind, ErrorKind::Invalid, "{provider:?}");
            assert!(error.message.starts_with("Unknown provider: "), "{error}");
        }
    }
    assert!(run
        .calls_to("check-auth")
        .iter()
        .all(|c| !c.contains("gpt")));
    assert!(run.calls_to("usage").is_empty());
    assert!(run.calls_to("list-models").is_empty());
}

#[test]
fn check_auth_keeps_an_answer_for_a_while_and_a_forced_check_is_a_fresh_one() {
    let run = standard();
    auth(&run, Some("grok"), None).unwrap();
    let asked = |run: &Running| {
        run.calls_to("check-auth")
            .iter()
            .filter(|call| call.contains("--provider grok"))
            .count()
    };
    let first = asked(&run);
    auth(&run, Some("grok"), None).unwrap();
    auth(&run, Some("grok"), Some(false)).unwrap();
    assert_eq!(asked(&run), first, "an answer under a minute old is kept");
    auth(&run, Some("grok"), Some(true)).unwrap();
    assert_eq!(asked(&run), first + 1);
}

#[test]
fn check_auth_fails_as_invalid_worker_json_when_a_field_the_worker_always_prints_is_missing() {
    for answer in [
        r#"{}"#,
        r#"{"authenticated":true}"#,
        r#"{"authenticated":true,"reason":""}"#,
        r#"{"authenticated":"yes","reason":"","docs_url":""}"#,
        r#"{"authenticated":true,"reason":3,"docs_url":""}"#,
    ] {
        let run = worker(answer, USAGE, MODELS, PROVIDERS);
        let error = auth(&run, Some("claude"), Some(true)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{answer}: {error}"
        );
    }
}

// --- read_provider_usage -----------------------------------------------------------------------

fn usage(run: &Running, provider: &str, force: Option<bool>) -> Result<UsageLimits, ApiError> {
    read_provider_usage(
        &run.core,
        ReadProviderUsageArgs {
            provider: provider.into(),
            force,
        },
    )
}

#[test]
fn usage_gives_the_windows_typed_and_hands_the_worker_the_provider_on_its_input() {
    let run = standard();
    let limits = usage(&run, "codex", None).unwrap();
    assert_eq!(limits.checked_at, "2026-12-23T10:00:00Z");
    assert_eq!(limits.windows.len(), 2);
    assert_eq!(limits.windows[0].kind, "session");
    assert_eq!(limits.windows[0].used_percent, 12.5);
    assert_eq!(limits.windows[0].window_minutes, Some(300));
    assert_eq!(limits.windows[1].resets_at, None);
    assert_eq!(limits.unavailable, None);
    let stdin = fs::read_to_string(run.scratch.root.join("usage-stdin")).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdin).unwrap(),
        serde_json::json!({"provider": "codex"})
    );
}

#[test]
fn usage_that_a_provider_does_not_report_says_why() {
    let run = worker(
        SIGNED_IN,
        r#"{"checked_at":"t","windows":[],"unavailable":{"reason":"unsupported"}}"#,
        MODELS,
        PROVIDERS,
    );
    let limits = usage(&run, "ollama", None).unwrap();
    assert!(limits.windows.is_empty());
    let why = limits.unavailable.unwrap();
    assert_eq!((why.reason.as_str(), why.message), ("unsupported", None));
}

#[test]
fn usage_is_kept_a_while_and_force_asks_again() {
    let run = standard();
    usage(&run, "codex", None).unwrap();
    usage(&run, "codex", None).unwrap();
    assert_eq!(run.calls_to("usage").len(), 1);
    usage(&run, "codex", Some(true)).unwrap();
    assert_eq!(run.calls_to("usage").len(), 2);
    // Each provider has its own answer.
    usage(&run, "claude", None).unwrap();
    assert_eq!(run.calls_to("usage").len(), 3);
}

#[test]
fn usage_fails_as_invalid_worker_json_when_a_field_the_worker_always_prints_is_missing_and_keeps_nothing(
) {
    for answer in [
        r#"{}"#,
        r#"{"checked_at":"t"}"#,
        r#"{"windows":[]}"#,
        r#"{"checked_at":"t","windows":[{"id":"s","kind":"session","label":"x"}]}"#,
        r#"{"checked_at":"t","windows":"none"}"#,
    ] {
        let run = worker(SIGNED_IN, answer, MODELS, PROVIDERS);
        let error = usage(&run, "codex", None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{answer}: {error}"
        );
        // The bad answer was not kept: asking again asks the worker again.
        let _ = usage(&run, "codex", None);
        assert_eq!(run.calls_to("usage").len(), 2, "{answer}");
    }
}

// --- list_models and list_providers ------------------------------------------------------------

fn models(
    run: &Running,
    root: Option<&str>,
    provider: Option<&str>,
) -> Result<ModelList, ApiError> {
    list_models(
        &run.core,
        ListModelsArgs {
            root: root.map(str::to_string),
            provider: provider.map(str::to_string),
        },
    )
}

#[test]
fn list_models_gives_the_models_and_passes_on_the_provider_and_the_library_it_was_given() {
    let run = standard();
    let root = library_in(&run.scratch, "lib");
    let list = models(&run, Some(&text(&root)), Some(" claude ")).unwrap();
    assert_eq!(list.models.len(), 2);
    assert_eq!(
        list.models[0],
        Model {
            id: "m1".into(),
            label: "Model one".into()
        }
    );
    assert_eq!(
        run.calls_to("list-models"),
        [format!(
            "list-models --root {} --provider claude",
            root.display()
        )]
    );
    models(&run, None, None).unwrap();
    assert_eq!(run.calls_to("list-models")[1], "list-models");
}

#[test]
fn list_models_with_a_library_that_is_not_there_is_not_found_and_asks_the_worker_nothing() {
    let run = standard();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error = models(&run, Some(&text(&missing)), None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(
        models(&run, Some("lib"), None).unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert!(run.calls_to("list-models").is_empty());
}

#[test]
fn list_providers_keeps_the_workers_order_and_fails_on_a_missing_field() {
    let run = standard();
    let list = list_providers(&run.core, ListProvidersArgs { root: None }).unwrap();
    let ids: Vec<_> = list.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["codex", "fake"]);
    assert!(list[0].available && !list[1].available);
    assert_eq!(list[0].models[0].id, "m1");
    assert_eq!(run.calls_to("list-providers"), ["list-providers"]);

    for answer in [
        r#"[{"id":"codex"}]"#,
        r#"{"providers":[]}"#,
        r#"[{"id":"x","label":"x","available":"yes","reason":"","docs_url":"","models":[]}]"#,
    ] {
        let run = worker(SIGNED_IN, USAGE, MODELS, answer);
        let error = list_providers(&run.core, ListProvidersArgs { root: None }).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(error.message.starts_with("invalid worker json: "));
    }
    let run = worker(SIGNED_IN, USAGE, r#"{"models":[{"id":"m"}]}"#, PROVIDERS);
    assert_eq!(models(&run, None, None).unwrap_err().kind, ErrorKind::Io);
}

// --- usage_summary -----------------------------------------------------------------------------

fn summary(
    run: &Running,
    root: &str,
    days: Option<u32>,
) -> Result<Vec<ProviderUsageSummary>, ApiError> {
    usage_summary(
        &run.core,
        UsageSummaryArgs {
            root: root.into(),
            days,
        },
    )
}

/// The Core's clock is fixed at 2026-12-23T10:11:12Z.
fn calls_log(run: &Running) -> std::path::PathBuf {
    let root = run.library("lib");
    let line = |ts: &str, provider: &str| {
        serde_json::json!({"ts": ts, "provider": provider, "input_tokens": 10, "output_tokens": 2})
            .to_string()
    };
    put(
        &root,
        ".arbor/users/arbor@localhost/local/provider_calls.jsonl",
        &[
            line("2026-12-23T09:00:00Z", "claude"),
            line("2026-12-22T09:00:00Z", "claude"),
            line("2026-12-10T09:00:00Z", "claude"),
            line("2026-12-20T09:00:00Z", "grok"),
            line("2027-01-01T00:00:00Z", "grok"),
        ]
        .join("\n"),
    );
    root
}

#[test]
fn usage_summary_adds_up_the_last_seven_days_by_the_clock_core_has_and_a_number_of_days_changes_it()
{
    let run = standard();
    let root = calls_log(&run);
    let week = summary(&run, &text(&root), None).unwrap();
    let seen: Vec<_> = week
        .iter()
        .map(|s| (s.provider.as_str(), s.requests))
        .collect();
    assert_eq!(seen, [("claude", 2), ("grok", 1)]);
    assert_eq!(week[0].input_tokens, 20);
    let day = summary(&run, &text(&root), Some(1)).unwrap();
    assert_eq!(day.len(), 1);
    assert_eq!(day[0].requests, 1);
    let month = summary(&run, &text(&root), Some(30)).unwrap();
    assert_eq!(month[0].requests, 3);
    assert!(summary(&run, &text(&root), Some(0)).unwrap().is_empty());
    // A number as large as a number can be is a window that reaches back past every call.
    assert_eq!(
        summary(&run, &text(&root), Some(u32::MAX)).unwrap()[0].requests,
        3
    );
}

#[test]
fn usage_summary_of_a_library_with_no_record_or_none_at_all_is_an_empty_list() {
    let run = standard();
    let root = run.library("lib");
    assert!(summary(&run, &text(&root), None).unwrap().is_empty());
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    assert!(summary(&run, &text(&missing), None).unwrap().is_empty());
    assert!(!missing.exists());
}

#[test]
fn usage_summary_wants_an_absolute_library_path() {
    let run = standard();
    for root in ["", "lib", "./lib", UP_LIB, HOME, "a\0b"] {
        let error = summary(&run, root, None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{root:?}");
        assert!(
            error
                .message
                .starts_with("The library path must be absolute"),
            "{error}"
        );
    }
}

// --- while Arbor quits -------------------------------------------------------------------------

/// A Core in the middle of a quit, whose long grace keeps the fleet open: only the api's own look
/// at the quit can then stop a worker from being asked.
fn quitting_with(kept: bool) -> Running {
    let mut setup = Setup::new().with_worker(&format!(
        r#"echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{SIGNED_IN}' ;;
  usage) cat > /dev/null; echo '{USAGE}' ;;
  list-providers) echo '{PROVIDERS}' ;;
esac"#
    ));
    setup.quit_grace = Some(Duration::from_secs(3600));
    let run = setup.start();
    if kept {
        auth(&run, Some("claude"), None).unwrap();
        usage(&run, "claude", None).unwrap();
    }
    run.core.begin_quit();
    run
}

#[test]
fn while_arbor_quits_a_forced_check_or_usage_is_the_kept_answer_if_there_is_one_else_busy_and_asks_the_worker_nothing(
) {
    for kept in [false, true] {
        let run = quitting_with(kept);
        let asked = |run: &Running| {
            (
                run.calls_to("check-auth")
                    .iter()
                    .filter(|call| call.contains("--provider claude"))
                    .count(),
                run.calls_to("usage").len(),
            )
        };
        let before = asked(&run);
        for force in [Some(true), Some(false), None] {
            let signed_in = auth(&run, Some("claude"), force);
            let limits = usage(&run, "claude", force);
            if kept {
                let status = signed_in.unwrap_or_else(|e| panic!("kept, {force:?}: {e:?}"));
                assert!(status.authenticated, "kept, {force:?}");
                assert_eq!(
                    limits
                        .unwrap_or_else(|e| panic!("kept, {force:?}: {e:?}"))
                        .checked_at,
                    "2026-12-23T10:00:00Z",
                    "kept, {force:?}"
                );
            } else {
                for error in [signed_in.unwrap_err(), limits.unwrap_err()] {
                    assert_eq!(error.kind, ErrorKind::Busy, "{force:?}");
                    assert_eq!(error.message, "Arbor is quitting.", "{force:?}");
                }
            }
        }
        assert_eq!(asked(&run), before, "kept: {kept}: the worker was asked");
    }
}

#[test]
fn list_providers_once_the_children_are_ended_is_a_plain_busy_that_starts_nothing_and_waits_for_nothing(
) {
    let run = standard();
    run.core.begin_quit();
    assert!(run.core.fleet().close(Duration::from_secs(5)));
    let asked = run.calls_to("list-providers").len();
    // A child of Core's own, its first look at the sign-in, may be killed by the close and not yet
    // waited for by its thread: it is still entered (see `process_fleet.rs`). It is not this call's.
    let entered_before = run.core.fleet().counts().0;
    let started = Instant::now();
    let error = list_providers(&run.core, ListProvidersArgs { root: None }).unwrap_err();
    let took = started.elapsed();
    // Busy, and either of the two texts for it: the fleet that refuses a child ("Arbor is quitting."),
    // or the bridge that has already been told to end ("worker pool shut down"), whichever the
    // quit's own thread has reached when the call looks.
    assert_eq!(error.kind, ErrorKind::Busy);
    assert!(
        ["Arbor is quitting.", "worker pool shut down"].contains(&error.message.as_str()),
        "{error:?}"
    );
    assert!(took < Duration::from_secs(2), "it took {took:?}");
    assert_eq!(
        run.calls_to("list-providers").len(),
        asked,
        "a worker was started"
    );
    assert!(
        run.core.fleet().counts().0 <= entered_before,
        "the call entered a child"
    );
    // The child that was there before the call goes when its thread has waited for it.
    assert!(
        core_support::until(core_support::WAIT, || run.core.fleet().counts().0 == 0),
        "a child is still entered"
    );
}

#[test]
fn the_models_and_providers_of_a_library_whose_models_file_leaves_it_are_refused_unasked() {
    let run = standard();
    let root = api_support::library(&run, "lib");
    let outside = api_support::outside(&run);
    api_support::link(&root, ".arbor/models.json", &outside.join("secret.json"));
    let root = Some(api_support::text(&root));
    let models = ListModelsArgs {
        root: root.clone(),
        provider: None,
    };
    for error in [
        list_models(&run.core, models).unwrap_err(),
        list_providers(&run.core, ListProvidersArgs { root }).unwrap_err(),
    ] {
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path")
        );
    }
    assert!(run.calls_to("list-models").is_empty());
    assert!(run.calls_to("list-providers").is_empty());
}

#[test]
fn every_provider_the_app_runs_is_a_provider_id() {
    let run = standard();
    for provider in [
        "codex",
        "claude",
        "grok",
        "ollama",
        "lmstudio",
        "openai_api",
        "anthropic_api",
        "fake",
    ] {
        let args = ListModelsArgs {
            root: None,
            provider: Some(provider.into()),
        };
        list_models(&run.core, args).unwrap_or_else(|e| panic!("{provider}: {e}"));
    }
}
