//! Provider keys: saving, clearing and asking for them, and what the worker is started with.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use arbor_core::secrets::{
    account_for_provider, clear_provider_secret, provider_secret_status, set_provider_secret,
};
use arbor_core::worker_env::{
    worker_env_for_list_providers, worker_env_for_provider_id, worker_env_for_sub_args,
};
use arbor_core::{
    ErrorKind, KeyAccess, Level, LogWriter, MemorySecretStore, SaveSettingsArgs, SecretError,
    SecretStore, Settings, SettingsStore, WorkerEnv,
};

use common::{fixed_clock, Scratch};

const KEY: &str = "sk-test-arbor-not-a-real-key";
const OTHER_KEY: &str = "sk-ant-test-arbor-not-a-real-key";

struct Fixture {
    scratch: Scratch,
    log: Arc<LogWriter>,
    store: MemorySecretStore,
}

impl Fixture {
    fn new() -> Fixture {
        let scratch = Scratch::new();
        let log = LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock());
        Fixture {
            scratch,
            log,
            store: MemorySecretStore::new(),
        }
    }

    /// Both providers have a key.
    fn with_keys() -> Fixture {
        let f = Fixture::new();
        f.store.set("openai_api", KEY).unwrap();
        f.store.set("anthropic_api", OTHER_KEY).unwrap();
        f
    }

    fn keys(&self) -> KeyAccess<'_> {
        KeyAccess {
            store: &self.store,
            log: &self.log,
            block_remote_api: false,
        }
    }

    fn blocked(&self) -> KeyAccess<'_> {
        KeyAccess {
            block_remote_api: true,
            ..self.keys()
        }
    }

    /// Writes `text` to the log and gives back what the file then holds.
    fn logged(&self, text: &str) -> String {
        self.log.log(Level::Error, "test", text);
        common::read(&self.scratch.log_path())
    }
}

fn map(env: &WorkerEnv) -> HashMap<&str, &str> {
    env.pairs()
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

fn names(env: &WorkerEnv) -> Vec<&str> {
    env.pairs().iter().map(|(k, _)| k.as_str()).collect()
}

fn with_urls() -> Settings {
    Settings {
        ollama_base_url: Some(" http://127.0.0.1:11434 ".into()),
        lmstudio_base_url: Some("http://127.0.0.1:1234/v1".into()),
        openai_base_url: Some("https://openai.example/v1".into()),
        anthropic_base_url: Some("https://anthropic.example".into()),
        ..Settings::default()
    }
}

#[test]
fn openai_env_pair_uses_memory_store() {
    let f = Fixture::with_keys();
    let env = worker_env_for_provider_id("openai_api", &f.keys(), &Settings::default());
    assert_eq!(
        env.pairs(),
        [
            ("ARBOR_OPENAI_API_KEY".to_string(), KEY.to_string()),
            ("ARBOR_ALLOW_REMOTE_API".to_string(), "1".to_string()),
        ]
    );
}

#[test]
fn settings_json_never_contains_fake_key() {
    let f = Fixture::new();
    set_provider_secret(&f.store, &f.log, "openai_api", KEY).unwrap();
    let store = SettingsStore::new(&f.scratch.dirs(), Arc::clone(&f.log));
    let loaded = store.current();
    let mut edited = loaded.clone();
    edited.provider_id = "openai_api".into();
    store
        .save(&SaveSettingsArgs { loaded, edited }, |_| {})
        .unwrap();
    let json = common::read(store.path());
    assert!(!json.contains(KEY));
    assert!(!json.contains("api_key"));
}

#[test]
fn provider_secret_status_lifecycle() {
    let f = Fixture::new();
    let status = || provider_secret_status(&f.store, &f.log, "openai_api").unwrap();
    assert_eq!(status(), "missing");
    set_provider_secret(&f.store, &f.log, "openai_api", KEY).unwrap();
    assert_eq!(status(), "ready");
    clear_provider_secret(&f.store, "openai_api").unwrap();
    assert_eq!(status(), "missing");
    clear_provider_secret(&f.store, "openai_api").unwrap();
}

#[test]
fn whitespace_secret_rejected_and_not_stored() {
    let f = Fixture::new();
    let error = set_provider_secret(&f.store, &f.log, "openai_api", "   ").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(error.message, "secret must not be empty");
    assert_eq!(f.store.get("openai_api").unwrap(), None);
}

#[test]
fn only_the_two_api_providers_have_an_account() {
    assert_eq!(account_for_provider("openai_api").unwrap(), "openai_api");
    assert_eq!(
        account_for_provider("anthropic_api").unwrap(),
        "anthropic_api"
    );
    let f = Fixture::new();
    for error in [
        account_for_provider("codex").unwrap_err(),
        set_provider_secret(&f.store, &f.log, "codex", KEY).unwrap_err(),
        clear_provider_secret(&f.store, "codex").unwrap_err(),
        provider_secret_status(&f.store, &f.log, "codex").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.message, "unknown provider for secrets: codex");
    }
}

