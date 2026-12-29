//! The providers group: who is signed in, what each provider can run, how much of a plan is used.
//!
//! A provider id is one of [`PROVIDER_IDS`]; any other fails as `Invalid`, and an empty one reads
//! as `codex`.

use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::paths;
use crate::api::{
    call, typed, CHECK_AUTH, LIST_MODELS, LIST_PROVIDERS, READ_PROVIDER_USAGE, USAGE_SUMMARY,
};
use crate::backend::SignInCheck;
use crate::calls::QUITTING;
use crate::error::ApiError;
use crate::python::rules::worker_deadline;
use crate::settings::DEFAULT_PROVIDER_ID;
pub use crate::usage_log::ProviderUsageSummary;
use crate::usage_log::{usage_summary_at, DEFAULT_DAYS};
use crate::Core;

/// The providers the app runs: three command-line programs, four over the network or a local
/// server, and the fake one the tests and the scenes use.
pub const PROVIDER_IDS: [&str; 8] = [
    "codex",
    "claude",
    "grok",
    "ollama",
    "lmstudio",
    "openai_api",
    "anthropic_api",
    "fake",
];

/// `provider` trimmed, `codex` when it is empty or not given.
///
/// Errors: `Invalid` for an id that is not one of [`PROVIDER_IDS`].
pub(crate) fn provider_id(provider: Option<&str>) -> Result<String, ApiError> {
    let id = provider.map(str::trim).filter(|id| !id.is_empty());
    let id = id.unwrap_or(DEFAULT_PROVIDER_ID);
    if PROVIDER_IDS.contains(&id) {
        Ok(id.to_string())
    } else {
        Err(ApiError::invalid(format!("Unknown provider: {id}")))
    }
}

// --- check_auth --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckAuthArgs {
    pub provider: Option<String>,
    pub force: Option<bool>,
}

/// Whether a provider is signed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub reason: String,
    pub docs_url: String,
}

/// The sign-in state of a provider: the last answer when it is under a minute old, else a check.
/// `force` always checks. While Arbor quits `force` counts as not set: it answers from what is kept,
/// else `Busy`, and starts nothing.
pub fn check_auth(core: &Core, args: CheckAuthArgs) -> Result<AuthStatus, ApiError> {
    call(core, &CHECK_AUTH, args, |core, args| {
        let provider = provider_id(args.provider.as_deref())?;
        // A quit asks for no fresh answer, so what is kept is what a forced call gets too.
        let force = args.force.unwrap_or(false) && !core.is_quitting();
        if !force {
            if let Some(kept) = core.cached_sign_in(&provider) {
                return typed(kept);
            }
        }
        if core.is_quitting() {
            return Err(ApiError::busy(QUITTING));
        }
        match core.check_sign_in(&provider, SignInCheck::Forced) {
            Some(answer) => typed(answer?),
            None => Err(ApiError::io("The sign-in check gave no answer.")),
        }
    })
}

// --- read_provider_usage -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadProviderUsageArgs {
    pub provider: String,
    pub force: Option<bool>,
}

/// One limit of a plan.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct UsageWindow {
    pub id: String,
    /// `session`, `weekly`, `monthly` or `other`.
    pub kind: String,
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
}

/// Why a provider has no usage to show.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct UsageUnavailable {
    /// `unsupported` or `probe_failed`.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What the worker prints for `usage`: `checked_at` and `windows` in every answer, `unavailable`
/// when the provider reports no limits.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct UsageLimits {
    pub checked_at: String,
    pub windows: Vec<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<UsageUnavailable>,
}

/// The usage limits of a provider: the last answer when it is under a minute old, else the
/// worker's. `force` always asks. While Arbor quits `force` counts as not set: it answers from what
/// is kept, else `Busy`, and starts nothing.
pub fn read_provider_usage(
    core: &Core,
    args: ReadProviderUsageArgs,
) -> Result<UsageLimits, ApiError> {
    call(core, &READ_PROVIDER_USAGE, args, |core, args| {
        let provider = provider_id(Some(&args.provider))?;
        let force = args.force.unwrap_or(false) && !core.is_quitting();
        let cache = core.usage_cache();
        if let Some(kept) = cache.get(&provider, Instant::now(), force) {
            return typed(kept);
        }
        if core.is_quitting() {
            return Err(ApiError::busy(QUITTING));
        }
        let sub = vec!["usage".to_string()];
        let stdin = json!({ "provider": provider }).to_string();
        let answer = core
            .bridge()
            .run_json_with_stdin(&sub, &stdin, worker_deadline(&sub))?;
        let limits: UsageLimits = typed(answer.clone())?;
        cache.store(&provider, Instant::now(), answer);
        Ok(limits)
    })
}

// --- list_models, list_providers ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListModelsArgs {
    pub root: Option<String>,
    pub provider: Option<String>,
}

/// A model a provider can run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Model {
    pub id: String,
    pub label: String,
}

/// What `list-models` prints.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelList {
    pub models: Vec<Model>,
}

fn root_args(sub: &mut Vec<String>, root: Option<&str>) -> Result<(), ApiError> {
    if let Some(root) = root {
        let root = paths::existing_library(root)?;
        paths::worker_may_read(&root, ".arbor/models.json")?;
        sub.push("--root".to_string());
        sub.push(root.to_string_lossy().into_owned());
    }
    Ok(())
}

/// The models a provider offers (the active provider's when none is given).
pub fn list_models(core: &Core, args: ListModelsArgs) -> Result<ModelList, ApiError> {
    call(core, &LIST_MODELS, args, |core, args| {
        let provider = args
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| provider_id(Some(id)))
            .transpose()?;
        let mut sub = vec!["list-models".to_string()];
        root_args(&mut sub, args.root.as_deref())?;
        if let Some(provider) = provider {
            sub.push("--provider".to_string());
            sub.push(provider);
        }
        typed(core.bridge().run_json(&sub, worker_deadline(&sub))?)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListProvidersArgs {
    pub root: Option<String>,
}

/// A provider, whether it can run now, and its models.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProviderInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    pub reason: String,
    pub docs_url: String,
    pub models: Vec<Model>,
}

/// Every provider the app runs, in the order the worker lists them.
pub fn list_providers(core: &Core, args: ListProvidersArgs) -> Result<Vec<ProviderInfo>, ApiError> {
    call(core, &LIST_PROVIDERS, args, |core, args| {
        let mut sub = vec!["list-providers".to_string()];
        root_args(&mut sub, args.root.as_deref())?;
        typed(core.bridge().run_json(&sub, worker_deadline(&sub))?)
    })
}

// --- usage_summary -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageSummaryArgs {
    pub root: String,
    pub days: Option<u32>,
}

/// What this machine asked each provider for in the last `days` days (7 when not given), from the
/// library's own record of the calls.
pub fn usage_summary(
    core: &Core,
    args: UsageSummaryArgs,
) -> Result<Vec<ProviderUsageSummary>, ApiError> {
    call(core, &USAGE_SUMMARY, args, |core, args| {
        // A library that is not there has no record of calls: an empty list, not an error.
        let root = paths::absolute_root(&args.root)?;
        let now: DateTime<Utc> = core.clock().now();
        usage_summary_at(
            &core.user_names(),
            &root,
            args.days.unwrap_or(DEFAULT_DAYS),
            now,
        )
    })
}
