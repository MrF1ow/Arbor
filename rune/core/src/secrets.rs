//! Where API keys are kept. Core only sees the trait; the app brings the Keychain behind it.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::error::ApiError;
use crate::log::LogWriter;
use crate::redact::{key_forms, redact};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// The user refused the Keychain prompt.
    Denied,
    Other(String),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::Denied => f.write_str("access to the Keychain was denied"),
            SecretError::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SecretError {}

pub trait SecretStore: Send + Sync {
    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError>;
    fn get(&self, account: &str) -> Result<Option<String>, SecretError>;
    fn delete(&self, account: &str) -> Result<(), SecretError>;
}

/// Only these two accounts exist; every store refuses any other.
pub fn validate_account(account: &str) -> Result<(), SecretError> {
    match account {
        "openai_api" | "anthropic_api" => Ok(()),
        _ => Err(SecretError::Other("invalid secret account".to_string())),
    }
}

pub fn validate_secret(secret: &str) -> Result<(), SecretError> {
    if secret.trim().is_empty() {
        Err(SecretError::Other("secret must not be empty".to_string()))
    } else {
        Ok(())
    }
}

/// The account that holds the key of `provider_id`.
pub fn account_for_provider(provider_id: &str) -> Result<&'static str, ApiError> {
    match provider_id {
        "openai_api" => Ok("openai_api"),
        "anthropic_api" => Ok("anthropic_api"),
        _ => Err(ApiError::invalid(format!(
            "unknown provider for secrets: {provider_id}"
        ))),
    }
}

/// Keeps `secret` as the key of `provider_id`. The key is hidden from the log before the store
/// sees it, and from the error if the store fails.
pub fn set_provider_secret(
    store: &dyn SecretStore,
    log: &LogWriter,
    provider_id: &str,
    secret: &str,
) -> Result<(), ApiError> {
    let account = account_for_provider(provider_id)?;
    validate_secret(secret).map_err(|e| ApiError::invalid(e.to_string()))?;
    log.register_secret(secret);
    store
        .set(account, secret)
        .map_err(|e| ApiError::auth(redact(&e.to_string(), &key_forms(secret))))
}

pub fn clear_provider_secret(store: &dyn SecretStore, provider_id: &str) -> Result<(), ApiError> {
    let account = account_for_provider(provider_id)?;
    store.delete(account).map_err(sign_in_error)
}

/// `"ready"` when a key is kept for `provider_id`, else `"missing"`. Never the key.
pub fn provider_secret_status(
    store: &dyn SecretStore,
    log: &LogWriter,
    provider_id: &str,
) -> Result<String, ApiError> {
    let account = account_for_provider(provider_id)?;
    match store.get(account).map_err(sign_in_error)? {
        Some(value) if !value.trim().is_empty() => {
            log.register_secret(&value);
            Ok("ready".to_string())
        }
        _ => Ok("missing".to_string()),
    }
}

fn sign_in_error(error: SecretError) -> ApiError {
    ApiError::auth(error.to_string())
}

/// A store that keeps keys in memory, for tests and tools. [`MemorySecretStore::deny`] makes it
/// answer [`SecretError::Denied`] to every call, as a refused Keychain prompt does.
#[derive(Default)]
pub struct MemorySecretStore {
    inner: Mutex<MemoryState>,
    reads: AtomicUsize,
}

#[derive(Default)]
struct MemoryState {
    secrets: HashMap<String, String>,
    denied: bool,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn deny(&self, denied: bool) {
        self.state().denied = denied;
    }

    /// How many times a key was asked for, whether the store answered or refused.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open(&self, account: &str) -> Result<std::sync::MutexGuard<'_, MemoryState>, SecretError> {
        let state = self.state();
        if state.denied {
            return Err(SecretError::Denied);
        }
        validate_account(account)?;
        Ok(state)
    }
}

impl SecretStore for MemorySecretStore {
    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError> {
        let mut state = self.open(account)?;
        validate_secret(secret)?;
        state
            .secrets
            .insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn get(&self, account: &str) -> Result<Option<String>, SecretError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.open(account)?.secrets.get(account).cloned())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.open(account)?.secrets.remove(account);
        Ok(())
    }
}
