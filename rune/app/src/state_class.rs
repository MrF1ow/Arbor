//! P7 state of the class workspace: background calls, lecture rows, ticks, rename, the voice
//! prompt and the Overview (U2.10 to U2.14, U2.18).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use arbor_core::api::chat::{ListChatThreadsArgs, ReadChatThreadArgs};
use arbor_core::api::courses::{ReadCourseMetaArgs, SetCourseMetaArgs};
use arbor_core::api::digests::{
    DigestInfo, ListDigestsArgs, ReadMarkdownArgs, ReadReadingStateArgs, ReadStudyJsonArgs,
    StudyArtifactStaleArgs,
};
use arbor_core::api::jobs::{GetJobEventsArgs, ListJobsArgs};
use arbor_core::api::lectures::RenameLectureArgs;
use arbor_core::api::library::LibraryShowArgs;
use arbor_core::api::providers::ReadProviderUsageArgs;
use arbor_core::api::study::{
    PlanStatus, ProgressOverview, Recommendation, StudyPlanArgs, StudyPlanStatusArgs,
    StudyPlanToggleArgs, StudyProgress, StudyProgressArgs, StudyStats,
};
use arbor_core::ApiError;
use chrono::{Datelike, Local, NaiveDate};
use rune::{TextEdit, Tx};

use crate::backend::{provider_and_model, Backend};
use crate::cache::{QueryKey, QueryValue};
use crate::lectures::{
    build_lecture_rows, build_voice_prompt, pick_read_target, to_course_digest, LectureFilter,
    UnitRows,
};
use crate::route::{AskParams, ClassTab, Route};
use crate::state::{State, ToastVariant};
use crate::theme::SIDEBAR_WIDTH;
use crate::today_model::course_display_name;

pub const VIEWER_WRITE_REASON: &str =
    "Your role on this library is viewer. An owner can change it in Settings → Library.";
pub const CHATS_WIDTH: f32 = 260.0;
const ASK_TITLE_FROM: f32 = 760.0;
pub const SELECT_MODEL: &str = "Select a model in Settings.";
pub const RENAME_MAX_CHARS: usize = 120;
pub const LECTURE_COLUMN_WIDTH: f32 = 340.0;
/// Below these widths the lecture column becomes a sheet.
const READ_SHEET_BELOW: f32 = 960.0;
const SHEET_BELOW: f32 = 704.0;
const GRADES_FLUSH: std::time::Duration = std::time::Duration::from_secs(3);

/// What a background call does to the state once it has answered.
type Landing = Box<dyn FnOnce(&mut State) + Send>;
pub type Landings = Arc<Mutex<Vec<Landing>>>;
type ClassKey = (String, String);

