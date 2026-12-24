//! API keys in the macOS Keychain, under the same service and accounts as the Tauri app, so a key
//! saved in either app is there for both.
//!
//! Every call can put the system's access prompt in front of the user, and reaches their real
//! keys. `open_entry` is the one place that opens an entry, and a test build of it opens nothing
//! and panics, so no test can reach the Keychain. `tests/keychain.rs` reads this file to check
//! that it stays that way.

use arbor_core::secrets::{validate_account, validate_secret};
use arbor_core::{SecretError, SecretStore};

pub struct KeychainStore;

#[cfg(not(test))]
fn open_entry(account: &str) -> Result<keyring::Entry, SecretError> {
    const SERVICE: &str = "com.arbor.app";
    keyring::Entry::new(SERVICE, account).map_err(|e| secret_error("error", e))
}

#[cfg(test)]
fn open_entry(_account: &str) -> Result<keyring::Entry, SecretError> {
    panic!("a test may not reach the Keychain: no entry is opened in a test build");
}

impl SecretStore for KeychainStore {
    fn set(&self, account: &str, secret: &str) -> Result<(), SecretError> {
        validate_account(account)?;
        validate_secret(secret)?;
        open_entry(account)?
            .set_password(secret)
            .map_err(|e| secret_error("set failed", e))
    }

    fn get(&self, account: &str) -> Result<Option<String>, SecretError> {
        validate_account(account)?;
        match open_entry(account)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(secret_error("get failed", e)),
        }
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        validate_account(account)?;
        match open_entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(secret_error("delete failed", e)),
        }
    }
}

/// A refused or cancelled access prompt comes back as one of the two platform errors, which the
/// app tells apart from the rest so as not to ask again by itself. The text never holds the key:
/// no message of the crate shows a stored password.
fn secret_error(what: &str, error: keyring::Error) -> SecretError {
    match error {
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_) => {
            SecretError::Denied
        }
        other => SecretError::Other(format!("keyring {what}: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_prompt_is_denied_and_any_other_failure_keeps_its_text() {
        let platform = || Box::new(std::io::Error::other("user cancelled"));
        for error in [
            keyring::Error::NoStorageAccess(platform()),
            keyring::Error::PlatformFailure(platform()),
        ] {
            assert_eq!(secret_error("get failed", error), SecretError::Denied);
        }
        let other = keyring::Error::Invalid("account".into(), "is empty".into());
        assert_eq!(
            secret_error("get failed", other),
            SecretError::Other("keyring get failed: Attribute account is invalid: is empty".into())
        );
        // The bytes of a password that isn't text must not reach the message.
        let binary = keyring::Error::BadEncoding(b"sk-test-not-text".to_vec());
        assert_eq!(
            secret_error("get failed", binary),
            SecretError::Other("keyring get failed: Data is not UTF-8 encoded".into())
        );
    }
}
