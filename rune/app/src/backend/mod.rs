//! What the screens call: [`Backend`], one method for each function of `arbor_core::api`, with the
//! same name, the same arguments and the same `Result<_, ApiError>`, except `flush_grades`, which
//! has no error to give and returns the number of grades left unsaved. [`CoreBackend`] hands each
//! call to Core; [`FakeBackend`] answers what a test gave it.
//!
//! Every method blocks. A handler calls it off the UI thread (`rune::task::spawn`), and a test
//! calls it directly. The trait holds no logic: what a call does is in `arbor_core::api`.
//!
//! # What a caller has to do
//!
//! - **Name a library as the settings spell it**, never by its resolved path. The folder watch
//!   reports that spelling, and the window in which Core ignores its own moves goes by it.
//! - **Send a provider and its model together.** With `provider` `None`, `start_update`,
//!   `start_study_job`, `start_chat` and `study_plan` take the caller's `model` as it is, so the
//!   model must be the one that goes with the provider Core will choose: [`provider_and_model`]
//!   gives both from the settings, and the caller sends both.
//! - **Do not add an answer's line to a chat thread.** Core adds it when the answer is done; a
//!   second line would be a duplicate. The caller adds the question's line before `start_chat`.
//! - **Keep the event sink short.** The sink is called on the thread that found the event: it must
//!   not block for long, and it must not call `Core::shutdown` from inside `send`.
//! - **Call `get_settings` again** when the settings could not be read at the start. The first
//!   call that succeeds finishes the start (the watch and the once-at-start naming).
//! - **Keep the steps `CoreConfig::main` is given** for as long as the process lives, window or
//!   none: a step that is dropped can leave the microphone on.

#![allow(
    unused_imports,
    reason = "each part of the api is named here once, for the expansions of the submodules"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use arbor_core::api::chat::*;
use arbor_core::api::courses::*;
use arbor_core::api::dictation::*;
use arbor_core::api::digests::*;
use arbor_core::api::export::*;
use arbor_core::api::jobs::*;
use arbor_core::api::library::*;
use arbor_core::api::providers::*;
use arbor_core::api::search::*;
use arbor_core::api::settings::*;
use arbor_core::api::study::*;
use arbor_core::api::sync::*;
use arbor_core::events::{SyncStateRow, UpdatePlan};
use arbor_core::job_rows::{JobEventRow, JobSummary};
use arbor_core::progress_files::ProgressFile;
use arbor_core::provider_choice;
use arbor_core::{ApiError, SaveSettingsArgs, Settings};
use serde_json::Value;

