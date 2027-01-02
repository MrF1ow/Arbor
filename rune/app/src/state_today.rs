//! P5 state and actions for Today, First run, Sidebar library/class management,
//! U5.5 job-finished refresh (O4 per-library Today), and U5.9 serialized library switching.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use arbor_core::api::courses::{CourseMetas, ReadCourseMetaArgs, SetCourseMetaArgs};
use arbor_core::api::digests::{DigestInfo, ListDigestsArgs, ReadReadingStateArgs, ReadingEntry};
use arbor_core::api::jobs::ListJobsArgs;
use arbor_core::api::library::{
    CreateCourseArgs, InitArborDbArgs, InitKnowledgeRepoArgs, LibraryShow, LibraryShowArgs,
    ListCoursesArgs, StartFolderWatchArgs,
};
use arbor_core::api::study::StudyTodayArgs;
use arbor_core::api::sync::JoinLibraryArgs;
use arbor_core::settings::{KnowledgeKind, KnowledgeRootEntry, Settings};
use arbor_core::SaveSettingsArgs;
use rune::TextEdit;

use crate::cache::{QueryKey, QueryValue};
use crate::route::{ClassTab, Route};
use crate::state::{configured_roots, LiveJob, State, ToastAction, ToastVariant};
use crate::today_model::{
    continue_reading, format_today_now, library_name_for_root, merge_today, review_order,
    ContinueItem, ContinueSource, TodaySummary, CONTINUE_READING_LIMIT,
};

/// Default timeout for a serialized library switch (U5.9, matching `desktop/src/lib/queries/active-root.ts`).
pub const LIBRARY_SWITCH_TIMEOUT_SECS: f64 = 15.0;

/// Flush-grades wait when switching libraries or starting review.
pub const FLUSH_GRADES_WAIT: Duration = Duration::from_secs(3);

/// Inline "+ Add class" form state (used in Sidebar and First run).
pub struct AddClassState {
    pub open: bool,
    pub needs_focus: bool,
    pub input: TextEdit,
    pub error: Option<String>,
    pub busy: bool,
}

impl Default for AddClassState {
    fn default() -> Self {
        Self {
            open: false,
            needs_focus: false,
            input: TextEdit::new(""),
            error: None,
            busy: false,
        }
    }
}

impl AddClassState {
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.needs_focus = true;
        self.input = TextEdit::new("");
        self.error = None;
        self.busy = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.needs_focus = false;
        self.input = TextEdit::new("");
        self.error = None;
        self.busy = false;
    }
}

/// "Join a shared library" modal state (First run + Settings).
pub struct JoinLibraryDialogState {
    pub open: bool,
    pub needs_focus: bool,
    pub url: TextEdit,
    pub dest: TextEdit,
    pub error: Option<String>,
    pub busy: bool,
}

impl Default for JoinLibraryDialogState {
    fn default() -> Self {
        Self {
            open: false,
            needs_focus: false,
            url: TextEdit::new(""),
            dest: TextEdit::new(""),
            error: None,
            busy: false,
        }
    }
}

impl JoinLibraryDialogState {
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.needs_focus = true;
        self.url = TextEdit::new("");
        self.dest = TextEdit::new("");
        self.error = None;
        self.busy = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.needs_focus = false;
        self.url = TextEdit::new("");
        self.dest = TextEdit::new("");
        self.error = None;
        self.busy = false;
    }
}

/// Serialized library-switch coordinator (U5.9).
///
/// At most one switch runs at a time; requests that arrive while a switch is in progress queue
/// behind it (coalescing duplicate back-to-back targets) and each switch is bounded by
/// `timeout_secs` (15 s by default).
#[derive(Clone, Debug)]
pub struct LibrarySwitchCoordinator {
    pub in_flight: Option<String>,
    pub queue: VecDeque<String>,
    pub timeout_secs: f64,
    pub history: Vec<String>,
}

impl Default for LibrarySwitchCoordinator {
    fn default() -> Self {
        Self {
            in_flight: None,
            queue: VecDeque::new(),
            timeout_secs: LIBRARY_SWITCH_TIMEOUT_SECS,
            history: Vec::new(),
        }
    }
}

impl State {
    /// Formatted date shown under the Today heading (`"Thursday, Nov 7"`).
    pub fn today_date_label(&self) -> String {
        self.today_date_override
            .clone()
            .unwrap_or_else(format_today_now)
    }

    /// Configured libraries from current settings.
    pub fn configured_roots(&self) -> Vec<KnowledgeRootEntry> {
        self.settings
            .as_ref()
            .map(configured_roots)
            .unwrap_or_default()
    }

    /// Retries reading settings after a startup read error (U1.1).
    pub fn retry_load_settings(&mut self) {
        self.settings_error = None;
        self.load_initial_settings();
    }