#[test]
fn a_refused_keychain_is_a_sign_in_error() {
    let f = Fixture::new();
    f.store.deny(true);
    for error in [
        set_provider_secret(&f.store, &f.log, "openai_api", KEY).unwrap_err(),
        clear_provider_secret(&f.store, "openai_api").unwrap_err(),
        provider_secret_status(&f.store, &f.log, "openai_api").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Auth);
        assert_eq!(error.message, "access to the Keychain was denied");
    }
}

/// A store that puts the key everywhere it could leak from: the log, before it returns, and the
/// error.
struct LeakyStore {
    log: Arc<LogWriter>,
    sets: AtomicUsize,
}

impl SecretStore for LeakyStore {
    fn set(&self, _account: &str, secret: &str) -> Result<(), SecretError> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.log
            .log(Level::Error, "store", &format!("got {secret}"));
        Err(SecretError::Other(format!("could not keep {secret}")))
    }

    fn get(&self, _account: &str) -> Result<Option<String>, SecretError> {
        Ok(Some(KEY.to_string()))
    }

    fn delete(&self, _account: &str) -> Result<(), SecretError> {
        Ok(())
    }
}

#[test]
fn a_key_being_saved_is_hidden_from_the_log_and_from_the_error() {
    let f = Fixture::new();
    let store = LeakyStore {
        log: Arc::clone(&f.log),
        sets: AtomicUsize::new(0),
    };
    let error = set_provider_secret(&store, &f.log, "openai_api", KEY).unwrap_err();
    assert_eq!(store.sets.load(Ordering::SeqCst), 1);
    assert_eq!(error.message, "could not keep ***");
    assert!(!format!("{error:?}").contains(KEY));
    let log = f.logged(&format!("after {error}"));
    assert!(log.contains("got ***"), "{log}");
    assert!(!log.contains(KEY));
}

/// A store whose error quotes the key the way a line of JSON or a Python error does.
struct QuotingStore;

impl SecretStore for QuotingStore {
    fn set(&self, _account: &str, secret: &str) -> Result<(), SecretError> {
        let quoted = secret.trim().replace('\n', "\\n").replace('"', "\\\"");
        Err(SecretError::Other(format!("could not keep {quoted}")))
    }

    fn get(&self, _account: &str) -> Result<Option<String>, SecretError> {
        Ok(None)
    }

    fn delete(&self, _account: &str) -> Result<(), SecretError> {
        Ok(())
    }
}

#[test]
fn a_key_is_hidden_from_the_error_of_a_save_whatever_way_the_store_quotes_it() {
    let f = Fixture::new();
    let error = set_provider_secret(
        &QuotingStore,
        &f.log,
        "openai_api",
        "sk-test-upper\nlower\"not-real\n",
    )
    .unwrap_err();
    assert_eq!(error.message, "could not keep ***");
}

#[test]
fn a_key_that_is_read_is_hidden_from_the_log() {
    for read in ["status", "env", "list"] {
        let f = Fixture::with_keys();
        match read {
            "status" => {
                provider_secret_status(&f.store, &f.log, "openai_api").unwrap();
            }
            "env" => {
                worker_env_for_provider_id("openai_api", &f.keys(), &Settings::default());
            }
            _ => {
                worker_env_for_list_providers(&f.keys(), &Settings::default());
            }
        }
        let log = f.logged(&format!("the key is {KEY}"));
        assert!(!log.contains(KEY), "{read}: {log}");
    }
}

#[test]
fn the_debug_output_of_the_worker_env_names_the_variables_and_no_value() {
    let f = Fixture::with_keys();
    let settings = Settings {
        openai_base_url: Some("https://user:password@proxy.example".into()),
        ..Settings::default()
    };
    let env = worker_env_for_provider_id("openai_api", &f.keys(), &settings);
    let shown = format!("{env:?} {env:#?}");
    for value in [KEY, "password", "proxy.example"] {
        assert!(!shown.contains(value), "{shown}");
    }
    for name in names(&env) {
        assert!(shown.contains(name), "{shown}");
    }
}

