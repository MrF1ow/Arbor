//! The data the screens read from the backend, one entry for each question asked.
//!
//! A handler asks [`QueryCache::ensure`] whether to fetch, fetches off the UI thread, and lands
//! the answer with [`QueryCache::land`]. Every key has a generation. A fetch carries the generation
//! `ensure` gave it, and `land` stores the answer only while that generation is still the key's:
//! an answer that was overtaken by an [`QueryCache::invalidate`] (a `CoreEvent`, a write the screen
//! made) is dropped, so a late answer never replaces a newer one or comes back after it was
//! declared stale.
//!
//! The last answer stays readable while a newer one is being fetched, so a refresh does not blank
//! a screen. That holds until a refresh fails: an error is stored as an answer is, and it takes
//! the answer's place, because a key holds one `Result`. A screen that wants to go on showing the
//! last good answer after a failed refresh keeps its own copy. Nothing is evicted.
//!
//! A path in a key is spelled as the settings spell the library: two spellings are two keys.

use std::collections::{BTreeMap, HashMap};

use arbor_core::api::chat::*;
use arbor_core::api::courses::*;
use arbor_core::api::digests::*;
use arbor_core::api::library::*;
use arbor_core::api::providers::*;
use arbor_core::api::search::*;
use arbor_core::api::study::*;
use arbor_core::api::sync::*;
use arbor_core::events::{SyncStateRow, UpdatePlan};
use arbor_core::job_rows::{JobEventRow, JobSummary};
use arbor_core::progress_files::ProgressFile;
use arbor_core::{ApiError, Settings};
use serde_json::Value;

/// The questions the screens ask, each with the function that answers it and the type it gives.
/// One list makes the keys, the values and the names of the functions they read.
///
/// A key has the arguments that tell two questions of its function apart. Four keys leave some
/// out, as the keys of v0.6.3's queries did, because they do not change which question is asked:
/// `study_today` without `now` (the instant "today" is worked out at), `check_auth` and
/// `read_provider_usage` without `force` (whether to ask again rather than answer from what is
/// kept), and `study_progress` without `id`, `result` and `write_id` (the arguments of a write,
/// which a read does not carry). A test holds that no other key leaves one out.
macro_rules! reads {
    ($($variant:ident { $($field:ident: $field_type:ty),* } => $function:ident -> $value:ty;)*) => {
        /// What is asked: one variant for each read function, with the arguments that tell two
        /// questions of it apart.
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum QueryKey {
            $($variant { $($field: $field_type),* },)*
        }

        /// What a read gives, by the variant of its key.
        #[derive(Debug, Clone)]
        pub enum QueryValue {
            $($variant($value),)*
        }

        impl QueryKey {
            /// The api function this key reads.
            pub fn function(&self) -> &'static str {
                match self {
                    $(QueryKey::$variant { .. } => stringify!($function),)*
                }
            }

            /// The name of this key's variant.
            pub fn variant(&self) -> &'static str {
                match self {
                    $(QueryKey::$variant { .. } => stringify!($variant),)*
                }
            }

            /// Whether `value` is what this key's function gives: the value of the same variant.
            pub fn accepts(&self, value: &QueryValue) -> bool {
                match (self, value) {
                    $((QueryKey::$variant { .. }, QueryValue::$variant(_)) => true,)*
                    _ => false,
                }
            }

            /// One key of each variant, its arguments empty.
            #[cfg(test)]
            pub fn samples() -> Vec<QueryKey> {
                vec![$(QueryKey::$variant { $($field: Default::default()),* },)*]
            }
        }

        impl QueryValue {
            /// The name of this value's variant, the name of its key's.
            pub fn variant(&self) -> &'static str {
                match self {
                    $(QueryValue::$variant(_) => stringify!($variant),)*
                }
            }
        }

        /// The api function of each key, as a list.
        pub const READ_FUNCTIONS: &[&str] = &[$(stringify!($function),)*];

        /// Each read function with the names of the arguments its key carries.
        #[cfg(test)]
        const KEY_ARGUMENTS: &[(&str, &[&str])] =
            &[$((stringify!($function), &[$(stringify!($field)),*]),)*];
    };
}

