//! The settings group of `arbor_core::api`, through a started Core with its own settings folder
//! and a key store in memory: the settings file the Tauri app shares, and the API keys.
//!
//! A key is a made-up text. Every place it could leak into (an error, the log, `Debug`, an event)
//! is searched for it.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::time::Duration;

use arbor_core::api::settings::*;
use arbor_core::events::CoreEvent;
use arbor_core::{ApiError, ErrorKind, SaveSettingsArgs, SecretStore, Settings};
use common::api_values::UP_X;
use common::library_in;
use core_support::{list, until, Running, Setup, WAIT};

const KEY: &str = "sk-test-arbor-not-a-real-key";

fn start() -> Running {
    Setup::new().start()
}

fn load(run: &Running) -> Settings {
    get_settings(&run.core).unwrap()
}

fn save(run: &Running, loaded: Settings, edited: Settings) -> Result<(), ApiError> {
    save_settings(&run.core, SaveSettingsArgs { loaded, edited })
}

// --- get_settings and save_settings ------------------------------------------------------------

#[test]
fn a_mac_with_no_settings_file_gets_the_defaults_and_the_call_writes_nothing() {
    let run = start();
    assert_eq!(load(&run), Settings::default());
    assert!(!run.scratch.dirs().config().join("settings.json").exists());
}

#[test]
fn what_a_screen_edits_is_saved_and_what_it_did_not_touch_stays_as_the_file_has_it() {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings
        .extra
        .insert("a_future_key".into(), serde_json::json!({"n": 1}));
    let run = setup.with_settings(settings).start();

    let loaded = load(&run);
    let mut edited = loaded.clone();
    edited.model_id = Some("m-1".into());
    // Someone else changes the file between the screen's load and its save.
    let other = run.scratch.dirs().config().join("settings.json");
    let mut on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&other).unwrap()).unwrap();
    on_disk["ollama_base_url"] = "http://localhost:11434".into();
    fs::write(&other, on_disk.to_string()).unwrap();

    save(&run, loaded, edited).unwrap();
    let now = load(&run);
    assert_eq!(now.model_id.as_deref(), Some("m-1"));
    assert_eq!(
        now.ollama_base_url.as_deref(),
        Some("http://localhost:11434")
    );
    assert_eq!(now.extra["a_future_key"], serde_json::json!({"n": 1}));
    let text = fs::read_to_string(&other).unwrap();
    assert!(text.contains("a_future_key"), "{text}");
}

// --- the keys ----------------------------------------------------------------------------------

fn set(run: &Running, provider: &str, secret: &str) -> Result<(), ApiError> {
    set_provider_secret(
        &run.core,
        SetProviderSecretArgs {
            provider_id: provider.into(),
            secret: secret.into(),
        },
    )
}

fn clear(run: &Running, provider: &str) -> Result<(), ApiError> {
    clear_provider_secret(
        &run.core,
        ClearProviderSecretArgs {
            provider_id: provider.into(),
        },
    )
}

fn status(run: &Running, provider: &str) -> Result<String, ApiError> {
    provider_secret_status(
        &run.core,
        ProviderSecretStatusArgs {
            provider_id: provider.into(),
        },
    )
}

#[test]
fn a_key_is_kept_reported_ready_and_cleared() {
    let run = start();
    assert_eq!(status(&run, "openai_api").unwrap(), "missing");
    set(&run, "openai_api", KEY).unwrap();
    assert_eq!(run.secrets.get("openai_api").unwrap().as_deref(), Some(KEY));
    assert_eq!(status(&run, "openai_api").unwrap(), "ready");
    assert_eq!(status(&run, "anthropic_api").unwrap(), "missing");
    clear(&run, "openai_api").unwrap();
    assert_eq!(status(&run, "openai_api").unwrap(), "missing");
    assert_eq!(run.secrets.get("openai_api").unwrap(), None);
    // Clearing what is not there is no error.
    clear(&run, "openai_api").unwrap();
}

#[test]
fn a_key_of_only_white_space_is_refused_as_empty_and_nothing_is_kept() {
    let run = start();
    for secret in ["", " ", "   ", "\t", "\n", " \t\r\n ", "\u{a0}", "\u{2003}"] {
        let error = set(&run, "openai_api", secret).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{secret:?}");
        assert_eq!(error.message, "secret must not be empty", "{secret:?}");
    }
    assert_eq!(run.secrets.get("openai_api").unwrap(), None);
    assert_eq!(status(&run, "openai_api").unwrap(), "missing");
}