/// Every api function but `flush_grades`, which has no error to give. `$callback` gets the list
/// twice over: the functions that take arguments, and those that take none, each as
/// `module::name(Args) -> T`. The one list is what the trait, [`CoreBackend`] and [`FakeBackend`]
/// are made from, so a method calls the function of its own name and has its types.
macro_rules! every_function {
    ($callback:ident) => {
        $callback! {
            args {
                library::open_folder(OpenFolderArgs) -> ();
                library::init_knowledge_repo(InitKnowledgeRepoArgs) -> bool;
                library::init_arbor_db(InitArborDbArgs) -> ();
                library::start_folder_watch(StartFolderWatchArgs) -> ();
                library::list_courses(ListCoursesArgs) -> Vec<String>;
                library::create_course(CreateCourseArgs) -> String;
                library::library_show(LibraryShowArgs) -> LibraryShow;
                library::get_knowledge_settings(GetKnowledgeSettingsArgs) -> KnowledgeSettings;
                library::save_knowledge_settings(SaveKnowledgeSettingsArgs) -> ();
                courses::read_course_meta(ReadCourseMetaArgs) -> CourseMetas;
                courses::set_course_meta(SetCourseMetaArgs) -> CourseMetas;
                courses::import_sources(ImportSourcesArgs) -> Vec<String>;
                courses::classify_import(ClassifyImportArgs) -> Vec<ImportCheck>;
                lectures::replace_lecture(ReplaceLectureArgs) -> ReplaceLectureResult;
                lectures::split_source(SplitSourceArgs) -> SourceMove;
                lectures::keep_progress(KeepProgressArgs) -> ();
                lectures::apply_auto_names(ApplyAutoNamesArgs) -> AutoNamesResult;
                lectures::rename_lecture(RenameLectureArgs) -> RenameLectureResult;
                digests::list_digests(ListDigestsArgs) -> Vec<DigestInfo>;
                digests::read_markdown(ReadMarkdownArgs) -> String;
                digests::read_study_json(ReadStudyJsonArgs) -> StudyFile;
                digests::study_artifact_stale(StudyArtifactStaleArgs) -> bool;
                digests::read_reading_state(ReadReadingStateArgs) -> BTreeMap<String, ReadingEntry>;
                digests::write_reading_state(WriteReadingStateArgs) -> ();
                study::read_flashcard_progress(ReadFlashcardProgressArgs) -> ProgressFile;
                study::write_flashcard_progress(WriteFlashcardProgressArgs) -> ();
                study::read_quiz_progress(ReadQuizProgressArgs) -> ProgressFile;
                study::write_quiz_progress(WriteQuizProgressArgs) -> ();
                study::append_card(AppendCardArgs) -> Flashcard;
                study::study_today(StudyTodayArgs) -> StudyToday;
                study::study_plan_toggle(StudyPlanToggleArgs) -> PlanStatus;
                study::study_plan_status(StudyPlanStatusArgs) -> PlanStatus;
                study::study_plan(StudyPlanArgs) -> StudyPlanFile;
                study::study_progress(StudyProgressArgs) -> StudyProgress;
                export::anki(AnkiArgs) -> AnkiExport;
                jobs::plan_update(PlanUpdateArgs) -> UpdatePlan;
                jobs::list_jobs(ListJobsArgs) -> Vec<JobSummary>;
                jobs::get_job_events(GetJobEventsArgs) -> Vec<JobEventRow>;
                jobs::cancel_job(CancelJobArgs) -> ();
                jobs::start_update(StartUpdateArgs) -> Vec<String>;
                jobs::start_study_job(StartStudyJobArgs) -> String;
                chat::start_chat(StartChatArgs) -> ();
                chat::list_chat_threads(ListChatThreadsArgs) -> Vec<ThreadMeta>;
                chat::create_chat_thread(CreateChatThreadArgs) -> ThreadMeta;
                chat::read_chat_thread(ReadChatThreadArgs) -> Vec<Value>;
                chat::append_chat_thread_lines(AppendChatThreadLinesArgs) -> ThreadMeta;
                chat::rename_chat_thread(RenameChatThreadArgs) -> ThreadMeta;
                chat::set_chat_thread_mode(SetChatThreadModeArgs) -> ThreadMeta;
                chat::delete_chat_thread(DeleteChatThreadArgs) -> ();
                chat::delete_all_chat_threads(DeleteAllChatThreadsArgs) -> ();
                dictation::open_privacy_settings(OpenPrivacySettingsArgs) -> ();
                settings::save_settings(SaveSettingsArgs) -> ();
                settings::set_provider_secret(SetProviderSecretArgs) -> ();
                settings::clear_provider_secret(ClearProviderSecretArgs) -> ();
                settings::provider_secret_status(ProviderSecretStatusArgs) -> String;
                search::search_knowledge(SearchKnowledgeArgs) -> Vec<SearchHit>;
                search::reindex_knowledge(ReindexKnowledgeArgs) -> Reindexed;
                providers::check_auth(CheckAuthArgs) -> AuthStatus;
                providers::read_provider_usage(ReadProviderUsageArgs) -> UsageLimits;
                providers::list_models(ListModelsArgs) -> ModelList;
                providers::list_providers(ListProvidersArgs) -> Vec<ProviderInfo>;
                providers::usage_summary(UsageSummaryArgs) -> Vec<ProviderUsageSummary>;
                sync::sync_show(SyncShowArgs) -> SyncShow;
                sync::sync_set_remote(SyncSetRemoteArgs) -> SyncRemote;
                sync::sync_set_shared(SyncSetSharedArgs) -> SyncShared;
                sync::sync_now(SyncNowArgs) -> SyncNow;
                sync::sync_resolve(SyncResolveArgs) -> SyncResolved;
                sync::sync_continue(SyncContinueArgs) -> SyncReport;
                sync::sync_abort(SyncAbortArgs) -> SyncAborted;
                sync::read_sync_conflict(ReadSyncConflictArgs) -> SyncConflict;
                sync::create_shared_library(CreateSharedLibraryArgs) -> SharedLibrary;
                sync::join_library(JoinLibraryArgs) -> JoinedLibrary;
                sync::library_set_members(LibrarySetMembersArgs) -> SharedLibrary;
                sync::library_set_provider(LibrarySetProviderArgs) -> SharedLibrary;
            }
            no_args {
                jobs::cancel_all_jobs() -> ();
                dictation::start_dictation() -> ();
                dictation::stop_dictation() -> ();
                dictation::cancel_dictation() -> ();
                settings::get_settings() -> Settings;
                sync::sync_states() -> Vec<SyncStateRow>;
            }
        }
    };
}

