//! Application state, status-pill derivation, log drawer state, toasts, search palette state,
//! event draining, and quit lifecycle (B38, B40, B46, B47, B83, B107, B121, B151, U2.1–U2.6, U2.26).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use arbor_core::api::jobs::{CancelJobArgs, StartStudyJobArgs};
use arbor_core::api::search::SearchKnowledgeArgs;
use arbor_core::error::ApiError;
use arbor_core::events::{CoreEvent, JobStatus, SyncState, WorkerEvent};
use arbor_core::search::SearchHit;
use arbor_core::settings::{Appearance, KnowledgeRootEntry, Settings};
use arbor_core::Core;
use chrono::NaiveDate;
use rune::{TextEdit, Tx};

use crate::backend::{Backend, CoreBackend};
use crate::cache::{QueryCache, QueryKey, QueryValue};
use crate::keymap::{SearchKey, ShellShortcut, ShortcutContext};
use crate::route::{search_hit_target, AskParams, ClassTab, Route, SettingsPage};
use crate::runtime::{start_live_core, AppEventSink, UiMainThread};
use crate::state_class::{Landings, WorkspaceState};
use crate::state_jobs::{BuildFullDialog, ClashDialog, ConflictDialog, JobsState, ReviewDialog};
use crate::state_read::ReadState;
use crate::state_today::{AddClassState, JoinLibraryDialogState, LibrarySwitchCoordinator};
use crate::theme::{Theme, MOBILE_BREAKPOINT, WINDOW_DEFAULT_SIZE};
use crate::ui_state::{LastClass, UiState, UiStateStore};
use crate::worker_lines::format_worker_event;

pub const MAX_LOG_LINES: usize = 5_000;
pub const SEARCH_DEBOUNCE_SECS: f64 = 0.25;
pub const SEARCH_LIMIT_PER_LIBRARY: u32 = 20;
pub const TOAST_INFO_SECS: f64 = 5.0;
pub const TOAST_ERROR_SECS: f64 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastVariant {
    Info,
    Error,
    Warning,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToastAction {
    ViewLog,
    OpenSync,
    ResolveConflict(String),
    OpenJobs,
    /// Opens this pane of System Settings.
    OpenPrivacy(&'static str),
}

impl ToastAction {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::ViewLog => "View log",
            Self::OpenSync => "Open Sync settings",
            Self::ResolveConflict(_) => "Resolve conflicts",
            Self::OpenJobs => "View jobs",
            Self::OpenPrivacy(_) => "Open Settings",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub variant: ToastVariant,
    pub message: String,
    pub action: Option<ToastAction>,
    pub expires_at: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveJob {
    pub id: String,
    pub root: String,
    pub course: Option<String>,
    pub kind: String,
    pub queued: bool,
    pub step: Option<String>,
    pub completed: Option<u32>,
    pub total: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandingFailure {
    pub job_id: String,
    pub kind: String,
    pub summary: String,
}

/// Visual tone of the status pill (U2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Muted,
    Running,
    Warning,
    Error,
    Ok,
}

/// Derived status-pill model (ported from `desktop/src/components/app/library-status.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryStatusModel {
    pub label: String,
    pub tone: StatusTone,
    pub running_count: usize,
    pub queued_count: usize,
    pub has_unread_log: bool,
    pub has_conflict: bool,
    pub can_update: bool,
}

/// Search hit paired with the library root it came from.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LibrarySearchHit {
    pub root: String,
    pub library_name: String,
    pub hit: SearchHit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchGroupKind {
    Digests,
    Cards,
    Concepts,
    Overview,
}

impl SearchGroupKind {
    pub const ALL: [Self; 4] = [Self::Digests, Self::Cards, Self::Concepts, Self::Overview];

    pub const fn heading(self) -> &'static str {
        match self {
            Self::Digests => "Digests",
            Self::Cards => "Cards",
            Self::Concepts => "Concepts",
            Self::Overview => "Overview",
        }
    }

    pub fn for_hit_kind(kind: &str) -> Self {
        match kind {
            "digest" => Self::Digests,
            "card" | "question" => Self::Cards,
            "concept" => Self::Concepts,
            _ => Self::Overview,
        }
    }
}

pub struct SearchState {
    pub open: bool,
    pub needs_focus: bool,
    pub input: TextEdit,
    pub last_seen_text: String,
    pub debounced_query: String,
    pub debounce_due: Option<f64>,
    pub selected: usize,
    pub hits: Vec<LibrarySearchHit>,
    pub loading: bool,
    pub error: Option<String>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            open: false,
            needs_focus: false,
            input: TextEdit::new(""),
            last_seen_text: String::new(),
            debounced_query: String::new(),
            debounce_due: None,
            selected: 0,
            hits: Vec::new(),
            loading: false,
            error: None,
        }
    }
}

impl SearchState {
    /// Returns hits ordered by group (`Digests`, `Cards`, `Concepts`, `Overview`) so keyboard
    /// `↑`/`↓` traversal matches the rendered order.
    pub fn ordered_hits(&self) -> Vec<(SearchGroupKind, &LibrarySearchHit)> {
        let mut out = Vec::with_capacity(self.hits.len());
        for group in SearchGroupKind::ALL {
            for hit in &self.hits {
                if SearchGroupKind::for_hit_kind(&hit.hit.kind) == group {
                    out.push((group, hit));
                }
            }
        }
        out
    }

    pub fn distinct_class_count(&self) -> usize {
        let mut classes = HashSet::new();
        for item in &self.hits {
            classes.insert((item.root.as_str(), item.hit.course.as_str()));
        }
        classes.len()
    }
}

pub type PendingTodayQueue = Arc<Mutex<Vec<(String, u64, Result<QueryValue, ApiError>)>>>;

/// Complete application state for the P4 shell (and foundation for P5–P11 screens).
pub struct State {
    pub backend: Option<Arc<dyn Backend>>,
    pub core: Option<Arc<Core>>,
    pub event_sink: Arc<AppEventSink>,
    pub main_thread: Arc<UiMainThread>,
    pub start_error: Option<String>,

    pub route: Route,
    pub cache: QueryCache,
    pub settings: Option<Settings>,
    pub settings_error: Option<String>,
    pub ui_state: UiStateStore,
    pub mobile_sidebar_open: bool,

    pub today_date_override: Option<String>,
    pub sidebar_add_class: AddClassState,
    pub welcome_add_class: AddClassState,
    pub remove_library_target: Option<KnowledgeRootEntry>,
    pub icon_picker_target: Option<(String, String)>,
    pub join_dialog: JoinLibraryDialogState,
    pub library_switch: LibrarySwitchCoordinator,
    pub review_starting: bool,
    pub pending_today_results: PendingTodayQueue,

    pub window_size: (f32, f32),
    pub system_dark: bool,
    pub clock: f64,