#[test]
fn a_provider_that_keeps_no_key_is_invalid_for_every_key_function() {
    let run = start();
    for provider in [
        "",
        "codex",
        "claude",
        "fake",
        "OPENAI_API",
        "openai_api ",
        UP_X,
        "a\0b",
    ] {
        for error in [
            set(&run, provider, KEY).unwrap_err(),
            clear(&run, provider).unwrap_err(),
            status(&run, provider).unwrap_err(),
        ] {
            assert_eq!(error.kind, ErrorKind::Invalid, "{provider:?}");
            assert!(!error.message.contains(KEY), "{provider:?}: {error}");
        }
    }
}

#[test]
fn a_store_that_refuses_gives_auth_and_never_says_the_key() {
    let run = start();
    run.secrets.deny(true);
    let secret = format!("  {KEY}  ");
    for error in [
        set(&run, "openai_api", &secret).unwrap_err(),
        clear(&run, "openai_api").unwrap_err(),
        status(&run, "openai_api").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(!format!("{error:?} {error}").contains(KEY));
    }
}

#[test]
fn debug_of_the_arguments_hides_the_key() {
    let args = SetProviderSecretArgs {
        provider_id: "openai_api".into(),
        secret: KEY.into(),
    };
    let shown = format!("{args:?} {args:#?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("openai_api"));
}

#[test]
fn no_key_reaches_the_log_or_an_event() {
    // A Core whose active provider is the one the key is for, so that saving the key makes it look
    // at the sign-in again: the look is what could carry the key to the log or to an event.
    let run = looking_at_openai();
    let answers = |events: &[CoreEvent]| {
        events
            .iter()
            .filter(
                |e| matches!(e, CoreEvent::AuthChanged { provider } if provider == "openai_api"),
            )
            .count()
    };
    run.events
        .wait_until("the first answer", |events| answers(events) >= 1);
    set(&run, "openai_api", KEY).unwrap();
    status(&run, "openai_api").unwrap();
    let _ = set(&run, "openai_api", "  ");
    run.secrets.deny(true);
    let _ = set(&run, "anthropic_api", KEY);
    // The look the saved key started has been answered and told: only then is the log read.
    run.events
        .wait_until("the look the key started", |events| answers(events) >= 2);
    assert!(!run.log().contains(KEY), "{}", run.log());
    assert!(!format!("{:?}", run.events.all()).contains(KEY));
}

fn auth_asked(run: &Running, provider: &str) -> usize {
    run.calls_to("check-auth")
        .iter()
        .filter(|call| call.contains(&format!("--provider {provider}")))
        .count()
}

/// A Core that looks at `openai_api` once at the start and then only when told.
fn looking_at_openai() -> Running {
    let (setup, _root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "openai_api".into();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.block_remote_api = false;
    setup.start()
}

#[test]
fn saving_and_clearing_a_key_each_have_core_look_at_the_provider_again_and_a_refusal_does_not() {
    let run = looking_at_openai();
    assert!(until(WAIT, || auth_asked(&run, "openai_api") == 1));
    run.events.wait_until("the first answer", |events| {
        events
            .iter()
            .any(|e| matches!(e, CoreEvent::AuthChanged { provider } if provider == "openai_api"))
    });

    // A key that is refused changes nothing, so nothing is looked at.
    assert!(set(&run, "openai_api", "  ").is_err());
    assert!(!until(core_support::NOTHING, || auth_asked(
        &run,
        "openai_api"
    ) > 1));

    set(&run, "openai_api", KEY).unwrap();
    assert!(
        until(WAIT, || auth_asked(&run, "openai_api") == 2),
        "{:?}",
        run.calls()
    );

    clear(&run, "openai_api").unwrap();
    assert!(
        until(WAIT, || auth_asked(&run, "openai_api") == 3),
        "{:?}",
        run.calls()
    );
}

#[test]
fn the_libraries_a_screen_lists_are_kept_and_the_one_it_makes_active_is_the_active_one() {
    let run = start();
    let root = library_in(&run.scratch, "lib");
    let loaded = load(&run);
    let mut edited = loaded.clone();
    list(&mut edited, &root, true);
    save(&run, loaded, edited).unwrap();
    let now = load(&run);
    let kept = root.to_string_lossy().into_owned();
    assert_eq!(now.active_root.as_deref(), Some(kept.as_str()));
    assert_eq!(now.knowledge_roots.len(), 1);
}