#[test]
fn openai_api_without_key_sets_no_remote_env() {
    let f = Fixture::new();
    for provider in ["openai_api", "anthropic_api"] {
        let env = worker_env_for_provider_id(provider, &f.keys(), &Settings::default());
        assert!(env.pairs().is_empty(), "{provider}: {env:?}");
    }
    // A blank key, which only another program could have put there, is no key.
    let store = LeakyBlank;
    let keys = KeyAccess {
        store: &store,
        ..f.keys()
    };
    let env = worker_env_for_provider_id("openai_api", &keys, &Settings::default());
    assert!(env.pairs().is_empty(), "{env:?}");
    assert_eq!(
        provider_secret_status(&store, &f.log, "openai_api").unwrap(),
        "missing"
    );
}

struct LeakyBlank;

impl SecretStore for LeakyBlank {
    fn set(&self, _: &str, _: &str) -> Result<(), SecretError> {
        Ok(())
    }

    fn get(&self, _: &str) -> Result<Option<String>, SecretError> {
        Ok(Some("  ".into()))
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Ok(())
    }
}

#[test]
fn grok_and_ollama_never_set_allow_remote_api() {
    let f = Fixture::with_keys();
    for provider in ["grok", "ollama", "lmstudio", "codex", ""] {
        let env = worker_env_for_provider_id(provider, &f.keys(), &with_urls());
        assert!(
            !names(&env)
                .iter()
                .any(|k| k.contains("API_KEY") || k.contains("ALLOW")),
            "provider {provider}: {env:?}"
        );
    }
}

#[test]
fn anthropic_api_with_key_sets_allow_remote_api() {
    let f = Fixture::with_keys();
    let env = worker_env_for_provider_id("anthropic_api", &f.keys(), &Settings::default());
    assert_eq!(
        map(&env),
        HashMap::from([
            ("ARBOR_ANTHROPIC_API_KEY", OTHER_KEY),
            ("ARBOR_ALLOW_REMOTE_API", "1")
        ])
    );
}

#[test]
fn openai_api_base_url_maps_to_worker_env() {
    let f = Fixture::new();
    let env = worker_env_for_provider_id("openai_api", &f.keys(), &with_urls());
    assert_eq!(
        map(&env),
        HashMap::from([("ARBOR_OPENAI_BASE_URL", "https://openai.example/v1")])
    );
}

#[test]
fn anthropic_api_base_url_maps_to_worker_env() {
    let f = Fixture::new();
    let env = worker_env_for_provider_id("anthropic_api", &f.keys(), &with_urls());
    assert_eq!(
        map(&env),
        HashMap::from([("ARBOR_ANTHROPIC_BASE_URL", "https://anthropic.example")])
    );
}

#[test]
fn a_local_provider_gets_its_own_address_trimmed() {
    let f = Fixture::new();
    for (provider, name, url) in [
        ("ollama", "ARBOR_OLLAMA_BASE_URL", "http://127.0.0.1:11434"),
        (
            "lmstudio",
            "ARBOR_LMSTUDIO_BASE_URL",
            "http://127.0.0.1:1234/v1",
        ),
    ] {
        let env = worker_env_for_provider_id(provider, &f.keys(), &with_urls());
        assert_eq!(map(&env), HashMap::from([(name, url)]), "{provider}");
    }
}

#[test]
fn unset_api_base_urls_add_no_worker_env_vars() {
    let f = Fixture::new();
    let blank = Settings {
        openai_base_url: Some("  ".into()),
        ..Settings::default()
    };
    for settings in [Settings::default(), blank] {
        for provider in ["openai_api", "anthropic_api", ""] {
            let env = worker_env_for_provider_id(provider, &f.keys(), &settings);
            assert!(env.pairs().is_empty(), "{provider}: {env:?}");
        }
    }
}

#[test]
fn all_providers_branch_includes_api_base_urls() {
    let f = Fixture::new();
    let env = worker_env_for_provider_id("", &f.keys(), &with_urls());
    assert_eq!(
        names(&env),
        [
            "ARBOR_OLLAMA_BASE_URL",
            "ARBOR_LMSTUDIO_BASE_URL",
            "ARBOR_OPENAI_BASE_URL",
            "ARBOR_ANTHROPIC_BASE_URL"
        ]
    );
}

#[test]
fn listing_providers_gets_both_keys_and_the_local_addresses_and_allows_nothing() {
    let f = Fixture::with_keys();
    let env = worker_env_for_list_providers(&f.keys(), &with_urls());
    assert_eq!(
        map(&env),
        HashMap::from([
            ("ARBOR_OPENAI_API_KEY", KEY),
            ("ARBOR_ANTHROPIC_API_KEY", OTHER_KEY),
            ("ARBOR_OLLAMA_BASE_URL", "http://127.0.0.1:11434"),
            ("ARBOR_LMSTUDIO_BASE_URL", "http://127.0.0.1:1234/v1"),
        ])
    );
}