    pub status_menu_open: bool,
    pub library_loading: bool,
    pub pending_file_count: usize,
    pub live_jobs: Vec<LiveJob>,
    pub standing_failure: Option<StandingFailure>,
    pub last_finished_at: Option<f64>,
    pub conflicted_roots: Vec<String>,

    pub log_lines: Vec<String>,
    pub unread_log: bool,
    pub log_dragging: bool,
    pub log_drag_start_h: f32,

    pub toasts: Vec<Toast>,
    next_toast_id: u64,
    failed_job_toasts_shown: HashSet<String>,

    pub search: SearchState,
    pub courses_by_root: Vec<(String, String, Vec<String>)>,
    pub read: ReadState,
    pub study: crate::state_study::StudyUiState,
    pub map: crate::state_map::MapUiState,
    pub ask: crate::state_ask::AskState,

    /// Answers of background calls, applied on the next frame.
    pub landings: Landings,
    pub workspace: WorkspaceState,
    pub today_override: Option<NaiveDate>,
    pub adding_files: bool,
    pub clash: Option<ClashDialog>,
    pub review: Option<ReviewDialog>,
    pub jobs: JobsState,
    pub build_full: Option<BuildFullDialog>,
    pub conflict: Option<ConflictDialog>,
    /// What a text box edits in the frame after its dialog closed.
    pub scratch_edit: TextEdit,
}

impl Default for State {
    fn default() -> Self {
        Self::new_live()
    }
}

impl State {
    /// Live startup: starts `arbor-core`, loads `<config>/rune-ui.json`, and falls back to the
    /// B121 start-error screen if `Core::start` fails.
    pub fn new_live() -> Self {
        let sink = AppEventSink::new();
        let main_thread = UiMainThread::new();
        match start_live_core(Arc::clone(&sink), Arc::clone(&main_thread)) {
            Ok((core, dirs)) => {
                let ui_state = UiStateStore::load(dirs.config(), WINDOW_DEFAULT_SIZE.1);
                let backend: Arc<dyn Backend> = Arc::new(CoreBackend::new(Arc::clone(&core)));
                let mut state =
                    Self::from_parts(Some(backend), Some(core), sink, main_thread, ui_state, None);
                state.load_initial_settings_async();
                state
            }
            Err(message) => {
                eprintln!("Arbor couldn't start: {message}");
                Self::from_parts(
                    None,
                    None,
                    sink,
                    main_thread,
                    UiStateStore::memory(UiState::default()),
                    Some(message),
                )
            }
        }
    }

    /// Deterministic state for headless scenes and unit/integration tests on `FakeBackend` or a
    /// test `CoreBackend`. Does not touch the real config dir or Keychain.
    pub fn with_backend(
        backend: Arc<dyn Backend>,
        core: Option<Arc<Core>>,
        sink: Arc<AppEventSink>,
        main_thread: Arc<UiMainThread>,
        ui_state: UiStateStore,
    ) -> Self {
        let mut state = Self::from_parts(Some(backend), core, sink, main_thread, ui_state, None);
        state.load_initial_settings();
        state
    }

    /// State for testing or rendering the B121 start-error screen.
    pub fn with_start_error(message: impl Into<String>) -> Self {
        Self::from_parts(
            None,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
            Some(message.into()),
        )
    }

    /// Empty offline state for headless runs (`--snap`, `--script`, `--tree`, `--help`) so
    /// Rune's initializer never starts `Core` or touches configured libraries before a scene
    /// installs its deterministic `FakeBackend`.
    pub fn new_headless() -> Self {
        Self::from_parts(
            None,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
            None,
        )
    }

    fn from_parts(
        backend: Option<Arc<dyn Backend>>,
        core: Option<Arc<Core>>,
        event_sink: Arc<AppEventSink>,
        main_thread: Arc<UiMainThread>,
        ui_state: UiStateStore,
        start_error: Option<String>,
    ) -> Self {
        let mut log_lines = Vec::new();
        let mut unread_log = false;
        for warning in &ui_state.startup_warnings {
            log_lines.push(warning.clone());
            unread_log = true;
        }
        Self {
            backend,
            core,
            event_sink,
            main_thread,
            start_error,
            route: Route::Today,
            cache: QueryCache::default(),
            settings: None,
            settings_error: None,
            ui_state,
            mobile_sidebar_open: false,
            today_date_override: None,
            sidebar_add_class: AddClassState::default(),
            welcome_add_class: AddClassState::default(),
            remove_library_target: None,
            icon_picker_target: None,
            join_dialog: JoinLibraryDialogState::default(),
            library_switch: LibrarySwitchCoordinator::default(),
            review_starting: false,
            pending_today_results: Arc::new(Mutex::new(Vec::new())),
            window_size: WINDOW_DEFAULT_SIZE,
            system_dark: false,
            clock: 0.0,
            status_menu_open: false,
            library_loading: false,
            pending_file_count: 0,
            live_jobs: Vec::new(),
            standing_failure: None,
            last_finished_at: None,
            conflicted_roots: Vec::new(),
            log_lines,
            unread_log,
            log_dragging: false,
            log_drag_start_h: 0.0,
            toasts: Vec::new(),
            next_toast_id: 1,
            failed_job_toasts_shown: HashSet::new(),
            search: SearchState::default(),
            courses_by_root: Vec::new(),
            read: ReadState::default(),
            study: crate::state_study::StudyUiState::default(),
            map: crate::state_map::MapUiState::default(),
            ask: crate::state_ask::AskState::default(),
            landings: Landings::default(),
            workspace: WorkspaceState::default(),
            today_override: None,
            adding_files: false,
            clash: None,
            review: None,
            jobs: JobsState::default(),
            build_full: None,
            conflict: None,
            scratch_edit: TextEdit::new(""),
        }
    }