mod core;
mod fake;

pub use self::core::CoreBackend;
pub use self::fake::{Answers, FakeBackend, RecordedCall, Slot};

macro_rules! declare_trait {
    (
        args { $($module:ident::$name:ident($args:ty) -> $ret:ty;)* }
        no_args { $($none_module:ident::$none_name:ident() -> $none_ret:ty;)* }
    ) => {
        /// One method for each function of `arbor_core::api`. See the module's notes for what a
        /// caller has to do.
        pub trait Backend: Send + Sync {
            $(fn $name(&self, args: $args) -> Result<$ret, ApiError>;)*
            $(fn $none_name(&self) -> Result<$none_ret, ApiError>;)*

            /// Waits up to `timeout` for the grades Core holds to be saved, and says how many are
            /// left unsaved. It has no error to give.
            fn flush_grades(&self, timeout: Duration) -> usize;
        }

        /// The name of every method of [`Backend`], as the api names its function.
        pub const FUNCTION_NAMES: &[&str] = &[
            $(stringify!($name),)*
            $(stringify!($none_name),)*
            "flush_grades",
        ];
    };
}
every_function!(declare_trait);

/// A provider with the model that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAndModel {
    pub provider: String,
    pub model: Option<String>,
}

/// The provider a job, a chat or a plan of the library `root` runs with, and the model of that
/// provider, from `settings`: the settings' override for the library, else the provider the
/// shared library names, else the settings' own. A caller sends both with the call, so the model
/// is never one of another provider.
///
/// `root` is the library as the settings spell it. This reads the library's own file, so it is not
/// for the UI thread.
pub fn provider_and_model(settings: &Settings, root: &str) -> ProviderAndModel {
    let chosen = provider_choice::choose(settings, Path::new(root));
    ProviderAndModel {
        provider: chosen.provider_id,
        model: chosen.model_id,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use arbor_core::settings::ProviderOverride;
    use serde_json::{json, Map};

    use super::*;

    #[test]
    fn every_api_function_has_a_method_and_every_method_an_api_function() {
        let api: Vec<&str> = arbor_core::api::FUNCTIONS.iter().map(|f| f.name).collect();
        let methods: BTreeSet<&str> = FUNCTION_NAMES.iter().copied().collect();
        assert_eq!(
            methods.len(),
            FUNCTION_NAMES.len(),
            "a method is listed twice"
        );
        let table: BTreeSet<&str> = api.iter().copied().collect();
        let missing: Vec<_> = table.difference(&methods).collect();
        let extra: Vec<_> = methods.difference(&table).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "api functions with no method: {missing:?}; methods with no api function: {extra:?}"
        );
        // 79 kept commands, `flush_grades`, and `anki` (D15)
        assert_eq!(FUNCTION_NAMES.len(), 81);
    }

    /// The list and the one expansion that calls Core are read as text: a method that called
    /// another function than its name says would have to be written by hand into the expansion.
    #[test]
    fn a_method_of_the_real_backend_calls_the_api_function_of_its_own_name() {
        let here = include_str!("mod.rs");
        let start = here.find("macro_rules! every_function").unwrap();
        let end = here.find("mod core;").unwrap();
        let api = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src/api");
        let mut listed = 0;
        for line in here[start..end].lines().map(str::trim) {
            let Some((path, _)) = line.split_once('(') else {
                continue;
            };
            let Some((module, name)) = path.split_once("::") else {
                continue;
            };
            if module.contains(' ') || !line.ends_with(';') {
                continue;
            }
            listed += 1;
            // the function is public in the module the list says, or in `shared`, which `sync`
            // re-exports
            let defined = [module, "shared"].iter().any(|file| {
                fs::read_to_string(api.join(format!("{file}.rs")))
                    .is_ok_and(|text| text.contains(&format!("pub fn {name}(")))
            });
            assert!(defined, "{module}::{name} is no api function");
        }
        assert_eq!(
            listed,
            FUNCTION_NAMES.len() - 1,
            "every line but flush_grades"
        );
        // the expansions: the name of the method is the name of the call, in both arms
        let core = include_str!("core.rs");
        let production = core.split("#[cfg(test)]").next().unwrap();
        assert_eq!(production.matches("arbor_core::api::").count(), 3);
        for call in [
            "arbor_core::api::$module::$name(&self.core, args)",
            "arbor_core::api::$none_module::$none_name(&self.core)",
            "arbor_core::api::study::flush_grades(&self.core, timeout)",
        ] {
            assert!(production.contains(call), "{call}");
        }
    }

    #[test]
    fn the_backend_is_an_object_that_crosses_threads() {
        fn assert_send_sync<T: ?Sized + Send + Sync>() {}
        assert_send_sync::<dyn Backend>();
        let boxed: Box<dyn Backend> = Box::new(FakeBackend::new());
        assert_eq!(boxed.flush_grades(Duration::ZERO), 0);
    }

    fn settings(provider: &str, model: Option<&str>, overrides: Vec<ProviderOverride>) -> Settings {
        Settings {
            provider_id: provider.to_string(),
            model_id: model.map(str::to_string),
            provider_overrides: overrides,
            ..Settings::default()
        }
    }

    fn over(path: &Path, provider: &str, model: Option<&str>) -> ProviderOverride {
        ProviderOverride {
            path: path.to_string_lossy().into_owned(),
            provider_id: provider.to_string(),
            model_id: model.map(str::to_string),
            extra: Map::new(),
        }
    }

    fn pair(provider: &str, model: Option<&str>) -> ProviderAndModel {
        ProviderAndModel {
            provider: provider.into(),
            model: model.map(str::to_string),
        }
    }

    #[test]
    fn the_provider_goes_with_the_model_of_that_provider_and_never_the_settings_model() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("lib");
        let text = root.to_str().unwrap();
        // the settings' own, when nothing else decides
        let plain = settings("claude", Some("sonnet"), vec![]);
        assert_eq!(
            provider_and_model(&plain, text),
            pair("claude", Some("sonnet"))
        );
        // a settings provider with no model has none to send
        let bare = settings("claude", None, vec![]);
        assert_eq!(provider_and_model(&bare, text), pair("claude", None));
        // the library's override wins, and its model comes with it, not the settings' one
        let overridden = settings(
            "claude",
            Some("sonnet"),
            vec![over(&root, "codex", Some("gpt"))],
        );
        assert_eq!(
            provider_and_model(&overridden, text),
            pair("codex", Some("gpt"))
        );
        let no_model = settings("claude", Some("sonnet"), vec![over(&root, "codex", None)]);
        assert_eq!(provider_and_model(&no_model, text), pair("codex", None));
        // an override of another library does not apply
        let other = settings(
            "claude",
            Some("sonnet"),
            vec![over(&scratch.path().join("other"), "codex", Some("gpt"))],
        );
        assert_eq!(
            provider_and_model(&other, text),
            pair("claude", Some("sonnet"))
        );
        // the provider a shared library names comes with its own model
        fs::create_dir_all(root.join(".arbor")).unwrap();
        let file = json!({
            "name": "S",
            "created_by": "o@x.org",
            "members": [{"email": "o@x.org", "role": "owner"}],
            "provider": {"id": "codex", "model": "gpt-shared"},
        });
        fs::write(root.join(".arbor/library.json"), file.to_string()).unwrap();
        assert_eq!(
            provider_and_model(&plain, text),
            pair("codex", Some("gpt-shared"))
        );
        // and an override still wins over it
        assert_eq!(
            provider_and_model(&overridden, text),
            pair("codex", Some("gpt"))
        );
        // a blank settings provider is the default one
        let blank = settings("  ", Some("m"), vec![]);
        let elsewhere = scratch.path().join("elsewhere");
        assert_eq!(
            provider_and_model(&blank, elsewhere.to_str().unwrap()),
            pair("codex", Some("m"))
        );
    }
}
