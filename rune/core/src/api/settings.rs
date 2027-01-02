//! The settings group: the settings file the Tauri app shares, and the API keys.
//!
//! A key goes to the store and nowhere else: no error, log line, `Debug` or event holds it.

use std::fmt;

use crate::api::{
    call, CLEAR_PROVIDER_SECRET, GET_SETTINGS, PROVIDER_SECRET_STATUS, SAVE_SETTINGS,
    SET_PROVIDER_SECRET,
};
use crate::error::ApiError;
use crate::secrets;
use crate::settings::{SaveSettingsArgs, Settings};
use crate::Core;

/// The settings as they are in the file, read again only when the file has changed. A Mac with no
/// file gets the defaults of v0.6.3.
pub fn get_settings(core: &Core) -> Result<Settings, ApiError> {
    call(core, &GET_SETTINGS, (), |core, ()| core.settings())
}

/// Saves what the screen edited (`edited` against `loaded`) into the file as it is now, and does
/// what must follow (see [`Core::save_settings`]).
pub fn save_settings(core: &Core, args: SaveSettingsArgs) -> Result<(), ApiError> {
    call(core, &SAVE_SETTINGS, args, |core, args| {
        core.save_settings(&args).map(drop)
    })
}

#[derive(Clone, PartialEq, Eq)]
pub struct SetProviderSecretArgs {
    pub provider_id: String,
    pub secret: String,
}

/// Never shows the key.
impl fmt::Debug for SetProviderSecretArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetProviderSecretArgs")
            .field("provider_id", &self.provider_id)
            .field("secret", &"<hidden>")
            .finish()
    }
}

/// Keeps `secret` as the key of `provider_id` and tells Core, which looks at the sign-in again.
///
/// Errors: `Invalid` for a key that is empty or only white space ("secret must not be empty") and
/// for a provider that keeps no key; `Auth` when the store refuses.
pub fn set_provider_secret(core: &Core, args: SetProviderSecretArgs) -> Result<(), ApiError> {
    call(core, &SET_PROVIDER_SECRET, args, |core, args| {
        secrets::set_provider_secret(
            core.secrets().as_ref(),
            core.log(),
            &args.provider_id,
            &args.secret,
        )?;
        core.key_changed(&args.provider_id);
        Ok(())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearProviderSecretArgs {
    pub provider_id: String,
}

/// Forgets the key of `provider_id` and tells Core.
pub fn clear_provider_secret(core: &Core, args: ClearProviderSecretArgs) -> Result<(), ApiError> {
    call(core, &CLEAR_PROVIDER_SECRET, args, |core, args| {
        secrets::clear_provider_secret(core.secrets().as_ref(), &args.provider_id)?;
        core.key_changed(&args.provider_id);
        Ok(())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSecretStatusArgs {
    pub provider_id: String,
}

/// `"ready"` when a key is kept for `provider_id`, else `"missing"`. Never the key.
pub fn provider_secret_status(
    core: &Core,
    args: ProviderSecretStatusArgs,
) -> Result<String, ApiError> {
    call(core, &PROVIDER_SECRET_STATUS, args, |core, args| {
        secrets::provider_secret_status(core.secrets().as_ref(), core.log(), &args.provider_id)
    })
}