reads! {
    ArborDb { root: String } => init_arbor_db -> ();
    Courses { root: String } => list_courses -> Vec<String>;
    Library { root: String } => library_show -> LibraryShow;
    KnowledgeSettings { root: String } => get_knowledge_settings -> KnowledgeSettings;
    Digests { root: String, course: String } => list_digests -> Vec<DigestInfo>;
    Markdown { root: String, relative_path: String } => read_markdown -> String;
    StudyJson { root: String, course: String, file: String } => read_study_json -> StudyFile;
    StudyArtifactStale { root: String, course: String, skill: String } => study_artifact_stale -> bool;
    ReadingState { root: String } => read_reading_state -> BTreeMap<String, ReadingEntry>;
    CourseMeta { root: String } => read_course_meta -> CourseMetas;
    FlashcardProgress { root: String, course: String } => read_flashcard_progress -> ProgressFile;
    QuizProgress { root: String, course: String } => read_quiz_progress -> ProgressFile;
    StudyToday { root: String } => study_today -> StudyToday;
    StudyPlanStatus { root: String, course: String } => study_plan_status -> PlanStatus;
    StudyProgress { root: String, course: String, action: String, digest: Option<String>, heading: Option<String> } => study_progress -> StudyProgress;
    PlanUpdate { root: String } => plan_update -> UpdatePlan;
    Jobs { root: String, limit: Option<u32> } => list_jobs -> Vec<JobSummary>;
    JobEvents { root: String, job_id: String } => get_job_events -> Vec<JobEventRow>;
    ChatThreads { root: String, course: String } => list_chat_threads -> Vec<ThreadMeta>;
    ChatThread { root: String, course: String, thread: String } => read_chat_thread -> Vec<Value>;
    Settings {} => get_settings -> Settings;
    ProviderSecretStatus { provider_id: String } => provider_secret_status -> String;
    Search { root: String, query: String, limit: Option<u32> } => search_knowledge -> Vec<SearchHit>;
    Auth { provider: Option<String> } => check_auth -> AuthStatus;
    ProviderUsage { provider: String } => read_provider_usage -> UsageLimits;
    Models { root: Option<String>, provider: Option<String> } => list_models -> ModelList;
    Providers { root: Option<String> } => list_providers -> Vec<ProviderInfo>;
    UsageSummary { root: String, days: Option<u32> } => usage_summary -> Vec<ProviderUsageSummary>;
    Sync { root: String } => sync_show -> SyncShow;
    SyncStates {} => sync_states -> Vec<SyncStateRow>;
    SyncConflict { root: String } => read_sync_conflict -> SyncConflict;
}

/// What the cache holds of one key.
#[derive(Default)]
struct Entry {
    /// The generation a landing must carry.
    generation: u64,
    /// Whether a fetch at `generation` has been handed out and has not landed.
    fetching: bool,
    /// Whether `result` is the answer to the current generation.
    fresh: bool,
    result: Option<Result<QueryValue, ApiError>>,
}

#[derive(Default)]
pub struct QueryCache {
    entries: HashMap<QueryKey, Entry>,
}

impl QueryCache {
    pub fn new() -> QueryCache {
        QueryCache::default()
    }

    /// The generation to fetch `key` at, when a fetch should start: nothing is held for it, or
    /// what is held is stale, and no fetch at the current generation is out. `None` when the
    /// answer is current or its fetch is on the way.
    pub fn ensure(&mut self, key: &QueryKey) -> Option<u64> {
        let entry = self.entries.entry(key.clone()).or_default();
        if entry.fresh || entry.fetching {
            return None;
        }
        entry.fetching = true;
        Some(entry.generation)
    }

    /// Stores `result` as the answer of `key` when `generation` is still the key's, and says
    /// whether it did. An answer of an older generation is dropped. A value that does not belong
    /// to the key ([`QueryKey::accepts`]) is a mistake of the caller: it panics in a debug build.
    pub fn land(
        &mut self,
        key: &QueryKey,
        generation: u64,
        result: Result<QueryValue, ApiError>,
    ) -> bool {
        // A value of another variant than its key's is a mistake of the caller, not an answer.
        if let Ok(value) = &result {
            debug_assert!(
                key.accepts(value),
                "land: a {} value cannot answer a {} key",
                value.variant(),
                key.variant()
            );
        }
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        entry.result = Some(result);
        entry.fresh = true;
        entry.fetching = false;
        true
    }

    /// Marks `key` stale and gives it a new generation, so the next `ensure` asks for a fetch and
    /// any fetch that is out lands nowhere. The last answer stays readable. A key that holds
    /// nothing only gets the new generation.
    pub fn invalidate(&mut self, key: &QueryKey) {
        let entry = self.entries.entry(key.clone()).or_default();
        entry.generation += 1;
        entry.fetching = false;
        entry.fresh = false;
    }

