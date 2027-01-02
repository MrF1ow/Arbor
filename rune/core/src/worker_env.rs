//! The variables the Python worker is started with: the key and address of the provider a
//! command is for.

use std::fmt;

use crate::log::LogWriter;
use crate::secrets::{SecretError, SecretStore};
use crate::settings::Settings;

const ALLOW_REMOTE_API: &str = "ARBOR_ALLOW_REMOTE_API";

/// Where the worker's keys come from.
pub struct KeyAccess<'a> {
    pub store: &'a dyn SecretStore,
    /// Every key that is read is registered here before anything else sees it.
    pub log: &'a LogWriter,
    /// No key reaches a provider: none is read and none is passed.
    pub block_remote_api: bool,
}

/// The variables for one worker command. Its `Debug` shows the names and never a value.
#[derive(Clone, Default)]
pub struct WorkerEnv {
    pairs: Vec<(String, String)>,
    denied: Vec<&'static str>,
}

impl WorkerEnv {
    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// The providers whose Keychain read was refused, so their key is not among the pairs.
    pub fn denied(&self) -> &[&'static str] {
        &self.denied
    }

    /// These variables and one more, `name` set to `value`: the last of a name is the one a worker
    /// gets.
    pub(crate) fn with_pair(&self, name: &str, value: &str) -> WorkerEnv {
        let mut env = self.clone();
        env.push(name, value);
        env
    }

    fn push(&mut self, name: &str, value: &str) {
        self.pairs.push((name.to_string(), value.to_string()));
    }

    /// Adds the key of `account`, and says whether there was one to add. A key that can't be
    /// read is left out; the command then fails for want of it.
    fn push_key(&mut self, keys: &KeyAccess<'_>, account: &'static str, name: &str) -> bool {
        if keys.block_remote_api {
            return false;
        }
        match keys.store.get(account) {
            Ok(Some(value)) if !value.trim().is_empty() => {
                keys.log.register_secret(&value);
                self.push(name, &value);
                true
            }
            Err(SecretError::Denied) => {
                self.denied.push(account);
                false
            }
            _ => false,
        }
    }

    fn push_base_url(&mut self, url: &Option<String>, name: &str) {
        let trimmed = url.as_deref().map(str::trim).unwrap_or_default();
        if !trimmed.is_empty() {
            self.push(name, trimmed);
        }
    }
}

impl fmt::Debug for WorkerEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.pairs.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("WorkerEnv")
            .field("names", &names)
            .field("denied", &self.denied)
            .finish()
    }
}

/// For a command run for one provider. With any other id, the address of every provider that
/// has one.
pub fn worker_env_for_provider_id(
    provider_id: &str,
    keys: &KeyAccess<'_>,
    settings: &Settings,
) -> WorkerEnv {
    let mut env = WorkerEnv::default();
    match provider_id {
        "openai_api" => {
            let found = env.push_key(keys, "openai_api", "ARBOR_OPENAI_API_KEY");
            env.push_base_url(&settings.openai_base_url, "ARBOR_OPENAI_BASE_URL");
            if found {
                env.push(ALLOW_REMOTE_API, "1");
            }
        }
        "anthropic_api" => {
            let found = env.push_key(keys, "anthropic_api", "ARBOR_ANTHROPIC_API_KEY");
            env.push_base_url(&settings.anthropic_base_url, "ARBOR_ANTHROPIC_BASE_URL");
            if found {
                env.push(ALLOW_REMOTE_API, "1");
            }
        }
        "ollama" => env.push_base_url(&settings.ollama_base_url, "ARBOR_OLLAMA_BASE_URL"),
        "lmstudio" => env.push_base_url(&settings.lmstudio_base_url, "ARBOR_LMSTUDIO_BASE_URL"),
        _ => {
            env.push_base_url(&settings.ollama_base_url, "ARBOR_OLLAMA_BASE_URL");
            env.push_base_url(&settings.lmstudio_base_url, "ARBOR_LMSTUDIO_BASE_URL");
            env.push_base_url(&settings.openai_base_url, "ARBOR_OPENAI_BASE_URL");
            env.push_base_url(&settings.anthropic_base_url, "ARBOR_ANTHROPIC_BASE_URL");
        }
    }
    env
}

/// For listing the providers, which says of each API one whether its key is there.
pub fn worker_env_for_list_providers(keys: &KeyAccess<'_>, settings: &Settings) -> WorkerEnv {
    let mut env = WorkerEnv::default();
    env.push_key(keys, "openai_api", "ARBOR_OPENAI_API_KEY");
    env.push_key(keys, "anthropic_api", "ARBOR_ANTHROPIC_API_KEY");
    env.push_base_url(&settings.ollama_base_url, "ARBOR_OLLAMA_BASE_URL");
    env.push_base_url(&settings.lmstudio_base_url, "ARBOR_LMSTUDIO_BASE_URL");
    env
}

/// For a worker command line: `list-providers`, or the provider after `--provider`.
pub fn worker_env_for_sub_args(
    sub_args: &[&str],
    keys: &KeyAccess<'_>,
    settings: &Settings,
) -> WorkerEnv {
    if sub_args.contains(&"list-providers") {
        return worker_env_for_list_providers(keys, settings);
    }
    let provider = sub_args
        .windows(2)
        .find(|window| window[0] == "--provider")
        .map_or("", |window| window[1]);
    worker_env_for_provider_id(provider, keys, settings)
}