pub struct RenameDialog {
    pub root: String,
    pub course: String,
    pub digest: String,
    pub old_title: String,
    pub title: TextEdit,
    pub needs_focus: bool,
    pub busy: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct WorkspaceState {
    /// Ticked lectures by library and class, in the order they were ticked.
    ticked: HashMap<ClassKey, Vec<String>>,
    /// The filter chip, and the class it was set in: another class starts from All.
    filter: Option<(ClassKey, LectureFilter)>,
    pub sheet_open: bool,
    /// The lecture whose "…" menu is open.
    pub row_menu: Option<String>,
    pub rename: Option<RenameDialog>,
    pub notes_closed: bool,
    /// The month the open exam calendar shows.
    pub exam_calendar: Option<NaiveDate>,
    pub exam_error: bool,
    pub plan_busy: bool,
    pub plan_status: Option<(ClassKey, String)>,
    pub voice_busy: bool,
    /// Text for the clipboard, which only a frame's `Tx` can write.
    pub pending_copy: Option<String>,
}

pub fn progress_key(root: &str, course: &str, action: &str) -> QueryKey {
    QueryKey::StudyProgress {
        root: root.into(),
        course: course.into(),
        action: action.into(),
        digest: None,
        heading: None,
    }
}

pub fn digests_key(root: &str, course: &str) -> QueryKey {
    QueryKey::Digests {
        root: root.into(),
        course: course.into(),
    }
}

/// Asks the backend what `key` names. Blocks, so it is not for the UI thread.
fn read_query(backend: &dyn Backend, key: QueryKey) -> Result<QueryValue, ApiError> {
    use QueryValue as V;
    match key {
        QueryKey::Digests { root, course } => backend
            .list_digests(ListDigestsArgs { root, course })
            .map(V::Digests),
        QueryKey::ReadingState { root } => backend
            .read_reading_state(ReadReadingStateArgs { root })
            .map(V::ReadingState),
        QueryKey::Library { root } => backend
            .library_show(LibraryShowArgs { root })
            .map(V::Library),
        QueryKey::CourseMeta { root } => backend
            .read_course_meta(ReadCourseMetaArgs { root })
            .map(V::CourseMeta),
        QueryKey::StudyPlanStatus { root, course } => backend
            .study_plan_status(StudyPlanStatusArgs { root, course })
            .map(V::StudyPlanStatus),
        QueryKey::StudyProgress {
            root,
            course,
            action,
            digest,
            heading,
        } => {
            if action == "overview" {
                backend.flush_grades(GRADES_FLUSH);
            }
            backend
                .study_progress(StudyProgressArgs {
                    root,
                    course,
                    action,
                    id: None,
                    result: None,
                    digest,
                    heading,
                    write_id: None,
                })
                .map(V::StudyProgress)
        }
        QueryKey::Markdown {
            root,
            relative_path,
        } => backend
            .read_markdown(ReadMarkdownArgs {
                root,
                relative_path,
            })
            .map(V::Markdown),
        QueryKey::Jobs { root, limit } => {
            backend.list_jobs(ListJobsArgs { root, limit }).map(V::Jobs)
        }
        QueryKey::JobEvents { root, job_id } => backend
            .get_job_events(GetJobEventsArgs { root, job_id })
            .map(V::JobEvents),
        QueryKey::ProviderUsage { provider } => backend
            .read_provider_usage(ReadProviderUsageArgs {
                provider,
                force: None,
            })
            .map(V::ProviderUsage),
        QueryKey::ChatThreads { root, course } => backend
            .list_chat_threads(ListChatThreadsArgs { root, course })
            .map(V::ChatThreads),
        QueryKey::ChatThread {
            root,
            course,
            thread,
        } => backend
            .read_chat_thread(ReadChatThreadArgs {
                root,
                course,
                thread,
            })
            .map(V::ChatThread),
        QueryKey::StudyJson { root, course, file } => backend
            .read_study_json(ReadStudyJsonArgs { root, course, file })
            .map(V::StudyJson),
        QueryKey::StudyArtifactStale {
            root,
            course,
            skill,
        } => backend
            .study_artifact_stale(StudyArtifactStaleArgs {
                root,
                course,
                skill,
            })
            .map(V::StudyArtifactStale),
        other => unreachable!("{} is not fetched here", other.variant()),
    }
}

impl State {
    /// Runs `work` off the UI thread and hands its answer to `land` on a later frame. With no
    /// Core (scenes and `FakeBackend` tests) both run at once, so a frame is deterministic.
    pub fn background<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&dyn Backend) -> T + Send + 'static,
        land: impl FnOnce(&mut State, T) + Send + 'static,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.core.is_none() {
            let answer = work(backend.as_ref());
            land(self, answer);
            return;
        }
        let landings = Arc::clone(&self.landings);
        let main_thread = Arc::clone(&self.main_thread);
        std::thread::spawn(move || {
            let answer = work(backend.as_ref());
            if let Ok(mut queue) = landings.lock() {
                queue.push(Box::new(move |s| land(s, answer)));
            }
            main_thread.wake();
        });
    }

    /// Applies the answers that came since the last frame.
    pub fn drain_landings(&mut self) -> bool {
        let landed: Vec<Landing> = self
            .landings
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        let any = !landed.is_empty();
        for land in landed {
            land(self);
        }
        any
    }

    pub fn fetch(&mut self, key: QueryKey) {
        let Some(generation) = self.cache.ensure(&key) else {
            return;
        };
        let asked = key.clone();
        self.background(
            move |backend| read_query(backend, asked),
            move |s, result| {
                if s.cache.land(&key, generation, result) {
                    s.query_landed(&key);
                }
            },
        );
    }

    fn query_landed(&mut self, key: &QueryKey) {
        match key {
            // the log's lines up to now are in the answer
            QueryKey::JobEvents { job_id, .. } => {
                self.jobs.live_lines.remove(job_id);
            }
            QueryKey::ChatThreads { .. } | QueryKey::ChatThread { .. } => self.ask_landed(key),
            // the Scope column and the selected job's log need the rows first
            QueryKey::Jobs { .. } => self.ensure_route_data(),
            // Read had no lecture to open while the list was on its way
            QueryKey::Digests { root, course } if self.core.is_some() => {
                if let Route::Class {
                    root: open_root,
                    course: open_course,
                    tab: ClassTab::Read { digest, .. },
                    ..
                } = self.route.clone()
                {
                    if *root == open_root && *course == open_course {
                        self.ensure_read_data(&open_root, &open_course, digest.as_deref(), None);
                    }
                }
            }
            _ => {}
        }
    }

    /// Fetches whatever the open screen shows that is missing or stale.
    pub fn ensure_route_data(&mut self) {
        match self.route.clone() {
            Route::Class {
                root, course, tab, ..
            } => {
                self.fetch(digests_key(&root, &course));
                self.fetch(QueryKey::ReadingState { root: root.clone() });
                self.fetch(QueryKey::Library { root: root.clone() });
                self.fetch(QueryKey::CourseMeta { root: root.clone() });
                self.fetch(progress_key(&root, &course, "digest-stats"));
                if tab == ClassTab::Overview {
                    self.fetch(progress_key(&root, &course, "overview"));
                    self.fetch(progress_key(&root, &course, "stats"));
                    self.fetch(QueryKey::StudyPlanStatus {
                        root: root.clone(),
                        course: course.clone(),
                    });
                    self.fetch(QueryKey::Markdown {
                        root,
                        relative_path: format!("{course}/course.md"),
                    });
                } else if let ClassTab::Map { concept } = tab {
                    self.ensure_map_data(&root, &course, concept.as_deref());
                }
            }
            Route::Jobs { .. } => self.ensure_jobs_data(),
            _ => {}
        }
        self.ensure_ask_data();
    }

    // --- lectures and ticks --------------------------------------------------------------------

    /// `None` while the class's lectures are on their way.
    pub fn lecture_rows(&self, root: &str, course: &str) -> Option<Vec<UnitRows>> {
        self.cache.get(&digests_key(root, course))?;
        let empty = Default::default();
        let stats = match self.cache.get(&progress_key(root, course, "digest-stats")) {
            Some(Ok(QueryValue::StudyProgress(StudyProgress::DigestStats(stats)))) => {
                &stats.digests
            }
            _ => &empty,
        };
        let no_reading = Default::default();
        Some(build_lecture_rows(
            course,
            &self.cached_digests(root, course),
            stats,
            self.cached_reading_state(root).unwrap_or(&no_reading),
        ))
    }

    /// The ticked lectures. Once the list is known only its rows count: a ticked path no row
    /// shows could not be unticked.
    pub fn ticked(&self, root: &str, course: &str) -> Vec<String> {
        let ticked = self.workspace.ticked.get(&(root.into(), course.into()));
        let mut ticked = ticked.cloned().unwrap_or_default();
        if self.cache.get(&digests_key(root, course)).is_some() {
            let known = self.cached_digests(root, course);
            ticked.retain(|t| {
                known
                    .iter()
                    .any(|d| to_course_digest(course, &d.path) == *t)
            });
        }
        ticked
    }

    pub fn set_ticked(&mut self, root: &str, course: &str, digests: Vec<String>) {
        let digests = digests
            .iter()
            .map(|path| to_course_digest(course, path))
            .collect();
        self.workspace
            .ticked
            .insert((root.into(), course.into()), digests);
        self.reconcile_open_study_scope(root, course);
    }

    pub fn toggle_ticked(&mut self, root: &str, course: &str, digest: &str) {
        let list = self
            .workspace
            .ticked
            .entry((root.into(), course.into()))
            .or_default();
        match list.iter().position(|d| d == digest) {
            Some(at) => {
                list.remove(at);
            }
            None => list.push(digest.into()),
        }
        self.reconcile_open_study_scope(root, course);
    }

    fn reconcile_open_study_scope(&mut self, root: &str, course: &str) {
        match &self.route {
            Route::Class {
                root: r,
                course: c,
                tab: ClassTab::Cards { .. },
                ..
            } if r == root && c == course => {
                self.reconcile_cards_session(root, course, None);
            }
            Route::Class {
                root: r,
                course: c,
                tab: ClassTab::Quiz { .. },
                ..
            } if r == root && c == course => {
                self.reconcile_quiz_session(root, course, None);
            }
            _ => {}
        }
    }

    pub fn lecture_filter(&self, root: &str, course: &str) -> LectureFilter {
        match &self.workspace.filter {
            Some(((r, c), filter)) if r == root && c == course => *filter,
            _ => LectureFilter::All,
        }
    }

    pub fn set_lecture_filter(&mut self, root: &str, course: &str, filter: LectureFilter) {
        self.workspace.filter = Some(((root.into(), course.into()), filter));
    }

    pub fn open_class_tab(&mut self, root: &str, course: &str, tab: ClassTab) {
        self.navigate(Route::Class {
            root: root.into(),
            course: course.into(),
            tab,
            tick: Vec::new(),
        });
    }

    pub fn open_lecture(
        &mut self,
        root: &str,
        course: &str,
        digest: String,
        heading: Option<String>,
    ) {
        self.open_class_tab(
            root,
            course,
            ClassTab::Read {
                digest: Some(digest),
                heading,
                search: None,
            },
        );
    }

    pub fn open_class_ask(&mut self, root: &str, course: &str) {
        self.open_class_tab(root, course, ClassTab::Ask(AskParams::default()));
    }

    fn workspace_width(&self) -> f32 {
        if !self.is_mobile() && self.sidebar_visible() {
            self.window_size.0 - SIDEBAR_WIDTH
        } else {
            self.window_size.0
        }
    }

    /// Ask's class header has room for the class's title beside its tabs and its select.
    pub fn ask_header_roomy(&self) -> bool {
        let chats = if self.ui_state.state.threads_open {
            CHATS_WIDTH
        } else {
            0.0
        };
        self.workspace_width() - chats >= ASK_TITLE_FROM
    }

    /// The width Overview has beside the lecture column.
    pub fn content_width(&self) -> f32 {
        let column = if self.workspace_narrow(&ClassTab::Overview) {
            0.0
        } else {
            LECTURE_COLUMN_WIDTH
        };
        self.workspace_width() - column
    }

    /// No room for three stat cards side by side.
    pub fn content_tight(&self) -> bool {
        self.content_width() < 520.0
    }

    pub fn workspace_narrow(&self, tab: &ClassTab) -> bool {
        let below = if matches!(tab, ClassTab::Read { .. }) {
            READ_SHEET_BELOW
        } else {
            SHEET_BELOW
        };
        self.workspace_width() < below
    }

    // --- rename --------------------------------------------------------------------------------

    pub fn open_rename(&mut self, root: &str, course: &str, digest: &str, title: &str) {
        self.workspace.row_menu = None;
        self.workspace.rename = Some(RenameDialog {
            root: root.into(),
            course: course.into(),
            digest: digest.into(),
            old_title: title.into(),
            title: TextEdit::new(title),
            needs_focus: true,
            busy: false,
            error: None,
        });
    }

    pub fn save_rename(&mut self) {
        let Some(dialog) = self.workspace.rename.as_mut().filter(|d| !d.busy) else {
            return;
        };
        let title: String = dialog
            .title
            .text
            .trim()
            .chars()
            .take(RENAME_MAX_CHARS)
            .collect();
        if title.is_empty() || title == dialog.old_title {
            self.workspace.rename = None;
            return;
        }
        dialog.busy = true;
        dialog.error = None;
        let (root, course) = (dialog.root.clone(), dialog.course.clone());
        let digest = dialog.digest.clone();
        let args = RenameLectureArgs {
            root: root.clone(),
            course: course.clone(),
            digest: digest.clone(),
            title,
        };
        self.background(
            move |backend| backend.rename_lecture(args),
            move |s, result| match result {
                Ok(done) => {
                    if s.workspace
                        .rename
                        .as_ref()
                        .is_some_and(|d| d.digest == digest)
                    {
                        s.workspace.rename = None;
                    }
                    if let Some(warning) = done.warning {
                        s.push_toast(
                            ToastVariant::Warning,
                            format!("Renamed, but not committed yet: {warning}"),
                            None,
                        );
                    }
                    s.refresh_class(&root, &course);
                }
                Err(err) => match s.workspace.rename.as_mut().filter(|d| d.digest == digest) {
                    Some(dialog) => {
                        dialog.busy = false;
                        dialog.error = Some(err.message);
                    }
                    None => {
                        s.push_toast(ToastVariant::Error, err.message, None);
                    }
                },
            },
        );
    }

    /// What the Read tab opens: the lecture opened last, else the one the library remembers.
    pub fn read_target(&self, root: &str, course: &str) -> Option<String> {
        let rows = self.lecture_rows(root, course)?;
        let here = (root.to_string(), course.to_string());
        let last = self.read.last_opened_digest.get(&here);
        let listed = |d: &&String| {
            rows.iter()
                .any(|g| g.lectures.iter().any(|l| l.digest == **d))
        };
        if let Some(last) = last.filter(listed) {
            return Some(last.clone());
        }
        let none = Default::default();
        pick_read_target(&rows, self.cached_reading_state(root).unwrap_or(&none))
    }

    /// Reads a class's lectures, notes and overview again.
    pub fn refresh_class(&mut self, root: &str, course: &str) {
        let notes = format!("{course}/");
        self.cache.invalidate_matching(|key| match key {
            QueryKey::Courses { root: r }
            | QueryKey::CourseMeta { root: r }
            | QueryKey::ReadingState { root: r } => r == root,
            QueryKey::Digests { root: r, course: c }
            | QueryKey::StudyJson {
                root: r, course: c, ..
            }
            | QueryKey::StudyArtifactStale {
                root: r, course: c, ..
            }
            | QueryKey::FlashcardProgress { root: r, course: c }
            | QueryKey::QuizProgress { root: r, course: c }
            | QueryKey::StudyProgress {
                root: r, course: c, ..
            } => r == root && c == course,
            QueryKey::Markdown {
                root: r,
                relative_path,
            } => r == root && relative_path.starts_with(&notes),
            _ => false,
        });
        self.reload_open_screen();
    }

    /// The open screen's stale data, Read's document and study views included.
    pub fn reload_open_screen(&mut self) {
        match self.route.clone() {
            Route::Class {
                root,
                course,
                tab: ClassTab::Read { digest, .. },
                ..
            } => {
                self.ensure_read_data(&root, &course, digest.as_deref(), None);
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Cards { card, .. },
                ..
            } => {
                self.ensure_cards_data(&root, &course, card.as_deref(), false);
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Quiz { question },
                ..
            } => {
                self.ensure_quiz_data(&root, &course, question.as_deref());
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Map { concept },
                ..
            } => {
                self.ensure_map_data(&root, &course, concept.as_deref());
            }
            _ => {}
        }
        self.ensure_route_data();
    }

    // --- voice prompt --------------------------------------------------------------------------

    /// The ticked lectures, or every one when none is ticked.
    pub fn voice_scope(&self, root: &str, course: &str) -> Vec<DigestInfo> {
        let ticked = self.ticked(root, course);
        let mut digests = self.cached_digests(root, course);
        if !ticked.is_empty() {
            digests.retain(|d| ticked.contains(&to_course_digest(course, &d.path)));
        }
        digests
    }

    pub fn copy_voice_prompt(&mut self, root: &str, course: &str) {
        let scope = self.voice_scope(root, course);
        if scope.is_empty() || self.workspace.voice_busy {
            return;
        }
        self.workspace.voice_busy = true;
        let root = root.to_string();
        let name = course_display_name(course);
        self.background(
            move |backend| {
                scope
                    .into_iter()
                    .map(|digest| {
                        let notes = backend.read_markdown(ReadMarkdownArgs {
                            root: root.clone(),
                            relative_path: digest.path,
                        })?;
                        Ok((digest.title, notes))
                    })
                    .collect::<Result<Vec<_>, ApiError>>()
            },
            move |s, notes| {
                s.workspace.voice_busy = false;
                match notes {
                    Ok(notes) => {
                        s.workspace.pending_copy = Some(build_voice_prompt(&name, &notes));
                        s.push_toast(
                            ToastVariant::Info,
                            "Voice prompt copied. Paste it into your AI app, then start voice mode.",
                            None,
                        );
                    }
                    Err(_) => {
                        s.push_toast(
                            ToastVariant::Error,
                            "Couldn't read the lecture notes",
                            None,
                        );
                    }
                }
            },
        );
    }

    /// The part of a frame this phase needs: answers, the clipboard and focus.
    pub fn poll_class(&mut self, tx: &mut Tx) -> bool {
        let mut changed = self.drain_landings();
        if let Some(text) = self.workspace.pending_copy.take() {
            tx.copy(text);
            changed = true;
        }
        if let Some(dialog) = self.workspace.rename.as_mut().filter(|d| d.needs_focus) {
            dialog.needs_focus = false;
            tx.focus_when_shown("rename-lecture-input", true);
        }
        changed
    }

    // --- Overview ------------------------------------------------------------------------------

    pub fn class_overview(
        &self,
        root: &str,
        course: &str,
    ) -> Option<Result<&ProgressOverview, &str>> {
        match self.cache.get(&progress_key(root, course, "overview"))? {
            Ok(QueryValue::StudyProgress(StudyProgress::Overview(data))) => Some(Ok(data)),
            Ok(_) => None,
            Err(err) => Some(Err(&err.message)),
        }
    }

    pub fn class_stats(&self, root: &str, course: &str) -> Option<&StudyStats> {
        match self.cache.get(&progress_key(root, course, "stats")) {
            Some(Ok(QueryValue::StudyProgress(StudyProgress::Stats(stats)))) => Some(stats),
            _ => None,
        }
    }

    pub fn class_plan(&self, root: &str, course: &str) -> Option<&PlanStatus> {
        let key = QueryKey::StudyPlanStatus {
            root: root.into(),
            course: course.into(),
        };
        match self.cache.get(&key) {
            Some(Ok(QueryValue::StudyPlanStatus(plan))) => Some(plan),
            _ => None,
        }
    }

    pub fn course_notes(&self, root: &str, course: &str) -> Option<&str> {
        let key = QueryKey::Markdown {
            root: root.into(),
            relative_path: format!("{course}/course.md"),
        };
        match self.cache.get(&key) {
            Some(Ok(QueryValue::Markdown(text))) if !text.trim().is_empty() => Some(text),
            _ => None,
        }
    }

    /// The class's exam date. A value that is no calendar date reads as none.
    pub fn exam_date(&self, root: &str, course: &str) -> Option<NaiveDate> {
        let saved = self
            .cached_course_meta(root)?
            .get(course)?
            .exam_date
            .as_deref()?;
        NaiveDate::parse_from_str(saved, "%Y-%m-%d")
            .ok()
            .filter(|date| date.year() >= 1900)
    }

    pub fn today_date(&self) -> NaiveDate {
        self.today_override
            .unwrap_or_else(|| Local::now().date_naive())
    }

    /// Saves the exam date, or clears it.
    pub fn set_exam_date(&mut self, root: &str, course: &str, date: Option<NaiveDate>) {
        self.workspace.exam_calendar = None;
        self.workspace.exam_error = false;
        let args = SetCourseMetaArgs {
            root: root.into(),
            course: course.into(),
            icon: None,
            color: None,
            exam_date: Some(date.map_or_else(String::new, |d| d.format("%Y-%m-%d").to_string())),
            units: None,
        };
        let root = root.to_string();
        self.background(
            move |backend| backend.set_course_meta(args),
            move |s, result| match result {
                Ok(_) => {
                    s.cache
                        .invalidate(&QueryKey::CourseMeta { root: root.clone() });
                    s.cache.invalidate(&QueryKey::StudyToday { root });
                    s.ensure_route_data();
                }
                Err(err) => {
                    s.workspace.exam_error = true;
                    s.push_log(format!("Could not save the exam date: {}", err.message));
                }
            },
        );
    }

    pub fn toggle_plan_task(&mut self, root: &str, course: &str, task: &str, done: bool) {
        let args = StudyPlanToggleArgs {
            root: root.into(),
            course: course.into(),
            task: task.into(),
            done,
        };
        let key = QueryKey::StudyPlanStatus {
            root: root.into(),
            course: course.into(),
        };
        self.background(
            move |backend| backend.study_plan_toggle(args),
            move |s, result| {
                if let Err(err) = result {
                    s.push_toast(ToastVariant::Error, err.message, None);
                }
                s.cache.invalidate(&key);
                s.ensure_route_data();
            },
        );
    }

    pub fn generate_plan(&mut self, root: &str, course: &str) {
        let Some(settings) = self.settings.clone().filter(|_| !self.workspace.plan_busy) else {
            return;
        };
        let class = (root.to_string(), course.to_string());
        self.workspace.plan_busy = true;
        self.workspace.plan_status = Some((class.clone(), "Generating study plan…".into()));
        let exam_date = self
            .exam_date(root, course)
            .map(|d| d.format("%Y-%m-%d").to_string());
        let (root, course) = class.clone();
        self.background(
            move |backend| {
                let chosen = provider_and_model(&settings, &root);
                let Some(model) = chosen.model.filter(|m| !m.is_empty()) else {
                    return Err(SELECT_MODEL.to_string());
                };
                backend
                    .study_plan(StudyPlanArgs {
                        root,
                        course,
                        provider: Some(chosen.provider),
                        model,
                        exam_date,
                    })
                    .map(|_| ())
                    .map_err(|err| err.message)
            },
            move |s, result| {
                s.workspace.plan_busy = false;
                let key = QueryKey::StudyPlanStatus {
                    root: class.0.clone(),
                    course: class.1.clone(),
                };
                s.workspace.plan_status = result.err().map(|message| (class, message));
                s.cache.invalidate(&key);
                s.ensure_route_data();
            },
        );
    }

    /// A recommendation's label and note, or `None` for a lecture that has been read since the
    /// overview was made.
    pub fn recommendation(
        &self,
        root: &str,
        course: &str,
        item: &Recommendation,
    ) -> Option<(String, Option<String>)> {
        if item.kind == "due_cards" {
            let cards = item.count.filter(|n| *n > 0);
            let note =
                cards.map(|n| format!("{} min", crate::today_model::review_minutes(n as usize)));
            return Some((item.label.clone(), note));
        }
        let Some(digest) = item
            .digest
            .as_deref()
            .filter(|_| item.kind == "unreviewed_digest")
        else {
            return Some((item.label.clone(), None));
        };
        let wanted = to_course_digest(course, digest);
        let label = self
            .cached_digests(root, course)
            .iter()
            .find(|d| to_course_digest(course, &d.path) == wanted)
            .map_or_else(|| item.label.clone(), |d| format!("Read {}", d.title));
        let note = match self.cached_reading_state(root).map(|r| r.get(&wanted)) {
            Some(Some(entry)) if entry.read => return None,
            Some(Some(entry)) => Some(format!("{}% read", (entry.fraction * 100.0).round())),
            Some(None) => Some("New".into()),
            None => None,
        };
        Some((label, note))
    }
}