#[test]
fn the_command_says_which_provider_the_variables_are_for() {
    let f = Fixture::with_keys();
    let env = |args: &[&str]| {
        let env = worker_env_for_sub_args(args, &f.keys(), &with_urls());
        names(&env).join(" ")
    };
    assert_eq!(
        env(&["check-auth", "--provider", "openai_api"]),
        "ARBOR_OPENAI_API_KEY ARBOR_OPENAI_BASE_URL ARBOR_ALLOW_REMOTE_API"
    );
    assert_eq!(
        env(&["list-providers", "--provider", "openai_api"]),
        "ARBOR_OPENAI_API_KEY ARBOR_ANTHROPIC_API_KEY ARBOR_OLLAMA_BASE_URL \
         ARBOR_LMSTUDIO_BASE_URL"
    );
    let no_provider = "ARBOR_OLLAMA_BASE_URL ARBOR_LMSTUDIO_BASE_URL ARBOR_OPENAI_BASE_URL \
                       ARBOR_ANTHROPIC_BASE_URL";
    assert_eq!(env(&["usage"]), no_provider);
    assert_eq!(env(&["chat", "--provider"]), no_provider);
}

/// Counts every read, to show that a blocked run doesn't even ask for a key.
struct CountingStore(AtomicUsize);

impl SecretStore for CountingStore {
    fn set(&self, _: &str, _: &str) -> Result<(), SecretError> {
        Ok(())
    }

    fn get(&self, _: &str) -> Result<Option<String>, SecretError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some(KEY.to_string()))
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Ok(())
    }
}

#[test]
fn with_remote_apis_blocked_no_key_is_read_or_passed() {
    let f = Fixture::new();
    let store = CountingStore(AtomicUsize::new(0));
    let keys = KeyAccess {
        store: &store,
        ..f.blocked()
    };
    let mut envs = vec![worker_env_for_list_providers(&keys, &with_urls())];
    for provider in [
        "openai_api",
        "anthropic_api",
        "ollama",
        "lmstudio",
        "codex",
        "",
    ] {
        envs.push(worker_env_for_provider_id(provider, &keys, &with_urls()));
    }
    envs.push(worker_env_for_sub_args(
        &["update", "--provider", "openai_api"],
        &keys,
        &with_urls(),
    ));
    for env in &envs {
        assert!(
            !names(env)
                .iter()
                .any(|k| k.contains("API_KEY") || k.contains("ALLOW")),
            "{env:?}"
        );
    }
    assert_eq!(store.0.load(Ordering::SeqCst), 0, "no key was read");
    assert!(
        names(&envs[1]).contains(&"ARBOR_OPENAI_BASE_URL"),
        "addresses still pass"
    );
}

/// A Keychain that fails some other way than a refused prompt.
struct LockedStore;

impl SecretStore for LockedStore {
    fn set(&self, _: &str, _: &str) -> Result<(), SecretError> {
        Err(SecretError::Other("keychain locked".into()))
    }

    fn get(&self, _: &str) -> Result<Option<String>, SecretError> {
        Err(SecretError::Other("keychain locked".into()))
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(SecretError::Other("keychain locked".into()))
    }
}

#[test]
fn a_keychain_failure_that_is_no_refusal_is_not_reported_as_one() {
    let f = Fixture::new();
    let store = LockedStore;
    let keys = KeyAccess {
        store: &store,
        ..f.keys()
    };
    for env in [
        worker_env_for_provider_id("openai_api", &keys, &with_urls()),
        worker_env_for_provider_id("anthropic_api", &keys, &with_urls()),
        worker_env_for_list_providers(&keys, &with_urls()),
    ] {
        assert!(env.denied().is_empty(), "{env:?}");
        assert!(
            !names(&env)
                .iter()
                .any(|k| k.contains("API_KEY") || k.contains("ALLOW")),
            "{env:?}"
        );
    }
}

#[test]
fn a_refused_read_is_reported_beside_the_variables() {
    let f = Fixture::with_keys();
    f.store.deny(true);
    let env = worker_env_for_provider_id("openai_api", &f.keys(), &with_urls());
    assert_eq!(env.denied(), ["openai_api"]);
    assert_eq!(names(&env), ["ARBOR_OPENAI_BASE_URL"]);
    let env = worker_env_for_list_providers(&f.keys(), &Settings::default());
    assert_eq!(env.denied(), ["openai_api", "anthropic_api"]);
    f.store.deny(false);
    let env = worker_env_for_provider_id("openai_api", &f.keys(), &with_urls());
    assert!(env.denied().is_empty());
}
