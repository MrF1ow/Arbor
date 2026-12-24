//! Where API keys are kept. Core only sees the trait; the app brings the Keychain behind it.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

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

/// A store that keeps keys in memory, for tests and tools. [`MemorySecretStore::deny`] makes it
/// answer [`SecretError::Denied`] to every call, as a refused Keychain prompt does.
#[derive(Default)]
pub struct MemorySecretStore {
    inner: Mutex<MemoryState>,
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
        Ok(self.open(account)?.secrets.get(account).cloned())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.open(account)?.secrets.remove(account);
        Ok(())
    }
}