    pub fn load_initial_settings(&mut self) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        match backend.get_settings() {
            Ok(settings) => {
                self.settings_error = None;
                self.settings = Some(settings);
                self.ensure_today_loaded();
            }
            Err(err) => {
                self.settings = None;
                self.settings_error = Some(err.message);
                self.courses_by_root.clear();
            }
        }
    }

    /// Non-blocking startup load for live windows: reads local settings and filesystem metadata
    /// synchronously, then spawns `study_today` on background threads so first-run worker setup
    /// never blocks the initial window frame.
    pub fn load_initial_settings_async(&mut self) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        match backend.get_settings() {
            Ok(settings) => {
                self.settings_error = None;
                self.settings = Some(settings);
                self.ensure_today_loaded_async();
                self.load_conflicted_roots();
            }
            Err(err) => {
                self.settings = None;
                self.settings_error = Some(err.message);
                self.courses_by_root.clear();
            }
        }
    }

    /// A conflict that was there before the app started sends no event.
    fn load_conflicted_roots(&mut self) {
        self.background(
            |backend| backend.sync_states(),
            |s, states| {
                for row in states.unwrap_or_default() {
                    let root = row.root.display().to_string();
                    if row.state == SyncState::Conflict && !s.conflicted_roots.contains(&root) {
                        s.conflicted_roots.push(root);
                    }
                }
            },
        );
    }

    pub fn appearance(&self) -> Appearance {
        self.settings
            .as_ref()
            .map(|s| s.appearance)
            .unwrap_or(Appearance::System)
    }

    #[allow(dead_code)]
    pub fn theme(&self) -> Theme {
        Theme::for_appearance(self.appearance(), self.system_dark)
    }

    pub fn is_mobile(&self) -> bool {
        self.window_size.0 < MOBILE_BREAKPOINT
    }

    pub fn sidebar_visible(&self) -> bool {
        if self.is_mobile() {
            self.mobile_sidebar_open
        } else {
            self.ui_state
                .state
                .effective_sidebar_open(self.window_size.0)
        }
    }

    pub fn toggle_sidebar(&mut self) {
        if self.is_mobile() {
            self.mobile_sidebar_open = !self.mobile_sidebar_open;
        } else {
            let next = !self
                .ui_state
                .state
                .effective_sidebar_open(self.window_size.0);
            self.ui_state.state.sidebar_open = Some(next);
            self.ui_state.mark_dirty(self.clock);
        }
    }

    pub fn close_mobile_sidebar(&mut self) {
        self.mobile_sidebar_open = false;
    }

    pub fn toggle_log(&mut self) {
        self.ui_state.state.log_open = !self.ui_state.state.log_open;
        if self.ui_state.state.log_open {
            self.unread_log = false;
        }
        self.ui_state.mark_dirty(self.clock);
    }

    pub fn open_log(&mut self) {
        self.ui_state.state.log_open = true;
        self.unread_log = false;
        self.ui_state.mark_dirty(self.clock);
    }

    pub fn close_log(&mut self) {
        if self.ui_state.state.log_open {
            self.ui_state.state.log_open = false;
            self.ui_state.mark_dirty(self.clock);
        }
    }

    pub fn set_log_height(&mut self, height: f32) {
        let clamped = UiState::clamp_log_height(height, self.window_size.1);
        if (clamped - self.ui_state.state.log_height).abs() > 0.01 {
            self.ui_state.state.log_height = clamped;
            self.ui_state.mark_dirty(self.clock);
        }
    }

    pub fn nudge_log_height(&mut self, delta: f32) {
        self.set_log_height(self.ui_state.state.log_height + delta);
    }

    pub fn clear_log(&mut self) {
        self.log_lines.clear();
        self.unread_log = false;
    }

    pub fn push_log(&mut self, line: impl Into<String>) {
        self.log_lines.push(line.into());
        if self.log_lines.len() > MAX_LOG_LINES {
            let excess = self.log_lines.len() - MAX_LOG_LINES;
            self.log_lines.drain(..excess);
        }
        if !self.ui_state.state.log_open {
            self.unread_log = true;
        }
    }

    pub fn push_toast(
        &mut self,
        variant: ToastVariant,
        message: impl Into<String>,
        action: Option<ToastAction>,
    ) -> u64 {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        let ttl = match variant {
            ToastVariant::Error | ToastVariant::Warning => TOAST_ERROR_SECS,
            ToastVariant::Info => TOAST_INFO_SECS,
        };
        self.toasts.push(Toast {
            id,
            variant,
            message: message.into(),
            action,
            expires_at: self.clock + ttl,
        });
        id
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
    }

    pub fn trigger_toast_action(&mut self, id: u64) {
        let action = self
            .toasts
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.action.clone());
        self.dismiss_toast(id);
        match action {
            Some(ToastAction::ViewLog) => self.open_log(),
            Some(ToastAction::OpenSync) => self.navigate(Route::Settings(SettingsPage::Sync)),
            Some(ToastAction::ResolveConflict(root)) => self.open_conflict(&root),
            Some(ToastAction::OpenJobs) => self.navigate(Route::Jobs { job: None }),
            Some(ToastAction::OpenPrivacy(pane)) => self.open_privacy_pane(pane),
            None => {}
        }
    }

    pub fn navigate(&mut self, route: Route) {
        if let Route::Class { root, course, .. } = &route {
            self.ui_state.state.last_class = Some(LastClass {
                root: root.clone(),
                course: course.clone(),
            });
            self.ui_state.mark_dirty(self.clock);
        }
        if !matches!(
            route,
            Route::Class {
                tab: ClassTab::Map { .. },
                ..
            }
        ) {
            self.map.last_revealed_concept = None;
        }
        let was_today = matches!(self.route, Route::Today);
        let was_read = matches!(
            self.route,
            Route::Class {
                tab: ClassTab::Read { .. },
                ..
            }
        );
        let returning_to_today = matches!(route, Route::Today) && !was_today;
        let leaving_read = was_read
            && !matches!(
                route,
                Route::Class {
                    tab: ClassTab::Read { .. },
                    ..
                }
            );
        if was_read {
            self.flush_pending_reading_save(true);
            self.read.selection = None;
        }
        if leaving_read {
            self.read.restored_position_for = None;
            self.read.pending_restore_fraction = None;
        }
        if let Route::Class {
            root, course, tick, ..
        } = &route
        {
            if !tick.is_empty() {
                self.set_ticked(root, course, tick.clone());
            }
        }
        self.leave_ask();
        self.route = route;
        self.mobile_sidebar_open = false;
        self.status_menu_open = false;
        self.workspace.sheet_open = false;
        self.workspace.row_menu = None;
        self.workspace.exam_calendar = None;
        self.workspace.exam_error = false;
        if !matches!(
            self.route,
            Route::Class {
                tab: ClassTab::Cards { .. },
                ..
            }
        ) {
            self.study.cards_flushing_for = None;
        }
        if !matches!(
            self.route,
            Route::Class {
                tab: ClassTab::Quiz { .. },
                ..
            }
        ) {
            self.study.quiz_flushing_for = None;
        }
        match self.route.clone() {
            Route::Class {
                root,
                course,
                tab: ClassTab::Read {
                    digest, heading, ..
                },
                ..
            } => {
                self.ensure_read_data(&root, &course, digest.as_deref(), heading.as_deref());
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Cards { card, new_deck },
                ..
            } => {
                self.study.quiz_flushing_for = None;
                self.ensure_cards_data(&root, &course, card.as_deref(), new_deck);
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Quiz { question },
                ..
            } => {
                self.study.cards_flushing_for = None;
                self.ensure_quiz_data(&root, &course, question.as_deref());
            }
            Route::Class {
                root,
                course,
                tab: ClassTab::Map { concept },
                ..
            } => {
                self.study.cards_flushing_for = None;
                self.study.quiz_flushing_for = None;
                self.ensure_map_data(&root, &course, concept.as_deref());
            }
            Route::Class {
                tab: ClassTab::Overview,
                ..
            } => {
                self.study.cards_flushing_for = None;
                self.study.quiz_flushing_for = None;
                self.retry_unsaved_grades();
            }
            _ => {
                self.study.cards_flushing_for = None;
                self.study.quiz_flushing_for = None;
            }
        }
        self.enter_ask();
        self.ensure_route_data();
        if returning_to_today && !self.configured_roots().is_empty() {
            self.cache
                .invalidate_matching(|key| matches!(key, QueryKey::StudyToday { .. }));
            if self.core.is_some() {
                self.ensure_today_loaded_async();
            } else {
                self.ensure_today_loaded();
            }
        }
    }

    pub fn open_search(&mut self) {
        self.search.open = true;
        self.search.needs_focus = true;
        self.status_menu_open = false;
    }

    pub fn close_search(&mut self) {
        self.search.open = false;
        self.search.needs_focus = false;
        self.search.debounce_due = None;
    }

    pub fn set_search_query(&mut self, query: &str) {
        self.search.input = TextEdit::new(query);
        self.on_search_input_changed();
    }

    pub fn on_search_input_changed(&mut self) {
        let q = self.search.input.text.trim().to_string();
        if q.is_empty() {
            self.search.debounced_query.clear();
            self.search.debounce_due = None;
            self.search.hits.clear();
            self.search.selected = 0;
            self.search.loading = false;
            self.search.error = None;
        } else {
            self.search.loading = true;
            self.search.debounce_due = Some(self.clock + SEARCH_DEBOUNCE_SECS);
        }
    }

    /// Runs `search_knowledge` (limit 20) across every configured library (active first).
    pub fn run_search_now(&mut self) {
        self.search.debounce_due = None;
        let q = self.search.input.text.trim().to_string();
        self.search.debounced_query = q.clone();
        if q.is_empty() {
            self.search.hits.clear();
            self.search.selected = 0;
            self.search.loading = false;
            self.search.error = None;
            return;
        }
        let Some(backend) = self.backend.as_ref() else {
            self.search.loading = false;
            return;
        };
        let roots = self.ordered_search_roots();
        let mut all_hits = Vec::new();
        let mut first_error = None;
        for (root, name) in roots {
            match backend.search_knowledge(SearchKnowledgeArgs {
                root: root.clone(),
                query: q.clone(),
                limit: Some(SEARCH_LIMIT_PER_LIBRARY),
            }) {
                Ok(hits) => {
                    for hit in hits {
                        all_hits.push(LibrarySearchHit {
                            root: root.clone(),
                            library_name: name.clone(),
                            hit,
                        });
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err.message);
                    }
                }
            }
        }
        self.search.hits = all_hits;
        self.search.selected = 0;
        self.search.loading = false;
        self.search.error = first_error;
    }

    fn ordered_search_roots(&self) -> Vec<(String, String)> {
        let Some(settings) = self.settings.as_ref() else {
            return Vec::new();
        };
        let mut roots = configured_roots(settings);
        if let Some(active) = settings.active_root.as_deref() {
            if let Some(pos) = roots.iter().position(|r| r.path == active) {
                let entry = roots.remove(pos);
                roots.insert(0, entry);
            }
        }
        roots.into_iter().map(|r| (r.path, r.name)).collect()
    }

    pub fn handle_search_key(&mut self, key: SearchKey) {
        let count = self.search.ordered_hits().len();
        match key {
            SearchKey::Escape => self.close_search(),
            SearchKey::Up => {
                if count > 0 {
                    self.search.selected = if self.search.selected == 0 {
                        count - 1
                    } else {
                        self.search.selected - 1
                    };
                }
            }
            SearchKey::Down => {
                if count > 0 {
                    self.search.selected = (self.search.selected + 1) % count;
                }
            }
            SearchKey::Enter => {
                self.activate_selected_search_hit();
            }
        }
    }

    pub fn activate_selected_search_hit(&mut self) {
        let ordered = self.search.ordered_hits();
        let Some((_, item)) = ordered.get(self.search.selected) else {
            return;
        };
        let target = search_hit_target(&item.root, &item.hit, &self.search.debounced_query);
        let root = item.root.clone();
        self.close_search();
        if let Err(msg) = self.switch_active_root(&root) {
            self.push_toast(ToastVariant::Error, msg, None);
            return;
        }
        self.navigate(target.route);
        if let Some(msg) = target.fallback_toast {
            self.push_toast(ToastVariant::Info, msg, None);
        }
    }

    pub fn activate_search_hit_at(&mut self, index: usize) {
        self.search.selected = index;
        self.activate_selected_search_hit();
    }

    pub fn modal_open(&self) -> bool {
        self.search.open
            || self.join_dialog.open
            || self.read.make_card.open
            || self.clash.is_some()
            || self.review.is_some()
            || self.conflict.is_some()
            || self.build_full.is_some()
            || self.study.restart_confirm.is_some()
            || self.ask.dialog.is_some()
            || self.workspace.rename.is_some()
            || self.workspace.sheet_open
            || self.remove_library_target.is_some()
            || self.icon_picker_target.is_some()
            || (self.mobile_sidebar_open && self.is_mobile())
    }

    pub fn shortcut_context(&self, typing: bool) -> ShortcutContext {
        ShortcutContext {
            modal_open: self.modal_open(),
            typing,
            in_class: matches!(self.route, Route::Class { .. }),
        }
    }

    pub fn apply_shortcut(&mut self, shortcut: ShellShortcut) -> bool {
        match shortcut {
            ShellShortcut::ToggleSidebar => {
                self.toggle_sidebar();
                true
            }
            ShellShortcut::ToggleLog => {
                self.toggle_log();
                true
            }
            ShellShortcut::ToggleSearch => {
                if self.search.open {
                    self.close_search();
                } else {
                    self.open_search();
                }
                true
            }
            ShellShortcut::OpenSettings => {
                self.navigate(Route::Settings(SettingsPage::General));
                true
            }
            ShellShortcut::ClassTabOverview => self.switch_class_tab(ClassTab::Overview),
            ShellShortcut::ClassTabCards => self.switch_class_tab(ClassTab::Cards {
                card: None,
                new_deck: false,
            }),
            ShellShortcut::ClassTabQuiz => self.switch_class_tab(ClassTab::Quiz { question: None }),
            ShellShortcut::ClassTabMap => self.switch_class_tab(ClassTab::Map { concept: None }),
            ShellShortcut::OpenAsk => {
                match self.route.clone() {
                    Route::Class { root, course, .. } => self.open_class_ask(&root, &course),
                    _ => self.navigate(Route::Ask(AskParams::default())),
                }
                true
            }
            ShellShortcut::Escape => {
                if self.escape_class_layers() {
                    return true;
                }
                if self.escape_ask_layers() {
                    return true;
                }
                if self.study.restart_confirm.is_some() {
                    self.close_restart_confirm();
                    return true;
                }
                if self.read.make_card.open {
                    self.read_close_make_card();
                    return true;
                }
                if self.join_dialog.open {
                    self.join_dialog.close();
                    return true;
                }
                if self.remove_library_target.is_some() {
                    self.remove_library_target = None;
                    return true;
                }
                if self.icon_picker_target.is_some() {
                    self.icon_picker_target = None;
                    return true;
                }
                if self.search.open {
                    self.close_search();
                    return true;
                }
                if self.read.selection.is_some() {
                    self.read.selection = None;
                    return true;
                }
                if self.sidebar_add_class.open {
                    self.sidebar_add_class.close();
                    return true;
                }
                if self.status_menu_open {
                    self.status_menu_open = false;
                    return true;
                }
                if self.mobile_sidebar_open && self.is_mobile() {
                    self.mobile_sidebar_open = false;
                    return true;
                }
                false
            }
        }
    }

    /// Closes the top dialog or menu of the class workspace, the import flow or Jobs.
    fn escape_class_layers(&mut self) -> bool {
        if self.search.open {
            return false;
        }
        if self.conflict.take().is_some() || self.build_full.take().is_some() {
            return true;
        }
        if let Some(dialog) = self.clash.as_mut() {
            if dialog.confirming {
                dialog.confirming = false;
            } else {
                self.cancel_clash();
            }
            return true;
        }
        if let Some(dialog) = self.review.as_mut() {
            if dialog.replace.is_some() {
                if dialog.acting.is_none() {
                    dialog.replace = None;
                }
            } else {
                self.close_review();
            }
            return true;
        }
        let workspace = &mut self.workspace;
        workspace.rename.take().is_some()
            || workspace.row_menu.take().is_some()
            || workspace.exam_calendar.take().is_some()
            || std::mem::take(&mut workspace.sheet_open)
    }

    fn switch_class_tab(&mut self, tab: ClassTab) -> bool {
        let Route::Class { root, course, .. } = self.route.clone() else {
            return false;
        };
        self.open_class_tab(&root, &course, tab);
        true
    }

    /// Computes the status pill state (U2.4, ported from `library-status.ts`).
    pub fn library_status(&self) -> LibraryStatusModel {
        let has_folder = self
            .settings
            .as_ref()
            .map(|s| !configured_roots(s).is_empty())
            .unwrap_or(false);
        let running: Vec<&LiveJob> = self.live_jobs.iter().filter(|j| !j.queued).collect();
        let queued: Vec<&LiveJob> = self.live_jobs.iter().filter(|j| j.queued).collect();
        let has_conflict = !self.conflicted_roots.is_empty();

        if !has_folder {
            return LibraryStatusModel {
                label: "No Knowledge folder".into(),
                tone: StatusTone::Muted,
                running_count: 0,
                queued_count: 0,
                has_unread_log: self.unread_log,
                has_conflict: false,
                can_update: false,
            };
        }
        if self.library_loading {
            return LibraryStatusModel {
                label: "Loading library…".into(),
                tone: StatusTone::Muted,
                running_count: running.len(),
                queued_count: queued.len(),
                has_unread_log: self.unread_log,
                has_conflict,
                can_update: false,
            };
        }
        if running.len() + queued.len() > 1 {
            let label = match (running.len(), queued.len()) {
                (r, 0) => format!("{r} running"),
                (0, q) => format!("{q} queued"),
                (r, q) => format!("{r} running · {q} queued"),
            };
            return LibraryStatusModel {
                label,
                tone: StatusTone::Running,
                running_count: running.len(),
                queued_count: queued.len(),
                has_unread_log: self.unread_log,
                has_conflict,
                can_update: true,
            };
        }
        if let Some(job) = running.first() {
            let label = if job.kind == "update" {
                match (job.completed, job.total, job.step.as_deref()) {
                    (Some(c), Some(t), Some(step)) if t > 0 => {
                        format!("Updating {c} of {t} · {step}")
                    }
                    (Some(c), Some(t), None) if t > 0 => format!("Updating {c} of {t}"),
                    (_, _, Some(step)) => format!("Updating · {step}"),
                    _ => "Updating library…".into(),
                }
            } else {
                format!("{} running", job_kind_label(&job.kind))
            };
            return LibraryStatusModel {
                label,
                tone: StatusTone::Running,
                running_count: 1,
                queued_count: 0,
                has_unread_log: self.unread_log,
                has_conflict,
                can_update: false,
            };
        }
        if let Some(job) = queued.first() {
            let label = if job.kind == "update" {
                "Queued".into()
            } else {
                format!("{} queued", job_kind_label(&job.kind))
            };
            return LibraryStatusModel {
                label,
                tone: StatusTone::Running,
                running_count: 0,
                queued_count: 1,
                has_unread_log: self.unread_log,
                has_conflict,
                can_update: false,
            };
        }
        if has_conflict {
            return LibraryStatusModel {
                label: "Waiting for sync conflict".into(),
                tone: StatusTone::Warning,
                running_count: 0,
                queued_count: 0,
                has_unread_log: self.unread_log,
                has_conflict: true,
                can_update: false,
            };
        }
        if let Some(fail) = self.standing_failure.as_ref() {
            let label = if fail.kind == "update" {
                "Last update failed".into()
            } else {
                format!("Last {} job failed", fail.kind)
            };
            return LibraryStatusModel {
                label,
                tone: StatusTone::Error,
                running_count: 0,
                queued_count: 0,
                has_unread_log: self.unread_log,
                has_conflict: false,
                can_update: true,
            };
        }
        let label = match self.last_finished_at {
            Some(at) => format!("Library up to date · {}", relative_age(self.clock - at)),
            None => "Library up to date".into(),
        };
        LibraryStatusModel {
            label,
            tone: StatusTone::Ok,
            running_count: 0,
            queued_count: 0,
            has_unread_log: self.unread_log,
            has_conflict: false,
            can_update: true,
        }
    }

    pub fn active_provider_label(&self) -> String {
        let Some(settings) = self.settings.as_ref() else {
            return "Provider: not configured".into();
        };
        let root = settings
            .active_root
            .as_deref()
            .or(settings.knowledge_root.as_deref())
            .unwrap_or("");
        let chosen = crate::backend::provider_and_model(settings, root);
        if chosen.provider.is_empty() {
            return "Provider: not configured".into();
        }
        match chosen.model.as_deref() {
            Some(m) if !m.is_empty() => format!("{} · {}", chosen.provider, m),
            _ => chosen.provider,
        }
    }

    pub fn trigger_check_citations(&mut self) {
        self.status_menu_open = false;
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        let (root, course) = match &self.route {
            Route::Class { root, course, .. } => (root.clone(), course.clone()),
            _ => {
                let Some(active) = self.active_root_path() else {
                    return;
                };
                let first_course = self
                    .courses_by_root
                    .iter()
                    .find(|(r, _, _)| r == &active)
                    .and_then(|(_, _, c)| c.first().cloned())
                    .unwrap_or_default();
                (active, first_course)
            }
        };
        if course.is_empty() {
            self.push_toast(ToastVariant::Info, "Open a class to check citations", None);
            return;
        }
        let args = StartStudyJobArgs {
            root,
            course,
            skill: "citations".into(),
            force: None,
            model: None,
            provider: None,
            digests: None,
            from_text: None,
            thorough: None,
        };
        if let Err(err) = backend.start_study_job(args) {
            self.push_toast(ToastVariant::Error, err.message, Some(ToastAction::ViewLog));
        }
    }

    pub fn cancel_job(&mut self, job_id: &str) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        if let Err(err) = backend.cancel_job(CancelJobArgs {
            job_id: job_id.to_string(),
        }) {
            self.push_toast(ToastVariant::Error, err.message, None);
        }
    }

    pub fn cancel_all_jobs(&mut self) {
        self.status_menu_open = false;
        let ids: Vec<String> = self.live_jobs.iter().map(|j| j.id.clone()).collect();
        for id in ids {
            self.cancel_job(&id);
        }
    }

    pub fn active_root_path(&self) -> Option<String> {
        let settings = self.settings.as_ref()?;
        if let Some(active) = settings.active_root.as_ref() {
            return Some(active.clone());
        }
        configured_roots(settings)
            .into_iter()
            .next()
            .map(|r| r.path)
    }

    /// Applies one `CoreEvent` to shell state (log lines, jobs, sync conflicts, failure toasts).
    pub fn apply_event(&mut self, ev: CoreEvent) {
        match ev {
            CoreEvent::Progress { job, line, .. } => {
                let text = format_worker_event(&line);
                if let Some(job_id) = job {
                    self.add_live_line(job_id.as_str(), &text);
                    if let Some(live) = self.live_jobs.iter_mut().find(|j| j.id == job_id.as_str())
                    {
                        live.queued = false;
                        match &line {
                            WorkerEvent::Planned { total, .. } => {
                                live.completed = Some(0);
                                live.total = total.and_then(|n| u32::try_from(n).ok());
                            }
                            WorkerEvent::SourceStarted {
                                index: Some(index),
                                total: Some(total),
                                ..
                            } => {
                                live.completed = u32::try_from(*index).ok();
                                live.total = u32::try_from(*total).ok();
                            }
                            _ => {}
                        }
                    }
                }
                self.push_log(text);
            }
            CoreEvent::JobQueued(start) => {
                self.standing_failure = None;
                let id = start.job.as_str().to_string();
                if !self.live_jobs.iter().any(|j| j.id == id) {
                    self.live_jobs.push(LiveJob {
                        id,
                        root: start.root.display().to_string(),
                        course: start.course,
                        kind: start.kind,
                        queued: true,
                        step: None,
                        completed: None,
                        total: None,
                    });
                }
                self.jobs_changed(&start.root.display().to_string());
            }
            CoreEvent::JobStarted(start) => {
                self.standing_failure = None;
                let root = start.root.display().to_string();
                let id = start.job.as_str().to_string();
                if let Some(existing) = self.live_jobs.iter_mut().find(|j| j.id == id) {
                    existing.queued = false;
                } else {
                    self.live_jobs.push(LiveJob {
                        id,
                        root: start.root.display().to_string(),
                        course: start.course,
                        kind: start.kind,
                        queued: false,
                        step: None,
                        completed: None,
                        total: None,
                    });
                }
                self.jobs_changed(&root);
            }
            CoreEvent::JobFinished {
                job,
                status,
                summary,
                operation,
                root,
                course,
            } => {
                let id = job.as_str().to_string();
                let root_str = root.display().to_string();
                self.live_jobs.retain(|j| j.id != id);
                self.last_finished_at = Some(self.clock);
                match status {
                    JobStatus::Succeeded => {
                        self.standing_failure = None;
                    }
                    JobStatus::Failed => {
                        self.standing_failure = Some(StandingFailure {
                            job_id: id.clone(),
                            kind: operation.clone(),
                            summary: summary.clone(),
                        });
                        if self.failed_job_toasts_shown.insert(id) {
                            let msg = if summary.trim().is_empty() {
                                format!("{} failed", job_kind_label(&operation))
                            } else {
                                summary
                            };
                            self.push_toast(ToastVariant::Error, msg, Some(ToastAction::ViewLog));
                        }
                    }
                    JobStatus::Cancelled => {}
                }
                // U5.5 / O4: refresh only the library whose job finished, never other libraries.
                self.invalidate_after_job_finished(&root_str, course.as_deref());
                self.ensure_today_loaded();
                self.reload_open_screen();
                // an open log keeps its lines until the stored ones land
                if self
                    .selected_job()
                    .is_none_or(|open| open.id != job.as_str())
                {
                    self.jobs.live_lines.remove(job.as_str());
                }
            }
            CoreEvent::FilesChanged { root } => {
                let root_str = root.display().to_string();
                self.handle_files_changed(&root_str);
                self.ensure_route_data();
            }
            CoreEvent::SyncState(row) => {
                let root = row.root.display().to_string();
                let was_conflicted = self.conflicted_roots.contains(&root);
                if row.state == SyncState::Conflict {
                    if !was_conflicted {
                        self.conflicted_roots.push(root.clone());
                        self.push_toast(
                            ToastVariant::Warning,
                            "Sync conflict needs resolution",
                            Some(ToastAction::ResolveConflict(root.clone())),
                        );
                        if self.conflict.is_none() {
                            self.open_conflict(&root);
                        }
                    }
                } else {
                    self.conflicted_roots.retain(|r| r != &root);
                }
            }
            CoreEvent::SyncWarning { message, .. } => {
                self.push_log(format!("sync warning: {message}"));
                self.push_toast(ToastVariant::Warning, message, Some(ToastAction::OpenSync));
            }
            CoreEvent::WatchError { message, .. } => {
                self.push_log(format!("watch error: {message}"));
            }
            CoreEvent::FollowUpLog { message, .. } => {
                self.push_log(message);
            }
            CoreEvent::GradeDropped { message } => {
                self.push_log(format!("grade dropped: {message}"));
                self.push_toast(ToastVariant::Warning, message, Some(ToastAction::ViewLog));
            }
            CoreEvent::GradesChanged {
                root,
                course,
                unsaved,
                oldest_failed_at,
            } => {
                self.apply_grades_changed(
                    root.display().to_string(),
                    course,
                    unsaved,
                    oldest_failed_at,
                );
            }
            CoreEvent::AutoNamed {
                root,
                moves,
                failures,
            } => {
                let root = root.display().to_string();
                if !moves.is_empty() {
                    self.invalidate_after_job_finished(&root, None);
                    self.reload_open_screen();
                }
                if !failures.is_empty() {
                    self.push_toast(
                        ToastVariant::Error,
                        format!(
                            "Couldn't name some files after their lectures. {}",
                            failures.join(" ")
                        ),
                        None,
                    );
                }
            }
            CoreEvent::ReviewNeeded { root, course, plan } => {
                let root = root.display().to_string();
                if self.active_root_path().as_deref() == Some(&root) {
                    self.show_review(&root, plan, Some(&course), "watch");
                }
            }
            CoreEvent::ChatRetrieved { thread } => self.chat_retrieved(thread.as_str()),
            CoreEvent::ChatDelta { thread, text } => self.chat_delta(thread.as_str(), &text),
            CoreEvent::ChatDone { thread, answer } => self.chat_done(thread.as_str(), answer),
            CoreEvent::ChatFailed { thread, message } => {
                self.chat_failed(thread.as_str(), message);
            }
            CoreEvent::Dictation(event) => self.dictation_event(event),
            CoreEvent::AuthChanged { .. } => {}
        }
    }

    /// Per-frame poll: drains `MainThread` closures, drains `CoreEvent`s, expires toasts, fires
    /// search debounce (250 ms), and flushes debounced `rune-ui.json` writes (500 ms).
    pub fn poll(&mut self, clock: f64, tx: &mut Tx) -> bool {
        self.clock = clock;
        let mut changed = false;

        if self.main_thread.drain() > 0 {
            changed = true;
        }

        if self.poll_class(tx) {
            changed = true;
        }
        if self.poll_study(tx) {
            changed = true;
        }
        if self.poll_ask(tx) {
            changed = true;
        }
        if self.poll_map(tx) {
            changed = true;
        }

        let landed_today: Vec<_> = self
            .pending_today_results
            .lock()
            .map(|mut guard| guard.drain(..).collect())
            .unwrap_or_default();
        if !landed_today.is_empty() {
            for (root, gen, res) in landed_today {
                self.cache.land(&QueryKey::StudyToday { root }, gen, res);
            }
            changed = true;
        }

        let events = self.event_sink.drain();
        if !events.is_empty() {
            for ev in events {
                self.apply_event(ev);
            }
            changed = true;
        }

        if self.search.open && self.search.needs_focus {
            self.search.needs_focus = false;
            tx.focus_when_shown("search-palette-input", false);
        }
        if self.sidebar_add_class.open && self.sidebar_add_class.needs_focus {
            self.sidebar_add_class.needs_focus = false;
            tx.focus_when_shown("sidebar-add-class-input", false);
        }
        if self.welcome_add_class.open && self.welcome_add_class.needs_focus {
            self.welcome_add_class.needs_focus = false;
            tx.focus_when_shown("welcome-add-class-input", false);
        }
        if self.join_dialog.open && self.join_dialog.needs_focus {
            self.join_dialog.needs_focus = false;
            tx.focus_when_shown("join-library-url-input", false);
        }
        if self.read.make_card.open && self.read.make_card.needs_focus {
            self.read.make_card.needs_focus = false;
            tx.focus_when_shown("make-card-front-input", false);
        }
        if let Some(target) = self.read.pending_scroll_heading.as_deref() {
            if let Some(key) = self
                .read
                .cached_doc
                .as_ref()
                .and_then(|d| d.heading_key(target))
            {
                self.read.pending_scroll_heading = None;
                tx.scroll_center(key);
                changed = true;
            }
        }
        if self.flush_pending_reading_save(false) {
            changed = true;
        } else if let Some(due) = self.pending_reading_save_due() {
            tx.wake_at(due);
        }

        if self.search.open && self.search.input.text != self.search.last_seen_text {
            self.search.last_seen_text = self.search.input.text.clone();
            self.on_search_input_changed();
            changed = true;
        }

        if let Some(due) = self.search.debounce_due {
            if clock >= due {
                self.run_search_now();
                changed = true;
            } else {
                tx.wake_at(due);
            }
        }

        let before_toasts = self.toasts.len();
        self.toasts.retain(|t| t.expires_at > clock);
        if self.toasts.len() != before_toasts {
            changed = true;
        }
        if let Some(next_expiry) = self.toasts.iter().map(|t| t.expires_at).reduce(f64::min) {
            tx.wake_at(next_expiry);
        }

        if let Some(err) = self.ui_state.poll_save(clock) {
            self.push_log(err);
            changed = true;
        }
        if let Some(due) = self.ui_state.save_due() {
            tx.wake_at(due);
        }

        changed
    }

    /// D35 / B151 graceful quit cleanup: starts Core quit (`begin_quit`), flushes `rune-ui.json`,
    /// and returns the `Arc<Core>` for background `shutdown()`.
    pub fn prepare_graceful_quit(&mut self) -> Option<Arc<Core>> {
        self.flush_pending_reading_save(true);
        if let Some(core) = self.core.as_ref() {
            core.begin_quit();
        }
        if let Some(err) = self.ui_state.flush_now() {
            eprintln!("arbor-rune: {err}");
        }
        self.core.clone()
    }

    /// D35 fast quit (e.g. OS logout/shutdown when `on_quit_cleanup` is bypassed).
    pub fn quit_immediately(&mut self) {
        if let Some(err) = self.ui_state.flush_now() {
            eprintln!("arbor-rune: {err}");
        }
        if let Some(core) = self.core.as_ref() {
            core.quit_now();
        }
    }
}