    /// Ensures `StudyToday`, `CourseMeta`, `ReadingState`, `Library`, and `Digests` are loaded in
    /// `QueryCache` for every configured library root whose cache entry is missing or stale.
    ///
    /// Fresh entries are untouched (no redundant backend calls), which enforces O4: invalidating
    /// library A's `StudyToday` re-fetches A and not B.
    pub fn ensure_today_loaded(&mut self) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let roots = self.configured_roots();
        for entry in &roots {
            let root = entry.path.clone();

            // 1. Courses
            let courses_key = QueryKey::Courses { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&courses_key) {
                let res = backend
                    .list_courses(ListCoursesArgs { root: root.clone() })
                    .map(QueryValue::Courses);
                self.cache.land(&courses_key, gen, res);
            }

            // 2. StudyToday
            let today_key = QueryKey::StudyToday { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&today_key) {
                let res = backend
                    .study_today(StudyTodayArgs {
                        root: root.clone(),
                        now: None,
                    })
                    .map(QueryValue::StudyToday);
                self.cache.land(&today_key, gen, res);
            }

            // 3. CourseMeta (icons/colors/exam dates)
            let meta_key = QueryKey::CourseMeta { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&meta_key) {
                let res = backend
                    .read_course_meta(ReadCourseMetaArgs { root: root.clone() })
                    .map(QueryValue::CourseMeta);
                self.cache.land(&meta_key, gen, res);
            }

            // 4. Library role/info (shared viewer check)
            let lib_key = QueryKey::Library { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&lib_key) {
                let res = backend
                    .library_show(LibraryShowArgs { root: root.clone() })
                    .map(QueryValue::Library);
                self.cache.land(&lib_key, gen, res);
            }

            // 5. ReadingState + per-course Digests (Continue reading)
            let reading_key = QueryKey::ReadingState { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&reading_key) {
                let res = backend
                    .read_reading_state(ReadReadingStateArgs { root: root.clone() })
                    .map(QueryValue::ReadingState);
                self.cache.land(&reading_key, gen, res);
            }

            let courses = self.cached_courses_for_root(&root);
            for course in courses {
                let digests_key = QueryKey::Digests {
                    root: root.clone(),
                    course: course.clone(),
                };
                if let Some(gen) = self.cache.ensure(&digests_key) {
                    let res = backend
                        .list_digests(ListDigestsArgs {
                            root: root.clone(),
                            course: course.clone(),
                        })
                        .map(QueryValue::Digests);
                    self.cache.land(&digests_key, gen, res);
                }
            }
        }
        self.sync_courses_by_root_from_cache();
    }

    /// Loads local filesystem metadata synchronously and dispatches `study_today` calls to
    /// background threads so live window startup never blocks on Python worker setup.
    pub fn ensure_today_loaded_async(&mut self) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let roots = self.configured_roots();
        for entry in &roots {
            let root = entry.path.clone();

            let courses_key = QueryKey::Courses { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&courses_key) {
                let res = backend
                    .list_courses(ListCoursesArgs { root: root.clone() })
                    .map(QueryValue::Courses);
                self.cache.land(&courses_key, gen, res);
            }

            let today_key = QueryKey::StudyToday { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&today_key) {
                let backend_bg = std::sync::Arc::clone(&backend);
                let pending_bg = std::sync::Arc::clone(&self.pending_today_results);
                let main_thread_bg = std::sync::Arc::clone(&self.main_thread);
                let root_bg = root.clone();
                std::thread::spawn(move || {
                    let res = backend_bg
                        .study_today(StudyTodayArgs {
                            root: root_bg.clone(),
                            now: None,
                        })
                        .map(QueryValue::StudyToday);
                    if let Ok(mut guard) = pending_bg.lock() {
                        guard.push((root_bg, gen, res));
                    }
                    main_thread_bg.wake();
                });
            }

            let meta_key = QueryKey::CourseMeta { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&meta_key) {
                let res = backend
                    .read_course_meta(ReadCourseMetaArgs { root: root.clone() })
                    .map(QueryValue::CourseMeta);
                self.cache.land(&meta_key, gen, res);
            }

            let lib_key = QueryKey::Library { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&lib_key) {
                let res = backend
                    .library_show(LibraryShowArgs { root: root.clone() })
                    .map(QueryValue::Library);
                self.cache.land(&lib_key, gen, res);
            }

            let reading_key = QueryKey::ReadingState { root: root.clone() };
            if let Some(gen) = self.cache.ensure(&reading_key) {
                let res = backend
                    .read_reading_state(ReadReadingStateArgs { root: root.clone() })
                    .map(QueryValue::ReadingState);
                self.cache.land(&reading_key, gen, res);
            }

            let courses = self.cached_courses_for_root(&root);
            for course in courses {
                let digests_key = QueryKey::Digests {
                    root: root.clone(),
                    course: course.clone(),
                };
                if let Some(gen) = self.cache.ensure(&digests_key) {
                    let res = backend
                        .list_digests(ListDigestsArgs {
                            root: root.clone(),
                            course: course.clone(),
                        })
                        .map(QueryValue::Digests);
                    self.cache.land(&digests_key, gen, res);
                }
            }
        }
        self.sync_courses_by_root_from_cache();
    }

    /// Rebuilds `self.courses_by_root` from cached `Courses` entries and current settings.
    pub fn sync_courses_by_root_from_cache(&mut self) {
        let roots = self.configured_roots();
        let mut out = Vec::with_capacity(roots.len());
        for entry in &roots {
            let courses = self.cached_courses_for_root(&entry.path);
            out.push((entry.path.clone(), entry.name.clone(), courses));
        }
        self.courses_by_root = out;
    }

    pub fn cached_courses_for_root(&self, root: &str) -> Vec<String> {
        let key = QueryKey::Courses {
            root: root.to_string(),
        };
        if let Some(Ok(QueryValue::Courses(list))) = self.cache.get(&key) {
            return list.clone();
        }
        self.courses_by_root
            .iter()
            .find(|(r, _, _)| r == root)
            .map(|(_, _, c)| c.clone())
            .unwrap_or_default()
    }

    pub fn cached_course_meta(&self, root: &str) -> Option<&CourseMetas> {
        let key = QueryKey::CourseMeta {
            root: root.to_string(),
        };
        match self.cache.get(&key) {
            Some(Ok(QueryValue::CourseMeta(meta))) => Some(meta),
            _ => None,
        }
    }

    pub fn is_viewer_of_root(&self, root: &str) -> bool {
        let key = QueryKey::Library {
            root: root.to_string(),
        };
        matches!(
            self.cache.get(&key),
            Some(Ok(QueryValue::Library(LibraryShow::Present(info)))) if info.role == "viewer"
        )
    }

    /// Merged Today summary across every configured library root (from `QueryCache`).
    pub fn today_summary(&self) -> TodaySummary {
        let roots = self.configured_roots();
        let mut pairs: Vec<(&str, Result<&arbor_core::api::study::StudyToday, &str>)> =
            Vec::with_capacity(roots.len());
        for entry in &roots {
            let key = QueryKey::StudyToday {
                root: entry.path.clone(),
            };
            match self.cache.get(&key) {
                Some(Ok(QueryValue::StudyToday(data))) => {
                    pairs.push((entry.path.as_str(), Ok(data)));
                }
                Some(Err(err)) => {
                    pairs.push((entry.path.as_str(), Err(err.message.as_str())));
                }
                _ => {}
            }
        }
        merge_today(&pairs)
    }

    /// Library names whose `StudyToday` query is still loading with no cached value yet.
    pub fn loading_today_library_names(&self) -> Vec<String> {
        let roots = self.configured_roots();
        roots
            .iter()
            .filter(|entry| {
                let key = QueryKey::StudyToday {
                    root: entry.path.clone(),
                };
                self.cache.is_loading(&key)
            })
            .map(|entry| library_name_for_root(&entry.path, &roots))
            .collect()
    }

    /// Due card count for a specific `(root, course)` from cached `StudyToday`.
    pub fn due_count_for_course(&self, root: &str, course: &str) -> usize {
        let key = QueryKey::StudyToday {
            root: root.to_string(),
        };
        let Some(Ok(QueryValue::StudyToday(today))) = self.cache.get(&key) else {
            return 0;
        };
        today
            .courses
            .iter()
            .find(|c| c.course == course)
            .map(|c| c.due_ids.len())
            .unwrap_or(0)
    }

    /// Total due cards across all configured libraries (shown as Today badge in sidebar).
    pub fn total_due_count(&self) -> usize {
        self.today_summary()
            .courses
            .iter()
            .map(|c| c.due_ids.len())
            .sum()
    }

    /// Up to 4 lectures to continue reading across all configured libraries.
    pub fn continue_reading_items(&self) -> Vec<ContinueItem> {
        let roots = self.configured_roots();
        let empty_reading = BTreeMap::<String, ReadingEntry>::new();
        let empty_digests: Vec<DigestInfo> = Vec::new();

        struct OwnedContinueSource {
            root: String,
            course: String,
            digests: Vec<DigestInfo>,
            reading: BTreeMap<String, ReadingEntry>,
        }
        let mut owned: Vec<OwnedContinueSource> = Vec::new();
        for entry in &roots {
            let reading = match self.cache.get(&QueryKey::ReadingState {
                root: entry.path.clone(),
            }) {
                Some(Ok(QueryValue::ReadingState(map))) => map.clone(),
                _ => empty_reading.clone(),
            };
            let courses = self.cached_courses_for_root(&entry.path);
            for course in courses {
                let digests = match self.cache.get(&QueryKey::Digests {
                    root: entry.path.clone(),
                    course: course.clone(),
                }) {
                    Some(Ok(QueryValue::Digests(list))) => list.clone(),
                    _ => empty_digests.clone(),
                };
                owned.push(OwnedContinueSource {
                    root: entry.path.clone(),
                    course,
                    digests,
                    reading: reading.clone(),
                });
            }
        }
        let sources: Vec<ContinueSource<'_>> = owned
            .iter()
            .map(|s| ContinueSource {
                root: s.root.as_str(),
                course: s.course.as_str(),
                digests: s.digests.as_slice(),
                reading: &s.reading,
            })
            .collect();
        continue_reading(&sources, CONTINUE_READING_LIMIT)
    }

    /// U2.8 "Start review": flush grades, refresh every library's Today, pick the top class in
    /// `review_order`, switch active library if needed, and navigate to its Cards tab with
    /// `new_deck: true`.
    pub fn start_review(&mut self) {
        if self.review_starting {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.review_starting = true;
        let _ = backend.flush_grades(FLUSH_GRADES_WAIT);

        let roots = self.configured_roots();
        for entry in &roots {
            let key = QueryKey::StudyToday {
                root: entry.path.clone(),
            };
            self.cache.invalidate(&key);
            if let Some(gen) = self.cache.ensure(&key) {
                let res = backend
                    .study_today(StudyTodayArgs {
                        root: entry.path.clone(),
                        now: None,
                    })
                    .map(QueryValue::StudyToday);
                self.cache.land(&key, gen, res);
            }
        }

        let summary = self.today_summary();
        let ordered = review_order(&summary.courses);
        self.review_starting = false;

        let Some(first) = ordered.first() else {
            return;
        };
        if self.active_root_path().as_deref() != Some(first.root.as_str()) {
            let _ = self.switch_active_root(&first.root);
        }
        self.navigate(Route::Class {
            root: first.root.clone(),
            course: first.course.clone(),
            tab: ClassTab::Cards {
                card: None,
                new_deck: true,
            },
            tick: Vec::new(),
        });
    }

    /// U5.5 Job-finished refresh (and O4 per-library Today invalidation):
    /// invalidates jobs, job events, Today, reading state, courses, and (when `course` is given)
    /// that course's study queries — strictly scoped to `root` so other libraries' Today caches
    /// stay fresh and are NOT re-fetched.
    pub fn invalidate_after_job_finished(&mut self, root: &str, course: Option<&str>) {
        self.cache.invalidate_matching(|key| match key {
            QueryKey::Jobs { root: r, .. }
            | QueryKey::JobEvents { root: r, .. }
            | QueryKey::StudyToday { root: r }
            | QueryKey::ReadingState { root: r }
            | QueryKey::Courses { root: r }
            | QueryKey::CourseMeta { root: r } => r == root,
            QueryKey::Digests { root: r, course: c }
            | QueryKey::StudyJson {
                root: r, course: c, ..
            }
            | QueryKey::FlashcardProgress { root: r, course: c }
            | QueryKey::QuizProgress { root: r, course: c }
            | QueryKey::StudyPlanStatus { root: r, course: c }
            | QueryKey::StudyProgress {
                root: r, course: c, ..
            }
            | QueryKey::StudyArtifactStale {
                root: r, course: c, ..
            } => r == root && course.is_none_or(|target| c == target),
            QueryKey::Markdown {
                root: r,
                relative_path,
            } => {
                r == root
                    && course.is_none_or(|target| relative_path.starts_with(&format!("{target}/")))
            }
            _ => false,
        });
        // Also ensure StudyToday is marked stale even if it hadn't been cached yet.
        self.cache.invalidate(&QueryKey::StudyToday {
            root: root.to_string(),
        });
    }

    /// Invalidates file-dependent queries for `root` when `FilesChanged` arrives for the active
    /// library (matching `desktop/src/lib/events.tsx` `handleFilesChanged`).
    pub fn handle_files_changed(&mut self, root: &str) {
        if self.active_root_path().as_deref() != Some(root) {
            return;
        }
        self.cache.invalidate_matching(|key| match key {
            QueryKey::Library { root: r }
            | QueryKey::Courses { root: r }
            | QueryKey::Digests { root: r, .. }
            | QueryKey::Markdown { root: r, .. }
            | QueryKey::CourseMeta { root: r } => r == root,
            _ => false,
        });
        self.ensure_today_loaded();
    }

    /// U5.9 Serialized library switching:
    /// - Serializes through `self.library_switch.queue` (coalescing duplicate back-to-back targets).
    /// - Bounds execution to `library_switch.timeout_secs` (15 s default).
    /// - Flushes grades (3 s), resets job state, saves `active_root` + `knowledge_root`, starts
    ///   folder watch (best-effort; warns on failure), and refreshes settings.
    ///
    /// Returns `Ok(true)` if switched, `Ok(false)` if already active, or `Err(msg)` on failure or
    /// timeout.
    pub fn switch_active_root(&mut self, root: &str) -> Result<bool, String> {
        if self.library_switch.in_flight.is_some() {
            if self.library_switch.queue.back().map(String::as_str) != Some(root) {
                self.library_switch.queue.push_back(root.to_string());
            }
            return Ok(false);
        }

        let mut current = root.to_string();
        let mut last_result;
        loop {
            self.library_switch.in_flight = Some(current.clone());
            last_result = self.run_one_library_switch(&current);
            self.library_switch.in_flight = None;
            if let Some(next) = self.library_switch.queue.pop_front() {
                current = next;
            } else {
                break;
            }
        }
        last_result
    }

    fn run_one_library_switch(&mut self, root: &str) -> Result<bool, String> {
        let Some(backend) = self.backend.clone() else {
            return Err("Backend is not available".to_string());
        };
        let started = Instant::now();
        let limit = Duration::from_secs_f64(self.library_switch.timeout_secs.max(0.001));

        let check_timeout = |started: Instant, limit: Duration| -> Result<(), String> {
            if started.elapsed() > limit {
                Err(format!(
                    "Switching libraries timed out after {}s.",
                    limit.as_secs()
                ))
            } else {
                Ok(())
            }
        };

        let settings = backend.get_settings().map_err(|e| e.message)?;
        check_timeout(started, limit)?;

        let current_active = settings
            .active_root
            .as_deref()
            .or(settings.knowledge_root.as_deref());
        if current_active == Some(root) {
            self.settings = Some(settings);
            return Ok(false);
        }

        let _ = backend.flush_grades(FLUSH_GRADES_WAIT);
        check_timeout(started, limit)?;

        self.reset_job_state_for_switch();

        let loaded = settings.clone();
        let mut next = settings;
        next.active_root = Some(root.to_string());
        next.knowledge_root = Some(root.to_string());
        backend
            .save_settings(SaveSettingsArgs {
                loaded,
                edited: next.clone(),
            })
            .map_err(|e| e.message)?;
        check_timeout(started, limit)?;

        if let Err(err) = backend.start_folder_watch(StartFolderWatchArgs {
            root: root.to_string(),
        }) {
            self.push_toast(
                ToastVariant::Warning,
                format!(
                    "Switched library, but could not start watching its folder for changes: {}",
                    err.message
                ),
                None,
            );
        }

        self.settings = Some(next);
        self.restore_live_jobs_for_root(root);
        self.library_switch.history.push(root.to_string());
        self.cache.invalidate(&QueryKey::Settings {});
        self.handle_files_changed(root);
        Ok(true)
    }

    fn reset_job_state_for_switch(&mut self) {
        self.live_jobs.clear();
        self.standing_failure = None;
        self.pending_file_count = 0;
        self.last_finished_at = None;
    }

    fn restore_live_jobs_for_root(&mut self, root: &str) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Ok(jobs) = backend.list_jobs(ListJobsArgs {
            root: root.to_string(),
            limit: Some(20),
        }) else {
            return;
        };
        for job in jobs {
            if matches!(job.status.as_str(), "running" | "queued")
                && !self.live_jobs.iter().any(|existing| existing.id == job.id)
            {
                self.live_jobs.push(LiveJob {
                    id: job.id,
                    root: root.to_string(),
                    course: job.course,
                    kind: job.trigger_kind,
                    queued: job.status == "queued",
                    step: None,
                    completed: None,
                    total: None,
                });
            }
        }
    }

    /// Activates a newly chosen Knowledge folder (First run "Choose folder…" / status pill):
    /// flushes grades, resets jobs, initializes git repo (best-effort), adds to `knowledge_roots`,
    /// saves settings, initializes Arbor DB, starts folder watch, and navigates to the first class
    /// (Overview) or to `Route::Welcome { add_class: true, root: Some(picked) }` if empty.
    pub fn activate_knowledge_root(&mut self, picked: &str) -> Result<(), String> {
        let Some(backend) = self.backend.clone() else {
            return Err("Backend is not available".to_string());
        };
        let trimmed = picked.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("Choose a folder first.".to_string());
        }
        let picked = trimmed.to_string();

        let _ = backend.flush_grades(FLUSH_GRADES_WAIT);
        self.reset_job_state_for_switch();

        let loaded = backend
            .get_settings()
            .ok()
            .or_else(|| self.settings.clone())
            .unwrap_or_else(default_empty_settings);
        let mut settings = loaded.clone();

        let mut roots = configured_roots(&settings);
        if !roots.iter().any(|r| r.path == picked) {
            let name = Path::new(&picked)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Knowledge")
                .to_string();
            roots.push(KnowledgeRootEntry {
                path: picked.clone(),
                kind: KnowledgeKind::Personal,
                name,
                worker_id: None,
                extra: Default::default(),
            });
        }
        settings.knowledge_roots = roots;
        settings.active_root = Some(picked.clone());
        settings.knowledge_root = Some(picked.clone());

        match backend.init_knowledge_repo(InitKnowledgeRepoArgs {
            path: picked.clone(),
        }) {
            Ok(true) => self.push_log(format!("Initialized git repository in {picked}")),
            Ok(false) => {}
            Err(err) => self.push_log(format!("Could not initialize git: {}", err.message)),
        }

        backend
            .save_settings(SaveSettingsArgs {
                loaded,
                edited: settings.clone(),
            })
            .map_err(|e| e.message)?;
        self.settings = Some(settings);
        self.settings_error = None;

        if let Err(err) = backend.init_arbor_db(InitArborDbArgs {
            root: picked.clone(),
        }) {
            self.push_log(format!(
                "Could not initialize library database: {}",
                err.message
            ));
        }
        if let Err(err) = backend.start_folder_watch(StartFolderWatchArgs {
            root: picked.clone(),
        }) {
            self.push_toast(
                ToastVariant::Warning,
                format!("Could not start watching folder: {}", err.message),
                None,
            );
        }

        self.cache.invalidate(&QueryKey::Courses {
            root: picked.clone(),
        });
        self.cache.invalidate(&QueryKey::StudyToday {
            root: picked.clone(),
        });
        self.ensure_today_loaded();

        let courses = self.cached_courses_for_root(&picked);
        if let Some(first) = courses.first() {
            self.navigate(Route::Class {
                root: picked,
                course: first.clone(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            });
        } else {
            self.welcome_add_class.open_fresh();
            self.navigate(Route::Welcome {
                add_class: true,
                root: Some(picked),
            });
        }
        Ok(())
    }

    /// Creates a class folder in `root`, refreshes courses/Today, and navigates to its Overview.
    pub fn create_course_in(&mut self, root: &str, name: &str) -> Result<String, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Enter a class name.".to_string());
        }
        let Some(backend) = self.backend.clone() else {
            return Err("Backend is not available".to_string());
        };
        let created = backend
            .create_course(CreateCourseArgs {
                root: root.to_string(),
                name: trimmed.to_string(),
            })
            .map_err(|e| e.message)?;

        self.cache.invalidate(&QueryKey::Courses {
            root: root.to_string(),
        });
        self.cache.invalidate(&QueryKey::StudyToday {
            root: root.to_string(),
        });
        self.ensure_today_loaded();

        self.navigate(Route::Class {
            root: root.to_string(),
            course: created.clone(),
            tab: ClassTab::Overview,
            tick: Vec::new(),
        });
        Ok(created)
    }

    /// Submits the sidebar inline "+ Add class" form (U3.6.2).
    pub fn submit_sidebar_add_class(&mut self) {
        let name = self.sidebar_add_class.input.text.clone();
        if name.trim().is_empty() {
            self.sidebar_add_class.close();
            return;
        }
        let Some(root) = self.active_root_path() else {
            self.sidebar_add_class.error = Some("Choose a Knowledge folder first.".to_string());
            return;
        };
        self.sidebar_add_class.busy = true;
        match self.create_course_in(&root, &name) {
            Ok(_) => {
                self.sidebar_add_class.close();
            }
            Err(msg) => {
                self.sidebar_add_class.busy = false;
                self.sidebar_add_class.error = Some(msg);
            }
        }
    }

    /// Submits the First run "Add a class" form (U2.9).
    pub fn submit_welcome_add_class(&mut self, root: &str) {
        let name = self.welcome_add_class.input.text.clone();
        self.welcome_add_class.busy = true;
        match self.create_course_in(root, &name) {
            Ok(_) => {
                self.welcome_add_class.close();
            }
            Err(msg) => {
                self.welcome_add_class.busy = false;
                self.welcome_add_class.error = Some(msg);
            }
        }
    }

    /// Joins a shared library via URL + destination folder (U2.9, `LibraryJoinDialog`).
    pub fn submit_join_shared_library(&mut self) {
        let url = self.join_dialog.url.text.trim().to_string();
        let dest = self.join_dialog.dest.text.trim().to_string();
        if url.is_empty() || dest.is_empty() {
            self.join_dialog.error = Some("Enter a URL and choose a folder.".to_string());
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.join_dialog.error = Some("Backend is not available.".to_string());
            return;
        };
        self.join_dialog.busy = true;
        self.join_dialog.error = None;
        let joined = match backend.join_library(JoinLibraryArgs { url, dest }) {
            Ok(joined) => joined,
            Err(err) => {
                self.join_dialog.busy = false;
                self.join_dialog.error = Some(err.message);
                return;
            }
        };

        let loaded = backend
            .get_settings()
            .ok()
            .or_else(|| self.settings.clone())
            .unwrap_or_else(default_empty_settings);
        let mut settings = loaded.clone();
        let mut roots = configured_roots(&settings);
        if let Some(existing) = roots.iter_mut().find(|r| r.path == joined.path) {
            existing.kind = KnowledgeKind::Shared;
            existing.name = joined.name.clone();
        } else {
            roots.push(KnowledgeRootEntry {
                path: joined.path.clone(),
                kind: KnowledgeKind::Shared,
                name: joined.name.clone(),
                worker_id: None,
                extra: Default::default(),
            });
        }
        settings.knowledge_roots = roots;
        if let Err(err) = backend.save_settings(SaveSettingsArgs {
            loaded,
            edited: settings.clone(),
        }) {
            self.join_dialog.busy = false;
            self.join_dialog.error = Some(err.message);
            return;
        }
        self.settings = Some(settings);

        let switched = match self.switch_active_root(&joined.path) {
            Ok(switched) => switched,
            Err(msg) => {
                self.join_dialog.busy = false;
                self.join_dialog.error = Some(msg);
                return;
            }
        };
        if !switched {
            let _ = backend.init_arbor_db(InitArborDbArgs {
                root: joined.path.clone(),
            });
            let _ = backend.start_folder_watch(StartFolderWatchArgs {
                root: joined.path.clone(),
            });
            self.handle_files_changed(&joined.path);
        }

        self.join_dialog.close();
        self.push_toast(ToastVariant::Info, "Joined library.", None);
        self.navigate(Route::Today);
    }

    /// Removes a library from Arbor's settings (leaves its folder on disk; U2.2).
    pub fn confirm_remove_library(&mut self) {
        let Some(target) = self.remove_library_target.take() else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(mut settings) = backend
            .get_settings()
            .ok()
            .or_else(|| self.settings.clone())
        else {
            return;
        };
        let loaded = settings.clone();
        let all_before = configured_roots(&settings);
        let label = library_name_for_root(&target.path, &all_before);
        let was_active = settings
            .active_root
            .as_deref()
            .or(settings.knowledge_root.as_deref())
            == Some(target.path.as_str());

        let remaining: Vec<KnowledgeRootEntry> = all_before
            .into_iter()
            .filter(|e| e.path != target.path)
            .collect();
        let next_root = remaining.first().map(|e| e.path.clone());

        if was_active {
            if let Some(ref next) = next_root {
                if let Err(msg) = self.switch_active_root(next) {
                    self.push_toast(ToastVariant::Error, msg, None);
                    return;
                }
                if let Ok(refreshed) = backend.get_settings() {
                    settings = refreshed;
                } else if let Some(ref refreshed) = self.settings {
                    settings = refreshed.clone();
                }
            } else {
                let _ = backend.flush_grades(FLUSH_GRADES_WAIT);
                self.reset_job_state_for_switch();
                settings.active_root = None;
                settings.knowledge_root = None;
            }
        }

        let loaded_for_save = if was_active && next_root.is_some() {
            settings.clone()
        } else {
            loaded
        };
        let remaining_after: Vec<KnowledgeRootEntry> = configured_roots(&settings)
            .into_iter()
            .filter(|e| e.path != target.path)
            .collect();
        settings.knowledge_roots = remaining_after;
        if let Some(ref next) = next_root {
            if settings.active_root.as_deref() == Some(target.path.as_str()) {
                settings.active_root = Some(next.clone());
                settings.knowledge_root = Some(next.clone());
            }
        }
        match backend.save_settings(SaveSettingsArgs {
            loaded: loaded_for_save,
            edited: settings.clone(),
        }) {
            Ok(()) => {
                self.settings = Some(settings);
                self.cache.invalidate_matching(|key| match key {
                    QueryKey::StudyToday { root }
                    | QueryKey::Courses { root }
                    | QueryKey::CourseMeta { root }
                    | QueryKey::Library { root }
                    | QueryKey::ReadingState { root }
                    | QueryKey::Digests { root, .. } => root == &target.path,
                    _ => false,
                });
                self.sync_courses_by_root_from_cache();
                self.push_toast(
                    ToastVariant::Info,
                    format!("Removed {label}. Its folder is still on disk."),
                    None,
                );
                if was_active {
                    self.navigate(Route::Today);
                }
            }
            Err(err) => {
                self.push_toast(ToastVariant::Error, err.message, Some(ToastAction::ViewLog));
            }
        }
    }

    /// Updates a course's icon and color metadata via `set_course_meta` (U2.2).
    pub fn update_course_icon_and_color(
        &mut self,
        root: &str,
        course: &str,
        icon: Option<String>,
        color: Option<String>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let key = QueryKey::CourseMeta {
            root: root.to_string(),
        };
        match backend.set_course_meta(SetCourseMetaArgs {
            root: root.to_string(),
            course: course.to_string(),
            icon,
            color,
            exam_date: None,
            units: None,
        }) {
            Ok(metas) => {
                self.cache.invalidate(&key);
                if let Some(gen) = self.cache.ensure(&key) {
                    self.cache
                        .land(&key, gen, Ok(QueryValue::CourseMeta(metas)));
                }
            }
            Err(err) => {
                self.push_toast(ToastVariant::Error, err.message, None);
            }
        }
    }
}

