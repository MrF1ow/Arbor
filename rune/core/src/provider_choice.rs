//! Which provider a library's jobs, chats and study plans use: the settings' override for the
//! library, else the provider the shared library names for its members, else the settings' own.
//!
//! A layer that names no provider (an empty id, or a library file that names none, can't be read
//! or is refused by the worker) is passed over, and the last layer always gives one: the
//! settings' provider, `codex` when that is empty too.

use std::path::Path;

use crate::role::{library_provider, LibraryProvider};
use crate::settings::{ProviderOverride, Settings, DEFAULT_PROVIDER_ID};

/// Which layer gave the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSource {
    /// The settings' override for this library.
    Override,
    /// The provider the shared library names.
    Library,
    /// The settings' own provider.
    Settings,
}

/// The provider and the model that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub provider_id: String,
    pub model_id: Option<String>,
    pub source: ProviderSource,
}

/// The settings' override for the library at `root`. Paths are compared as paths, so that a
/// trailing slash or a lone dot does not hide an override.
pub(crate) fn override_for<'a>(
    settings: &'a Settings,
    root: &Path,
) -> Option<&'a ProviderOverride> {
    settings
        .provider_overrides
        .iter()
        .find(|entry| Path::new(&entry.path).components().eq(root.components()))
}

/// The choice, with the library's own provider given: the one function the layers are put in order
/// by.
pub fn choose_with(settings: &Settings, root: &Path, library: Option<LibraryProvider>) -> Chosen {
    if let Some(found) = override_for(settings, root) {
        let id = found.provider_id.trim();
        if !id.is_empty() {
            return Chosen {
                provider_id: id.to_string(),
                model_id: found.model_id.clone(),
                source: ProviderSource::Override,
            };
        }
    }
    if let Some(library) = library {
        return Chosen {
            provider_id: library.id,
            model_id: Some(library.model),
            source: ProviderSource::Library,
        };
    }
    let id = settings.provider_id.trim();
    Chosen {
        provider_id: if id.is_empty() {
            DEFAULT_PROVIDER_ID.to_string()
        } else {
            id.to_string()
        },
        model_id: settings.model_id.clone(),
        source: ProviderSource::Settings,
    }
}

/// The choice for the library at `root`, with its own file read now. Reads a file, so it is not
/// for a thread that must not wait on the disk.
pub fn choose(settings: &Settings, root: &Path) -> Chosen {
    // The library is read only when no override decides: the file is not asked for needlessly.
    let overridden = override_for(settings, root).is_some_and(|f| !f.provider_id.trim().is_empty());
    let library = if overridden {
        None
    } else {
        library_provider(root)
    };
    choose_with(settings, root, library)
}