    /// Marks every existing entry whose key matches `predicate` stale and bumps its generation.
    pub fn invalidate_matching(&mut self, mut predicate: impl FnMut(&QueryKey) -> bool) {
        for (key, entry) in &mut self.entries {
            if predicate(key) {
                entry.generation += 1;
                entry.fetching = false;
                entry.fresh = false;
            }
        }
    }

    /// Whether a fetch for `key` is currently in flight and no answer has landed yet.
    pub fn is_loading(&self, key: &QueryKey) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.fetching && entry.result.is_none())
    }

    /// The last answer of `key`, current or stale.
    pub fn get(&self, key: &QueryKey) -> Option<&Result<QueryValue, ApiError>> {
        self.entries.get(key)?.result.as_ref()
    }

    /// Whether the answer `get` gives is stale, or there is none.
    pub fn is_stale(&self, key: &QueryKey) -> bool {
        self.entries.get(key).is_none_or(|entry| !entry.fresh)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn courses(root: &str) -> QueryKey {
        QueryKey::Courses { root: root.into() }
    }

    fn names(list: &[&str]) -> QueryValue {
        QueryValue::Courses(list.iter().map(|name| name.to_string()).collect())
    }

    fn held(cache: &QueryCache, key: &QueryKey) -> Option<Vec<String>> {
        match cache.get(key)? {
            Ok(QueryValue::Courses(list)) => Some(list.clone()),
            other => panic!("not a course list: {other:?}"),
        }
    }

    #[test]
    fn a_result_from_a_stale_generation_never_lands() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let old = cache.ensure(&key).expect("the first fetch starts");
        cache.invalidate(&key);
        // the fetch that was out when the key went stale answers late
        assert!(!cache.land(&key, old, Ok(names(&["Old"]))));
        assert_eq!(held(&cache, &key), None);
        assert!(cache.is_stale(&key));
        let new = cache
            .ensure(&key)
            .expect("a fetch starts at the new generation");
        assert_ne!(new, old);
        assert!(cache.land(&key, new, Ok(names(&["New"]))));
        assert_eq!(held(&cache, &key), Some(vec!["New".to_string()]));
    }

    #[test]
    fn a_late_answer_does_not_replace_a_newer_one() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let first = cache.ensure(&key).unwrap();
        cache.invalidate(&key);
        let second = cache.ensure(&key).unwrap();
        assert!(cache.land(&key, second, Ok(names(&["Newer"]))));
        // the first fetch, overtaken, ends after the second
        assert!(!cache.land(&key, first, Ok(names(&["Older"]))));
        assert_eq!(held(&cache, &key), Some(vec!["Newer".to_string()]));
        assert!(!cache.is_stale(&key));
        // a landing carrying a generation the key never had lands nowhere either
        assert!(!cache.land(&key, second + 7, Ok(names(&["Never"]))));
        assert_eq!(held(&cache, &key), Some(vec!["Newer".to_string()]));
    }

    #[test]
    fn a_key_that_was_never_asked_takes_no_landing() {
        let mut cache = QueryCache::new();
        assert!(!cache.land(&courses("/lib"), 0, Ok(names(&["x"]))));
        assert!(cache.get(&courses("/lib")).is_none());
    }

    #[test]
    fn ensure_gives_a_generation_once_while_a_fetch_is_out_and_again_after_an_invalidate() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let first = cache.ensure(&key);
        assert!(first.is_some());
        assert_eq!(
            cache.ensure(&key),
            None,
            "a fetch is out at this generation"
        );
        assert_eq!(cache.ensure(&key), None);
        // a write made the key stale while its fetch is out: the next fetch starts at once
        cache.invalidate(&key);
        let second = cache.ensure(&key);
        assert!(second.is_some());
        assert_ne!(first, second);
        assert_eq!(cache.ensure(&key), None);
    }

    #[test]
    fn ensure_gives_none_once_the_answer_is_current_and_a_generation_again_when_it_goes_stale() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let generation = cache.ensure(&key).unwrap();
        assert!(cache.land(&key, generation, Ok(names(&["A"]))));
        assert_eq!(cache.ensure(&key), None, "the answer is current");
        cache.invalidate(&key);
        assert!(cache.ensure(&key).is_some(), "stale: fetch again");
    }

    #[test]
    fn invalidate_on_a_key_with_no_entry_only_bumps_its_generation() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        cache.invalidate(&key);
        assert!(cache.get(&key).is_none());
        let generation = cache.ensure(&key).expect("a fetch starts");
        assert_ne!(generation, 0, "the bump is kept");
        assert!(!cache.land(&key, 0, Ok(names(&["Before"]))));
        assert!(cache.land(&key, generation, Ok(names(&["After"]))));
    }

    #[test]
    fn get_still_gives_the_last_answer_while_it_is_stale_and_while_a_fetch_is_out() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let generation = cache.ensure(&key).unwrap();
        cache.land(&key, generation, Ok(names(&["Kept"])));
        cache.invalidate(&key);
        assert!(cache.is_stale(&key));
        assert_eq!(held(&cache, &key), Some(vec!["Kept".to_string()]));
        cache.ensure(&key).unwrap();
        assert_eq!(held(&cache, &key), Some(vec!["Kept".to_string()]));
        assert!(cache.is_stale(&key), "until the new answer lands");
    }

    #[test]
    fn an_error_is_stored_like_an_answer_with_its_kind_and_message() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let generation = cache.ensure(&key).unwrap();
        let error = ApiError::not_found("Library not found: /lib");
        assert!(cache.land(&key, generation, Err(error.clone())));
        assert_eq!(cache.get(&key).unwrap().as_ref().err(), Some(&error));
        assert_eq!(
            cache.ensure(&key),
            None,
            "an error is current until it is invalidated"
        );
        // a later answer replaces it, and a stale error is kept as a stale answer is
        cache.invalidate(&key);
        assert_eq!(cache.get(&key).unwrap().as_ref().err(), Some(&error));
        let generation = cache.ensure(&key).unwrap();
        assert!(cache.land(&key, generation, Ok(names(&["Back"]))));
        assert_eq!(held(&cache, &key), Some(vec!["Back".to_string()]));
    }

    #[test]
    fn two_spellings_of_a_path_and_two_keys_are_kept_apart_and_nothing_is_evicted() {
        let mut cache = QueryCache::new();
        let spellings = ["/lib", "/lib/", "/lib/.", "/Lib", ""];
        let mut generations = Vec::new();
        for root in spellings {
            let key = courses(root);
            let generation = cache.ensure(&key).expect("each spelling is its own key");
            generations.push(generation);
            assert!(cache.land(&key, generation, Ok(names(&[root]))));
        }
        // invalidating one leaves the others as they were
        cache.invalidate(&courses("/lib"));
        assert!(cache.is_stale(&courses("/lib")));
        for root in &spellings[1..] {
            assert!(!cache.is_stale(&courses(root)), "{root:?}");
            assert_eq!(held(&cache, &courses(root)), Some(vec![root.to_string()]));
        }
        // the same root under another read is another key
        let other = QueryKey::Library {
            root: "/lib".into(),
        };
        assert!(cache.ensure(&other).is_some());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "land: a ArborDb value cannot answer a Courses key")]
    fn a_value_of_another_variant_than_its_key_is_refused_with_both_names() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let generation = cache.ensure(&key).unwrap();
        cache.land(&key, generation, Ok(QueryValue::ArborDb(())));
    }

    /// A value of each variant, by the variant's name: every read the cache has a key for.
    fn sample_value(variant: &str) -> QueryValue {
        use serde_json::{from_value, json};
        match variant {
            "ArborDb" => QueryValue::ArborDb(()),
            "Courses" => QueryValue::Courses(vec![]),
            "Library" => QueryValue::Library(LibraryShow::Absent),
            "KnowledgeSettings" => QueryValue::KnowledgeSettings(from_value(json!({})).unwrap()),
            "Digests" => QueryValue::Digests(vec![]),
            "Markdown" => QueryValue::Markdown(String::new()),
            "StudyJson" => QueryValue::StudyJson(from_value(json!({})).unwrap()),
            "StudyArtifactStale" => QueryValue::StudyArtifactStale(false),
            "ReadingState" => QueryValue::ReadingState(BTreeMap::new()),
            "CourseMeta" => QueryValue::CourseMeta(BTreeMap::new()),
            "FlashcardProgress" => QueryValue::FlashcardProgress(ProgressFile::default()),
            "QuizProgress" => QueryValue::QuizProgress(ProgressFile::default()),
            "StudyToday" => QueryValue::StudyToday(
                from_value(json!({
                    "courses": [],
                    "weak_topics": [],
                    "quiz_accuracy": {
                        "this_week": {"correct": 0, "total": 0},
                        "last_week": {"correct": 0, "total": 0}
                    },
                    "next_exam": null
                }))
                .unwrap(),
            ),
            "StudyPlanStatus" => QueryValue::StudyPlanStatus(PlanStatus {
                done: 0,
                total: 0,
                tasks: vec![],
            }),
            "StudyProgress" => QueryValue::StudyProgress(StudyProgress::Queued),
            "PlanUpdate" => QueryValue::PlanUpdate(UpdatePlan::default()),
            "Jobs" => QueryValue::Jobs(vec![]),
            "JobEvents" => QueryValue::JobEvents(vec![]),
            "ChatThreads" => QueryValue::ChatThreads(vec![]),
            "ChatThread" => QueryValue::ChatThread(vec![]),
            "Settings" => QueryValue::Settings(Settings::default()),
            "ProviderSecretStatus" => QueryValue::ProviderSecretStatus(String::new()),
            "Search" => QueryValue::Search(vec![]),
            "Auth" => QueryValue::Auth(AuthStatus {
                authenticated: true,
                reason: String::new(),
                docs_url: String::new(),
            }),
            "ProviderUsage" => QueryValue::ProviderUsage(
                from_value(json!({"checked_at": "", "windows": []})).unwrap(),
            ),
            "Models" => QueryValue::Models(ModelList { models: vec![] }),
            "Providers" => QueryValue::Providers(vec![]),
            "UsageSummary" => QueryValue::UsageSummary(vec![]),
            "Sync" => QueryValue::Sync(from_value(json!({"shared": false})).unwrap()),
            "SyncStates" => QueryValue::SyncStates(vec![]),
            "SyncConflict" => QueryValue::SyncConflict(
                from_value(json!({
                    "strategy": "merge", "upstream": "u", "branch": "b", "files": []
                }))
                .unwrap(),
            ),
            other => panic!("no sample value for the key {other}: add one"),
        }
    }

    /// The pair of every key and its own value is taken, and a value of any other key is not:
    /// the keys come from the list, so a read added to it is tried here too.
    #[test]
    fn every_key_takes_the_value_of_its_own_variant_and_no_other() {
        let keys = QueryKey::samples();
        assert_eq!(keys.len(), READ_FUNCTIONS.len());
        let variants: BTreeSet<&str> = keys.iter().map(QueryKey::variant).collect();
        assert_eq!(variants.len(), keys.len(), "a variant is listed twice");
        for key in &keys {
            for other in &keys {
                let value = sample_value(other.variant());
                assert_eq!(value.variant(), other.variant());
                assert_eq!(
                    key.accepts(&value),
                    key.variant() == other.variant(),
                    "{} key, {} value",
                    key.variant(),
                    other.variant()
                );
            }
            // the pair lands
            let mut cache = QueryCache::new();
            let generation = cache.ensure(key).unwrap();
            assert!(
                cache.land(key, generation, Ok(sample_value(key.variant()))),
                "{}",
                key.variant()
            );
            assert_eq!(
                cache.get(key).unwrap().as_ref().unwrap().variant(),
                key.variant()
            );
        }
    }

    #[test]
    fn a_failed_refresh_puts_its_error_in_place_of_the_last_answer() {
        let mut cache = QueryCache::new();
        let key = courses("/lib");
        let generation = cache.ensure(&key).unwrap();
        assert!(cache.land(&key, generation, Ok(names(&["Kept"]))));
        cache.invalidate(&key);
        assert_eq!(held(&cache, &key), Some(vec!["Kept".to_string()]));
        let generation = cache.ensure(&key).unwrap();
        let error = ApiError::io("disk");
        assert!(cache.land(&key, generation, Err(error.clone())));
        assert_eq!(cache.get(&key).unwrap().as_ref().err(), Some(&error));
    }

    /// The arguments an api function takes, by the name of its function: the fields of its
    /// `…Args` struct, read from the api's source.
    fn argument_names(function: &str) -> Vec<String> {
        let name: String = function
            .split('_')
            .map(|word| {
                let (first, rest) = word.split_at(1);
                format!("{}{rest}", first.to_uppercase())
            })
            .collect::<String>()
            + "Args";
        let api = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src/api");
        for entry in std::fs::read_dir(api).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
            let Some(start) = text.find(&format!("pub struct {name} {{")) else {
                continue;
            };
            let body = &text[start..];
            let body = &body[..body.find("\n}").unwrap()];
            return body
                .lines()
                .map(str::trim)
                .filter_map(|line| line.strip_prefix("pub "))
                .filter_map(|line| line.split_once(':'))
                .map(|(field, _)| field.trim().to_string())
                .collect();
        }
        Vec::new()
    }

    /// A key carries every argument of its function but those listed at the list of reads.
    #[test]
    fn a_key_leaves_out_only_the_arguments_that_do_not_change_the_question() {
        const LEFT_OUT: &[(&str, &[&str])] = &[
            ("study_today", &["now"]),
            ("check_auth", &["force"]),
            ("read_provider_usage", &["force"]),
            ("study_progress", &["id", "result", "write_id"]),
        ];
        let mut found = 0;
        for (function, kept) in KEY_ARGUMENTS {
            let takes = argument_names(function);
            found += usize::from(!takes.is_empty());
            let left: BTreeSet<&str> = takes
                .iter()
                .map(String::as_str)
                .filter(|field| !kept.contains(field))
                .collect();
            let said: BTreeSet<&str> = LEFT_OUT
                .iter()
                .filter(|(name, _)| name == function)
                .flat_map(|(_, fields)| fields.iter().copied())
                .collect();
            assert_eq!(left, said, "the key of {function}");
            for field in *kept {
                assert!(
                    takes.iter().any(|taken| taken == field),
                    "the key of {function} has {field}, which the function does not take"
                );
            }
        }
        // the scan reads the structs: most reads take arguments
        assert!(found >= 25, "{found} argument structs found");
        assert_eq!(argument_names("study_progress").len(), 8);
    }

    /// Every api function is a read here, with a key, or is listed below as one that is not. A
    /// function added to the api is in neither list until someone decides which.
    #[test]
    fn every_api_function_is_a_read_with_a_key_or_listed_as_not_one() {
        // Writes and actions: each changes a file or the world, or starts work.
        const NOT_READS: &[&str] = &[
            "open_folder",
            "init_knowledge_repo",
            "start_folder_watch",
            "create_course",
            "save_knowledge_settings",
            "set_course_meta",
            "import_sources",
            "classify_import",
            "replace_lecture",
            "split_source",
            "keep_progress",
            "apply_auto_names",
            "rename_lecture",
            "write_reading_state",
            "write_flashcard_progress",
            "write_quiz_progress",
            "append_card",
            "study_plan_toggle",
            "study_plan",
            "flush_grades",
            "start_update",
            "start_study_job",
            "cancel_job",
            "cancel_all_jobs",
            "start_chat",
            "create_chat_thread",
            "append_chat_thread_lines",
            "rename_chat_thread",
            "set_chat_thread_mode",
            "delete_chat_thread",
            "delete_all_chat_threads",
            "start_dictation",
            "stop_dictation",
            "cancel_dictation",
            "open_privacy_settings",
            "save_settings",
            "set_provider_secret",
            "clear_provider_secret",
            "reindex_knowledge",
            "sync_set_remote",
            "sync_set_shared",
            "sync_now",
            "sync_resolve",
            "sync_continue",
            "sync_abort",
            "create_shared_library",
            "join_library",
            "library_set_members",
            "library_set_provider",
            "anki",
        ];
        let table: BTreeSet<&str> = arbor_core::api::FUNCTIONS.iter().map(|f| f.name).collect();
        let reads: BTreeSet<&str> = READ_FUNCTIONS.iter().copied().collect();
        let not_reads: BTreeSet<&str> = NOT_READS.iter().copied().collect();
        assert_eq!(reads.len(), READ_FUNCTIONS.len(), "a read is listed twice");
        assert_eq!(
            not_reads.len(),
            NOT_READS.len(),
            "a non-read is listed twice"
        );
        assert_eq!(reads.intersection(&not_reads).count(), 0);
        let decided: BTreeSet<&str> = reads.union(&not_reads).copied().collect();
        let missing: Vec<_> = table.difference(&decided).collect();
        let unknown: Vec<_> = decided.difference(&table).collect();
        assert!(
            missing.is_empty() && unknown.is_empty(),
            "api functions with no decision: {missing:?}; decided but not in the api: {unknown:?}"
        );
        // a key names its function
        assert_eq!(courses("/x").function(), "list_courses");
        assert_eq!(QueryKey::Settings {}.function(), "get_settings");
        assert_eq!(
            QueryKey::StudyProgress {
                root: "/x".into(),
                course: "Bio".into(),
                action: "stats".into(),
                digest: None,
                heading: None
            }
            .function(),
            "study_progress"
        );
    }
}