fn default_empty_settings() -> Settings {
    Settings::default()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use arbor_core::api::courses::{CourseMeta, CourseMetas};
    use arbor_core::api::library::LibraryShow;
    use arbor_core::api::study::{
        Accuracy, NextExam, PlanProgress, QuizAccuracy, StudyToday, TodayCourse,
    };
    use arbor_core::api::sync::JoinedLibrary;
    use arbor_core::events::{CoreEvent, JobId, JobStatus};
    use arbor_core::settings::{Appearance, KnowledgeKind, KnowledgeRootEntry, Settings};
    use arbor_core::ApiError;

    use crate::api_support::library;
    use crate::backend::{Backend, CoreBackend, FakeBackend};
    use crate::cache::QueryKey;
    use crate::core_support::Setup;
    use crate::keymap::ShellShortcut;
    use crate::route::{ClassTab, Route};
    use crate::runtime::{AppEventSink, UiMainThread};
    use crate::state::{LiveJob, State, ToastVariant};
    use crate::ui_state::{UiState, UiStateStore};

    use super::*;

    fn call_count(fake: &FakeBackend, name: &str) -> usize {
        fake.calls().iter().filter(|c| c.function == name).count()
    }

    fn settings_with_roots(roots: Vec<(&str, &str, KnowledgeKind)>) -> Settings {
        let entries: Vec<KnowledgeRootEntry> = roots
            .iter()
            .map(|(path, name, kind)| KnowledgeRootEntry {
                path: (*path).into(),
                kind: *kind,
                name: (*name).into(),
                worker_id: None,
                extra: Default::default(),
            })
            .collect();
        let active = entries.first().map(|e| e.path.clone());
        Settings {
            appearance: Appearance::Light,
            knowledge_root: active.clone(),
            active_root: active,
            knowledge_roots: entries,
            ..Settings::default()
        }
    }

    fn state_with_fake(fake: Arc<FakeBackend>) -> State {
        State::with_backend(
            fake,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        )
    }

    #[test]
    fn u1_1_settings_error_shows_retry_and_recovers_to_today_or_first_run() {
        let fake = Arc::new(FakeBackend::new());
        let fail_first = Arc::new(Mutex::new(true));
        let fail_flag = Arc::clone(&fail_first);
        fake.given(|a| {
            a.get_settings.answers(move |_| {
                let mut f = fail_flag.lock().unwrap();
                if *f {
                    *f = false;
                    Err(ApiError::io("settings.json: corrupt"))
                } else {
                    Ok(Settings::default())
                }
            });
        });

        let mut state = state_with_fake(fake);
        assert_eq!(
            state.settings_error.as_deref(),
            Some("settings.json: corrupt")
        );
        assert!(state.settings.is_none());

        // Clicking Retry re-reads settings and recovers to First run (empty roots).
        state.retry_load_settings();
        assert!(state.settings_error.is_none());
        assert!(state.settings.is_some());
        assert!(state.configured_roots().is_empty());
        assert_eq!(state.route, Route::Today);
    }

    #[test]
    fn u2_8_today_start_review_flushes_refreshes_and_opens_nearest_exam_cards() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![("/lib", "Personal", KnowledgeKind::Personal)]);
        let today_calls = Arc::new(Mutex::new(0usize));
        let tc = Arc::clone(&today_calls);

        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses
                .returns(Ok(vec!["Chemistry".into(), "Biology".into()]));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.list_digests.returns(Ok(Vec::new()));
            a.study_today.answers(move |_| {
                *tc.lock().unwrap() += 1;
                Ok(StudyToday {
                    courses: vec![
                        TodayCourse {
                            course: "Chemistry".into(),
                            digest_count: 3,
                            due_ids: vec!["c1".into(), "c2".into(), "c3".into()],
                            deck_count: 10,
                            mastered: 2,
                            mastery: Some(0.2),
                            exam_date: Some("2026-12-01".into()),
                            days_to_exam: Some(20),
                            plan: None,
                            error: None,
                        },
                        TodayCourse {
                            course: "Biology".into(),
                            digest_count: 4,
                            due_ids: vec!["b1".into()],
                            deck_count: 8,
                            mastered: 4,
                            mastery: Some(0.5),
                            exam_date: Some("2026-11-10".into()),
                            days_to_exam: Some(3),
                            plan: Some(PlanProgress { done: 2, total: 5 }),
                            error: None,
                        },
                    ],
                    weak_topics: Vec::new(),
                    quiz_accuracy: QuizAccuracy {
                        this_week: Accuracy {
                            correct: 9,
                            total: 10,
                        },
                        last_week: Accuracy {
                            correct: 7,
                            total: 10,
                        },
                    },
                    next_exam: Some(NextExam {
                        course: "Biology".into(),
                        exam_date: "2026-11-10".into(),
                        days_to_exam: 3,
                    }),
                })
            });
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        assert_eq!(state.total_due_count(), 4);
        assert_eq!(*today_calls.lock().unwrap(), 1);

        state.start_review();
        assert_eq!(call_count(&fake, "flush_grades"), 1);
        assert_eq!(*today_calls.lock().unwrap(), 2);
        // Nearest exam (Biology, 3 days) wins over more due cards (Chemistry, 20 days).
        assert_eq!(
            state.route,
            Route::Class {
                root: "/lib".into(),
                course: "Biology".into(),
                tab: ClassTab::Cards {
                    card: None,
                    new_deck: true,
                },
                tick: Vec::new(),
            }
        );
    }

    #[test]
    fn u2_9_first_run_choose_folder_add_class_and_join_shared_library() {
        let fake = Arc::new(FakeBackend::new());
        let stored_settings = Arc::new(Mutex::new(Settings::default()));
        let s_get = Arc::clone(&stored_settings);
        let s_save = Arc::clone(&stored_settings);
        fake.given(|a| {
            a.get_settings
                .answers(move |_| Ok(s_get.lock().unwrap().clone()));
            a.init_knowledge_repo.returns(Ok(true));
            a.save_settings.answers(move |args| {
                *s_save.lock().unwrap() = args.edited;
                Ok(())
            });
            a.init_arbor_db.returns(Ok(()));
            a.start_folder_watch.returns(Ok(()));
            a.list_courses.returns(Ok(Vec::new()));
            a.study_today.returns(Ok(StudyToday {
                courses: Vec::new(),
                weak_topics: Vec::new(),
                quiz_accuracy: QuizAccuracy {
                    this_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                    last_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                },
                next_exam: None,
            }));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.create_course.answers(|args| Ok(args.name));
            a.join_library.answers(|args| {
                Ok(JoinedLibrary {
                    path: args.dest,
                    name: "Bio Group".into(),
                    kind: "shared".into(),
                    created_by: "alice".into(),
                    members: Vec::new(),
                })
            });
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        assert!(state.configured_roots().is_empty());

        // Step 1: choose empty folder -> routes to Welcome { add_class: true }
        state.activate_knowledge_root("/scratch/Notes").unwrap();
        assert_eq!(
            state.route,
            Route::Welcome {
                add_class: true,
                root: Some("/scratch/Notes".into()),
            }
        );
        assert_eq!(call_count(&fake, "init_knowledge_repo"), 1);
        assert_eq!(call_count(&fake, "init_arbor_db"), 1);
        assert_eq!(call_count(&fake, "start_folder_watch"), 1);

        // Step 2: submit empty class name -> inline validation error
        state.welcome_add_class.input = TextEdit::new("   ");
        state.submit_welcome_add_class("/scratch/Notes");
        assert!(state.welcome_add_class.error.is_some());

        // Step 2b: submit valid class name -> navigates to Overview
        state.welcome_add_class.input = TextEdit::new("Biology 101");
        state.submit_welcome_add_class("/scratch/Notes");
        assert_eq!(
            state.route,
            Route::Class {
                root: "/scratch/Notes".into(),
                course: "Biology 101".into(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            }
        );

        // Join shared library modal
        state.join_dialog.open_fresh();
        state.join_dialog.url = TextEdit::new("https://github.com/org/bio-notes.git");
        state.join_dialog.dest = TextEdit::new("/scratch/SharedBio");
        state.submit_join_shared_library();
        assert!(!state.join_dialog.open);
        assert_eq!(call_count(&fake, "join_library"), 1);
        assert_eq!(state.configured_roots().len(), 2);
    }

    #[test]
    fn u2_2_sidebar_add_class_remove_library_and_icon_picker() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![
            ("/lib/a", "Personal", KnowledgeKind::Personal),
            ("/lib/b", "Shared", KnowledgeKind::Shared),
        ]);
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(vec!["Biology".into()]));
            a.study_today.returns(Ok(StudyToday {
                courses: Vec::new(),
                weak_topics: Vec::new(),
                quiz_accuracy: QuizAccuracy {
                    this_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                    last_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                },
                next_exam: None,
            }));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.list_digests.returns(Ok(Vec::new()));
            a.save_settings.returns(Ok(()));
            a.start_folder_watch.returns(Ok(()));
            a.set_course_meta.answers(|args| {
                let mut m = CourseMetas::new();
                m.insert(
                    args.course,
                    CourseMeta {
                        icon: args.icon,
                        color: args.color,
                        exam_date: None,
                        units: None,
                        extra: Default::default(),
                    },
                );
                Ok(m)
            });
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        assert_eq!(state.configured_roots().len(), 2);

        // Update icon/color via popover action
        state.update_course_icon_and_color(
            "/lib/a",
            "Biology",
            Some("dna".into()),
            Some("olive".into()),
        );
        let metas = state.cached_course_meta("/lib/a").unwrap();
        assert_eq!(metas["Biology"].icon.as_deref(), Some("dna"));
        assert_eq!(metas["Biology"].color.as_deref(), Some("olive"));

        // Remove active library /lib/a -> switches active root to /lib/b and keeps settings clean
        let first = state.configured_roots()[0].clone();
        state.remove_library_target = Some(first);
        state.confirm_remove_library();
        assert!(state.remove_library_target.is_none());
        assert_eq!(state.configured_roots().len(), 1);
        assert_eq!(state.active_root_path().as_deref(), Some("/lib/b"));
    }

    #[test]
    fn u3_6_2_add_class_enter_creates_and_esc_closes() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![("/lib", "Personal", KnowledgeKind::Personal)]);
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(Vec::new()));
            a.study_today.returns(Ok(StudyToday {
                courses: Vec::new(),
                weak_topics: Vec::new(),
                quiz_accuracy: QuizAccuracy {
                    this_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                    last_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                },
                next_exam: None,
            }));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.create_course.answers(|args| Ok(args.name));
        });

        let mut state = state_with_fake(fake);
        state.sidebar_add_class.open_fresh();
        assert!(state.sidebar_add_class.open);

        // Esc closes without creating
        assert!(state.apply_shortcut(ShellShortcut::Escape));
        assert!(!state.sidebar_add_class.open);

        // Open again, submit blank -> closes quietly (U3.6.2 / U2.2)
        state.sidebar_add_class.open_fresh();
        state.sidebar_add_class.input = TextEdit::new("   ");
        state.submit_sidebar_add_class();
        assert!(!state.sidebar_add_class.open);

        // Open again, submit valid name -> creates course and navigates to Overview
        state.sidebar_add_class.open_fresh();
        state.sidebar_add_class.input = TextEdit::new("Physics 101");
        state.submit_sidebar_add_class();
        assert!(!state.sidebar_add_class.open);
        assert_eq!(
            state.route,
            Route::Class {
                root: "/lib".into(),
                course: "Physics 101".into(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            }
        );
    }

    #[test]
    fn u3_6_7_dialogs_close_on_esc() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![("/lib", "Personal", KnowledgeKind::Personal)]);
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(Vec::new()));
            a.study_today.returns(Ok(StudyToday {
                courses: Vec::new(),
                weak_topics: Vec::new(),
                quiz_accuracy: QuizAccuracy {
                    this_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                    last_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                },
                next_exam: None,
            }));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
        });

        let mut state = state_with_fake(fake);
        let entry = state.configured_roots()[0].clone();

        state.remove_library_target = Some(entry);
        assert!(state.modal_open());
        assert!(state.apply_shortcut(ShellShortcut::Escape));
        assert!(state.remove_library_target.is_none());

        state.join_dialog.open_fresh();
        assert!(state.modal_open());
        assert!(state.apply_shortcut(ShellShortcut::Escape));
        assert!(!state.join_dialog.open);

        state.icon_picker_target = Some(("/lib".into(), "Biology".into()));
        assert!(state.modal_open());
        assert!(state.apply_shortcut(ShellShortcut::Escape));
        assert!(state.icon_picker_target.is_none());
    }

    #[test]
    fn u5_5_job_finished_refreshes_only_owning_library_today() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![
            ("/lib/a", "Lib A", KnowledgeKind::Personal),
            ("/lib/b", "Lib B", KnowledgeKind::Personal),
        ]);
        let counts: Arc<Mutex<BTreeMap<String, usize>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let counts_c = Arc::clone(&counts);

        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(vec!["Course1".into()]));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.list_digests.returns(Ok(Vec::new()));
            a.study_today.answers(move |args| {
                *counts_c.lock().unwrap().entry(args.root).or_insert(0) += 1;
                Ok(StudyToday {
                    courses: Vec::new(),
                    weak_topics: Vec::new(),
                    quiz_accuracy: QuizAccuracy {
                        this_week: Accuracy {
                            correct: 0,
                            total: 0,
                        },
                        last_week: Accuracy {
                            correct: 0,
                            total: 0,
                        },
                    },
                    next_exam: None,
                })
            });
        });

        let mut state = state_with_fake(fake);
        assert_eq!(counts.lock().unwrap().get("/lib/a"), Some(&1));
        assert_eq!(counts.lock().unwrap().get("/lib/b"), Some(&1));

        // Job finishes in /lib/a: only /lib/a's StudyToday refetches, never /lib/b's!
        state.apply_event(CoreEvent::JobFinished {
            job: JobId("j-1".into()),
            status: JobStatus::Succeeded,
            summary: "Updated".into(),
            operation: "update".into(),
            root: PathBuf::from("/lib/a"),
            course: Some("Course1".into()),
        });

        assert_eq!(counts.lock().unwrap().get("/lib/a"), Some(&2));
        assert_eq!(counts.lock().unwrap().get("/lib/b"), Some(&1));
    }

    #[test]
    fn u5_9_library_switch_serializes_flushes_resets_jobs_and_warns_on_watch_error() {
        let fake = Arc::new(FakeBackend::new());
        let settings = settings_with_roots(vec![
            ("/lib/a", "Lib A", KnowledgeKind::Personal),
            ("/lib/b", "Lib B", KnowledgeKind::Personal),
        ]);
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(Vec::new()));
            a.study_today.returns(Ok(StudyToday {
                courses: Vec::new(),
                weak_topics: Vec::new(),
                quiz_accuracy: QuizAccuracy {
                    this_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                    last_week: Accuracy {
                        correct: 0,
                        total: 0,
                    },
                },
                next_exam: None,
            }));
            a.read_course_meta.returns(Ok(CourseMetas::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.save_settings.returns(Ok(()));
            a.start_folder_watch
                .returns(Err(ApiError::io("watcher unavailable")));
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        state.live_jobs.push(LiveJob {
            id: "old".into(),
            root: "/lib/a".into(),
            course: None,
            kind: "update".into(),
            queued: false,
            step: None,
            completed: None,
            total: None,
        });
        state.pending_file_count = 4;

        // Switching to the already-active root is a no-op
        assert!(!state.switch_active_root("/lib/a").unwrap());
        assert_eq!(call_count(&fake, "flush_grades"), 0);

        // Switching to /lib/b flushes grades, resets jobs, saves settings, warns on watch error
        assert!(state.switch_active_root("/lib/b").unwrap());
        assert_eq!(call_count(&fake, "flush_grades"), 1);
        assert_eq!(call_count(&fake, "save_settings"), 1);
        assert!(state.live_jobs.is_empty());
        assert_eq!(state.pending_file_count, 0);
        assert_eq!(state.active_root_path().as_deref(), Some("/lib/b"));
        assert!(state.toasts.iter().any(
            |t| t.variant == ToastVariant::Warning && t.message.contains("watching its folder")
        ));
    }

    #[test]
    fn o4_core_backend_job_finished_in_library_a_refreshes_only_a_today() {
        let run = Setup::new().start();
        let root_a = library(&run, "lib-a").display().to_string();
        let root_b = library(&run, "lib-b").display().to_string();
        let backend = Arc::new(CoreBackend::new(Arc::clone(&run.core)));

        let initial = backend.get_settings().unwrap();
        let mut configured = initial.clone();
        configured.knowledge_roots = vec![
            KnowledgeRootEntry {
                path: root_a.clone(),
                kind: KnowledgeKind::Personal,
                name: "Lib A".into(),
                worker_id: None,
                extra: Default::default(),
            },
            KnowledgeRootEntry {
                path: root_b.clone(),
                kind: KnowledgeKind::Personal,
                name: "Lib B".into(),
                worker_id: None,
                extra: Default::default(),
            },
        ];
        configured.active_root = Some(root_a.clone());
        configured.knowledge_root = Some(root_a.clone());
        backend
            .save_settings(SaveSettingsArgs {
                loaded: initial,
                edited: configured,
            })
            .unwrap();

        let mut state = State::with_backend(
            backend.clone(),
            Some(Arc::clone(&run.core)),
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        );

        let key_a = QueryKey::StudyToday {
            root: root_a.clone(),
        };
        let key_b = QueryKey::StudyToday {
            root: root_b.clone(),
        };
        assert!(!state.cache.is_stale(&key_a));
        assert!(!state.cache.is_stale(&key_b));
        assert!(state.today_summary().courses.is_empty());

        // Create a new course on disk in both A and B behind the cache's back.
        backend
            .create_course(CreateCourseArgs {
                root: root_a.clone(),
                name: "Biology A".into(),
            })
            .unwrap();
        backend
            .create_course(CreateCourseArgs {
                root: root_b.clone(),
                name: "Physics B".into(),
            })
            .unwrap();

        // A job finishes in library A: A's cache (Courses + StudyToday) refreshes and sees
        // Biology A; B's cached Courses + StudyToday are untouched (do NOT refetch Physics B).
        state.apply_event(CoreEvent::JobFinished {
            job: JobId("job-a".into()),
            status: JobStatus::Succeeded,
            summary: "Updated".into(),
            operation: "update".into(),
            root: PathBuf::from(&root_a),
            course: Some("Biology A".into()),
        });

        assert!(
            state
                .cached_courses_for_root(&root_a)
                .contains(&"Biology A".to_string()),
            "library A must refresh after JobFinished in A"
        );
        assert!(
            !state
                .cached_courses_for_root(&root_b)
                .contains(&"Physics B".to_string()),
            "library B must NOT refresh after JobFinished in A"
        );
    }

    #[test]
    fn core_backend_first_run_choose_folder_and_create_course_on_scratch_library() {
        let run = Setup::new().start();
        let scratch_dir = run.scratch.dir.path().join("first-run-empty-scratch");
        std::fs::create_dir_all(&scratch_dir).unwrap();
        let scratch = scratch_dir.display().to_string();
        let backend = Arc::new(CoreBackend::new(Arc::clone(&run.core)));

        let mut state = State::with_backend(
            backend,
            Some(Arc::clone(&run.core)),
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        );
        assert!(state.configured_roots().is_empty());

        state.activate_knowledge_root(&scratch).unwrap();
        assert_eq!(state.active_root_path().as_deref(), Some(scratch.as_str()));
        assert_eq!(
            state.route,
            Route::Welcome {
                add_class: true,
                root: Some(scratch.clone()),
            }
        );

        let created = state.create_course_in(&scratch, "Linear Algebra").unwrap();
        assert_eq!(created, "Linear Algebra");
        assert!(state
            .cached_courses_for_root(&scratch)
            .contains(&"Linear Algebra".to_string()));
        assert_eq!(
            state.route,
            Route::Class {
                root: scratch,
                course: "Linear Algebra".into(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            }
        );
    }
}