pub fn configured_roots(settings: &Settings) -> Vec<KnowledgeRootEntry> {
    if !settings.knowledge_roots.is_empty() {
        return settings.knowledge_roots.clone();
    }
    if let Some(path) = settings.knowledge_root.as_ref() {
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Library")
            .to_string();
        return vec![KnowledgeRootEntry {
            path: path.clone(),
            kind: arbor_core::settings::KnowledgeKind::Personal,
            name,
            worker_id: None,
            extra: Default::default(),
        }];
    }
    Vec::new()
}

pub fn job_kind_label(kind: &str) -> &'static str {
    match kind {
        "update" => "Update",
        "cards" => "Cards",
        "quiz" => "Quiz",
        "concepts" => "Concepts",
        "citations" => "Citations",
        "sync" => "Sync",
        _ => "Job",
    }
}

pub fn relative_age(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s < 60 {
        "just now".into()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86_400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::FakeBackend;
    use arbor_core::events::{JobId, JobStart, JobTrigger, SyncStateRow};
    use std::path::PathBuf;

    fn test_state() -> State {
        let fake = Arc::new(FakeBackend::new());
        let settings = arbor_core::settings::Settings {
            knowledge_root: Some("/vault".into()),
            active_root: Some("/vault".into()),
            ..arbor_core::settings::Settings::default()
        };
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(Vec::new()));
        });
        State::with_backend(
            fake,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        )
    }

    #[test]
    fn status_pill_transitions_match_library_status_spec() {
        let mut s = test_state();
        assert_eq!(s.library_status().label, "Library up to date");
        assert_eq!(s.library_status().tone, StatusTone::Ok);

        // Running update job
        s.apply_event(CoreEvent::JobStarted(JobStart {
            job: JobId("job-1".into()),
            root: PathBuf::from("/vault"),
            course: None,
            kind: "update".into(),
            trigger: JobTrigger::Manual,
        }));
        s.live_jobs[0].completed = Some(2);
        s.live_jobs[0].total = Some(3);
        s.live_jobs[0].step = Some("Indexing".into());
        assert_eq!(s.library_status().label, "Updating 2 of 3 · Indexing");
        assert_eq!(s.library_status().tone, StatusTone::Running);

        // Second queued job -> multi-job label
        s.apply_event(CoreEvent::JobQueued(JobStart {
            job: JobId("job-2".into()),
            root: PathBuf::from("/vault"),
            course: Some("Bio 101".into()),
            kind: "cards".into(),
            trigger: JobTrigger::Study,
        }));
        assert_eq!(s.library_status().label, "1 running · 1 queued");

        // Failed job -> standing failure + single toast with View log action
        s.live_jobs.retain(|j| j.id == "job-1");
        s.apply_event(CoreEvent::JobFinished {
            job: JobId("job-1".into()),
            status: JobStatus::Failed,
            summary: "Worker exited 1".into(),
            operation: "update".into(),
            root: PathBuf::from("/vault"),
            course: None,
        });
        assert_eq!(s.library_status().label, "Last update failed");
        assert_eq!(s.library_status().tone, StatusTone::Error);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].action, Some(ToastAction::ViewLog));

        // Duplicate JobFinished for same job does not spawn a second toast
        s.apply_event(CoreEvent::JobFinished {
            job: JobId("job-1".into()),
            status: JobStatus::Failed,
            summary: "Worker exited 1".into(),
            operation: "update".into(),
            root: PathBuf::from("/vault"),
            course: None,
        });
        assert_eq!(s.toasts.len(), 1);

        // Sync conflict takes precedence over standing failure
        s.apply_event(CoreEvent::SyncState(SyncStateRow {
            root: PathBuf::from("/vault"),
            state: SyncState::Conflict,
            running: 0,
        }));
        assert_eq!(s.library_status().label, "Waiting for sync conflict");
        assert_eq!(s.library_status().tone, StatusTone::Warning);
    }

    #[test]
    fn log_lines_are_capped_at_5000_and_track_unread() {
        let mut s = test_state();
        for i in 0..5_050 {
            s.push_log(format!("line {i}"));
        }
        assert_eq!(s.log_lines.len(), MAX_LOG_LINES);
        assert_eq!(s.log_lines.first().unwrap(), "line 50");
        assert!(s.unread_log);
        s.open_log();
        assert!(!s.unread_log);
    }

    #[test]
    fn search_palette_debounces_groups_navigates_and_opens_target_route() {
        let fake = Arc::new(FakeBackend::new());
        let settings = Settings {
            knowledge_root: Some("/vault".into()),
            active_root: Some("/vault".into()),
            ..Settings::default()
        };
        fake.given(|a| {
            a.get_settings.returns(Ok(settings));
            a.list_courses.returns(Ok(vec!["Bio 101".into()]));
            a.search_knowledge.returns(Ok(vec![
                SearchHit {
                    course: "Bio 101".into(),
                    path: "Bio 101/study/cards.json#c1".into(),
                    kind: "card".into(),
                    title: "Card 1".into(),
                    snippet: "NADH".into(),
                    page_range: None,
                    source_path: None,
                    item_id: Some("c1".into()),
                },
                SearchHit {
                    course: "Bio 101".into(),
                    path: "Bio 101/digests/ch1.md".into(),
                    kind: "digest".into(),
                    title: "Chapter 1".into(),
                    snippet: "ATP".into(),
                    page_range: None,
                    source_path: None,
                    item_id: None,
                },
            ]));
        });

        let mut s = State::with_backend(
            fake,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        );
        s.open_search();
        assert!(s.search.open);

        // Typing schedules 250 ms debounce
        s.set_search_query("ATP");
        assert!(s.search.debounce_due.is_some());
        s.run_search_now();

        // Grouped order puts Digests before Cards
        let ordered = s.search.ordered_hits();
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].0, SearchGroupKind::Digests);
        assert_eq!(ordered[1].0, SearchGroupKind::Cards);

        // Down arrow moves selection from 0 -> 1, Enter opens Cards tab
        s.handle_search_key(SearchKey::Down);
        assert_eq!(s.search.selected, 1);
        s.handle_search_key(SearchKey::Enter);
        assert!(!s.search.open);
        assert!(matches!(
            &s.route,
            Route::Class {
                course,
                tab: ClassTab::Cards { card, .. },
                ..
            } if course == "Bio 101" && card.as_deref() == Some("c1")
        ));
    }

    #[test]
    fn escape_closes_search_status_menu_and_mobile_sidebar_in_order() {
        let mut s = test_state();
        s.window_size = (640.0, 720.0);
        s.mobile_sidebar_open = true;
        s.open_search();
        assert!(!s.status_menu_open);

        // Esc closes search first
        assert!(s.apply_shortcut(ShellShortcut::Escape));
        assert!(!s.search.open);
        assert!(s.mobile_sidebar_open);

        // When status menu is open, Esc closes status menu before mobile sidebar
        s.status_menu_open = true;
        assert!(s.apply_shortcut(ShellShortcut::Escape));
        assert!(!s.status_menu_open);
        assert!(s.mobile_sidebar_open);

        // Next Esc closes mobile sidebar sheet
        assert!(s.apply_shortcut(ShellShortcut::Escape));
        assert!(!s.mobile_sidebar_open);
    }

    #[test]
    fn failed_job_toast_action_opens_log_drawer_and_dismisses_toast() {
        let mut s = test_state();
        s.push_toast(
            ToastVariant::Error,
            "Update failed",
            Some(ToastAction::ViewLog),
        );
        assert_eq!(s.toasts.len(), 1);
        let id = s.toasts[0].id;
        assert!(!s.ui_state.state.log_open);

        s.trigger_toast_action(id);
        assert!(s.ui_state.state.log_open);
        assert!(s.toasts.is_empty());
    }
}
