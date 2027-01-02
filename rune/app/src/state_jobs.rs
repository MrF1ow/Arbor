//! P7 state of Add files, the same-name dialog, the update review, Jobs, Build full and sync
//! conflicts (U2.7, U2.15, U2.23 to U2.25).

use std::collections::{HashMap, HashSet};

use arbor_core::api::courses::{ClassifyImportArgs, ImportCheck, ImportSourcesArgs};
use arbor_core::api::digests::ListDigestsArgs;
use arbor_core::api::jobs::{PlanUpdateArgs, StartStudyJobArgs, StartUpdateArgs};
use arbor_core::api::lectures::{KeepProgressArgs, ReplaceLectureArgs, SplitSourceArgs};
use arbor_core::api::sync::{
    ReadSyncConflictArgs, SyncAbortArgs, SyncConflict, SyncConflictFile, SyncContinueArgs,
    SyncResolveArgs,
};
use arbor_core::events::{PendingSource, UpdatePlan};
use arbor_core::job_rows::{JobEventRow, JobSummary};
use arbor_core::job_scheduler::Selection;
use arbor_core::ApiError;
use rune::{FileDialogOptions, TextEdit, Tx};

use crate::backend::{provider_and_model, Backend};
use crate::cache::{QueryKey, QueryValue};
use crate::jobs_model::{event_time, JobFilter};
use crate::review::{
    clash_rows, format_ranges, import_choice, parse_ranges, relative_to_root, review_kind,
    ClashPick, ClashRow, ReviewKind, MORE_THAN_ONE_LECTURE_HINT,
};
use crate::route::Route;
use crate::state::{State, ToastAction, ToastVariant};
use crate::state_class::SELECT_MODEL;

const JOBS_LIMIT: u32 = 15;
/// Lines kept of a running job's log until its stored lines are read again.
const MAX_LIVE_LINES: usize = 5_000;
const CANCELLED_LINE: &str = "Update cancelled before processing.";

pub struct ClashDialog {
    pub root: String,
    pub course: String,
    paths: Vec<String>,
    /// Only the files whose names clash.
    pub checks: Vec<ImportCheck>,
    in_place: HashSet<String>,
    pub picks: HashMap<String, ClashPick>,
    /// The second step, which warns before a Replace.
    pub confirming: bool,
}

pub struct ReviewRow {
    pub source: PendingSource,
    pub ranges: TextEdit,
}

impl ReviewRow {
    fn new(source: PendingSource) -> Self {
        let ranges = TextEdit::new(format_ranges(&source.suggested_ranges));
        Self { source, ranges }
    }

    pub fn kind(&self) -> ReviewKind {
        review_kind(&self.source)
    }

    pub fn error(&self) -> Option<String> {
        parse_ranges(&self.ranges.text, self.source.page_count).err()
    }

    fn typed(&self) -> bool {
        self.ranges.text != format_ranges(&self.source.suggested_ranges)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceTarget {
    pub path: String,
    pub course: String,
    /// `digests/<file>.md`, as `replace_lecture` takes it.
    pub digest: String,
    pub title: String,
}

pub struct ReviewDialog {
    pub root: String,
    pub rows: Vec<ReviewRow>,
    /// Classes that owe a synthesis, which Confirm starts even with no file to send.
    owed: HashSet<String>,
    trigger: &'static str,
    /// The file whose New lecture, Keep progress or Replace is running.
    pub acting: Option<String>,
    pub replace: Option<ReplaceTarget>,
    pub starting: bool,
    pub error: Option<String>,
}

impl ReviewDialog {
    pub fn sendable(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.kind() == ReviewKind::Update)
            .count()
    }

    pub fn can_confirm(&self) -> bool {
        let valid = self
            .rows
            .iter()
            .all(|r| r.kind() != ReviewKind::Update || r.error().is_none());
        valid
            && !self.starting
            && self.acting.is_none()
            && (self.sendable() > 0 || !self.owed.is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldAction {
    NewLecture,
    KeepProgress,
}

#[derive(Default)]
pub struct JobsState {
    pub filter: JobFilter,
    /// Lines of each job since its stored log was last read.
    pub live_lines: HashMap<String, Vec<String>>,
}

pub struct ConflictDialog {
    pub root: String,
    pub conflict: Option<SyncConflict>,
    pub selected: usize,
    pub edit: TextEdit,
    pub busy: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullRunKind {
    Deck,
    Quiz,
}

impl FullRunKind {
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Deck => "deck",
            Self::Quiz => "quiz",
        }
    }

    pub const fn items(self) -> &'static str {
        match self {
            Self::Deck => "cards",
            Self::Quiz => "questions",
        }
    }
}

pub struct BuildFullDialog {
    pub root: String,
    pub course: String,
    pub kind: FullRunKind,
    pub provider: Option<String>,
    pub starting: bool,
    pub error: Option<String>,
}

/// A Replace picked in the same-name dialog, to run once its file is stored.
struct ReplaceAfterImport {
    digest: String,
    title: String,
    name: String,
}

pub fn is_resolved(file: &SyncConflictFile) -> bool {
    matches!(file.choice.as_deref(), Some("mine" | "theirs" | "edit"))
}

/// Resets the lecture of each Replace whose file the import stored over it, and says what went
/// wrong with the others: the digests it reset, then the problems. A name in `stored` is no proof by itself: the lecture's source has to be
/// exactly that file, and a picked file with no choice may have been imported in place under it.
fn finish_replaces(
    backend: &dyn Backend,
    root: &str,
    course: &str,
    stored: &[String],
    in_place: &HashSet<String>,
    replaces: Vec<ReplaceAfterImport>,
) -> (Vec<String>, Vec<String>) {
    let (mut done, mut problems) = (Vec::new(), Vec::new());
    for replace in replaces {
        let key = replace.name.to_lowercase();
        let names: Vec<&String> = stored
            .iter()
            .filter(|name| name.to_lowercase() == key)
            .collect();
        if names.is_empty() || in_place.contains(&key) {
            continue;
        }
        let reset = backend
            .list_digests(ListDigestsArgs {
                root: root.into(),
                course: course.into(),
            })
            .and_then(|digests| {
                let path = format!("{course}/{}", replace.digest);
                let source = digests
                    .iter()
                    .find(|d| d.path == path)
                    .and_then(|d| d.source_path.clone());
                let same = names
                    .iter()
                    .any(|name| source.as_deref() == Some(&format!("{course}/{name}")));
                if !same {
                    return Ok(false);
                }
                backend
                    .replace_lecture(ReplaceLectureArgs {
                        root: root.into(),
                        course: course.into(),
                        digest: replace.digest.clone(),
                    })
                    .map(|_| true)
            });
        match reset {
            Ok(true) => done.push(format!("{course}/{}", replace.digest)),
            Ok(false) => problems.push(format!(
                "{} was imported, but {} wasn't reset because Arbor couldn't confirm it's that lecture's file. Review the update to rebuild it.",
                replace.name, replace.title
            )),
            Err(err) => problems.push(format!(
                "The file was imported but the lecture wasn't reset. Open the update review to finish. {}",
                err.message
            )),
        }
    }
    (done, problems)
}

impl State {
    // --- Add files -----------------------------------------------------------------------------

    pub fn pick_files(&mut self, root: &str, course: &str, tx: &mut Tx) {
        if self.adding_files || self.read_is_viewer(root) {
            return;
        }
        let (root, course) = (root.to_string(), course.to_string());
        let options =
            FileDialogOptions::default().filter("Lecture files", &["pdf", "pptx", "docx"]);
        tx.open_files::<State>(options, move |s, result, _tx| match result {
            Ok(Some(paths)) => {
                let paths = paths.iter().map(|p| p.display().to_string()).collect();
                s.add_files(&root, &course, paths);
            }
            Ok(None) => {}
            Err(err) => {
                s.push_toast(ToastVariant::Error, err.to_string(), None);
            }
        });
    }

    /// Checks the picked files' names; imports them, or asks first when some clash.
    pub fn add_files(&mut self, root: &str, course: &str, paths: Vec<String>) {
        if paths.is_empty() || self.adding_files {
            return;
        }
        self.adding_files = true;
        let args = ClassifyImportArgs {
            root: root.into(),
            course: course.into(),
            paths: paths.clone(),
            subfolder: None,
        };
        let (root, course) = (root.to_string(), course.to_string());
        self.background(
            move |backend| backend.classify_import(args),
            move |s, result| {
                let checks = match result {
                    Ok(checks) => checks,
                    Err(err) => {
                        s.adding_files = false;
                        s.push_toast(
                            ToastVariant::Error,
                            format!(
                                "Couldn't check these files. Nothing was imported. {}",
                                err.message
                            ),
                            None,
                        );
                        return;
                    }
                };
                let (clashes, others): (Vec<_>, Vec<_>) =
                    checks.into_iter().partition(|check| check.clash);
                if clashes.is_empty() {
                    s.import_files(root, course, paths, None, Vec::new());
                    return;
                }
                let names: HashSet<String> =
                    clashes.iter().map(|c| c.name.to_lowercase()).collect();
                let in_place = others
                    .iter()
                    .map(|c| c.name.to_lowercase())
                    .filter(|name| names.contains(name))
                    .collect();
                s.clash = Some(ClashDialog {
                    root,
                    course,
                    paths,
                    checks: clashes,
                    in_place,
                    picks: HashMap::new(),
                    confirming: false,
                });
            },
        );
    }

    pub fn clash_rows(&self, dialog: &ClashDialog) -> Vec<ClashRow> {
        let in_library = |j: &&crate::state::LiveJob| j.root == dialog.root;
        let library_busy = self.live_jobs.iter().any(|j| in_library(&j));
        let class_busy = self.live_jobs.iter().filter(in_library).any(|j| {
            j.course
                .as_deref()
                .is_none_or(|course| course == dialog.course)
        });
        clash_rows(
            &dialog.checks,
            &dialog.picks,
            &dialog.in_place,
            class_busy,
            library_busy,
        )
    }

    pub fn cancel_clash(&mut self) {
        self.clash = None;
        self.adding_files = false;
    }

    /// Continue: warns first when a Replace is picked, then imports with the choices.
    pub fn confirm_clash(&mut self) {
        let Some(dialog) = self.clash.as_ref() else {
            return;
        };
        let rows = self.clash_rows(dialog);
        if rows.iter().any(|row| row.held().is_some()) {
            return;
        }
        let replacing = rows.iter().any(|row| row.pick == ClashPick::Replace);
        if replacing && !dialog.confirming {
            if let Some(dialog) = self.clash.as_mut() {
                dialog.confirming = true;
            }
            return;
        }
        let Some(dialog) = self.clash.take() else {
            return;
        };
        let mut choices = HashMap::new();
        let mut replaces = Vec::new();
        for (check, row) in dialog.checks.iter().zip(&rows) {
            choices.insert(check.path.clone(), import_choice(check, row.pick));
            if let Some(lecture) = check
                .lectures
                .first()
                .filter(|_| row.pick == ClashPick::Replace)
            {
                replaces.push(ReplaceAfterImport {
                    digest: lecture.digest_file.clone(),
                    title: lecture.title.clone(),
                    name: check.name.clone(),
                });
            }
        }
        self.import_files(
            dialog.root,
            dialog.course,
            dialog.paths,
            Some(choices),
            replaces,
        );
    }

    /// Core plans the update itself once the files are in, and sends the review when one is due.
    fn import_files(
        &mut self,
        root: String,
        course: String,
        paths: Vec<String>,
        choices: Option<HashMap<String, arbor_core::import::ImportChoice>>,
        replaces: Vec<ReplaceAfterImport>,
    ) {
        let in_place: HashSet<String> = paths
            .iter()
            .filter(|path| choices.as_ref().is_none_or(|c| !c.contains_key(*path)))
            .map(|path| path.rsplit('/').next().unwrap_or(path).to_lowercase())
            .collect();
        let replacing = !replaces.is_empty();
        let (root_in, course_in) = (root.clone(), course.clone());
        self.background(
            move |backend| {
                let stored = backend.import_sources(ImportSourcesArgs {
                    root: root_in.clone(),
                    course: course_in.clone(),
                    paths,
                    subfolder: None,
                    choices,
                })?;
                let (reset, problems) =
                    finish_replaces(backend, &root_in, &course_in, &stored, &in_place, replaces);
                Ok::<_, ApiError>((stored.len(), reset, problems))
            },
            move |s, result| {
                s.adding_files = false;
                match result {
                    Ok((count, reset, problems)) => {
                        for digest in &reset {
                            s.forget_reading_marks(&root, digest);
                        }
                        let message = if count > 0 {
                            format!("Added {count} file(s)")
                        } else {
                            "No new files were added.".into()
                        };
                        s.push_toast(ToastVariant::Info, message, None);
                        for problem in problems {
                            s.push_toast(ToastVariant::Error, problem, None);
                        }
                        s.refresh_class(&root, &course);
                        // the plan may have come while a Replace was still out
                        if replacing && s.review.as_ref().is_some_and(|r| r.root == root) {
                            s.replan_review();
                        }
                    }
                    Err(err) => {
                        s.push_toast(ToastVariant::Error, err.message, None);
                    }
                }
            },
        );
    }

    // --- update review ---------------------------------------------------------------------------

    /// Shows `plan` in the review. `class` is the one class an event's plan is about: the rows of
    /// the other classes stay. What was typed in a row that is still there stays too.
    pub fn show_review(
        &mut self,
        root: &str,
        plan: UpdatePlan,
        class: Option<&str>,
        trigger: &'static str,
    ) {
        let old = self.review.take();
        let mut dialog = match old {
            Some(dialog) if dialog.root == root => dialog,
            _ => ReviewDialog {
                root: root.into(),
                rows: Vec::new(),
                owed: HashSet::new(),
                trigger,
                acting: None,
                replace: None,
                starting: false,
                error: None,
            },
        };
        let (mut replaced, mut rows): (Vec<_>, Vec<_>) = dialog
            .rows
            .drain(..)
            .partition(|row| class.is_none_or(|class| row.source.course == class));
        match class {
            Some(class) => {
                dialog.owed.remove(class);
            }
            None => dialog.owed.clear(),
        }
        dialog.owed.extend(plan.synthesis_pending);
        for source in plan.pending {
            let kept = replaced.iter().position(|row| {
                row.source.path == source.path && row.kind() == review_kind(&source) && row.typed()
            });
            let mut row = ReviewRow::new(source);
            if let Some(at) = kept {
                row.ranges = replaced.swap_remove(at).ranges;
            }
            rows.push(row);
        }
        dialog.rows = rows;
        if !dialog.rows.is_empty() {
            self.review = Some(dialog);
        }
    }

    pub fn close_review(&mut self) {
        if self.review.take().is_some() {
            self.push_log(CANCELLED_LINE);
        }
    }

    /// Enter in a range box: on to the next box, or Confirm from the last. Gives the row to focus.
    pub fn review_range_enter(&mut self, index: usize) -> Option<usize> {
        let dialog = self.review.as_ref()?;
        dialog.rows.get(index).filter(|r| r.error().is_none())?;
        let next =
            (index + 1..dialog.rows.len()).find(|i| dialog.rows[*i].kind() == ReviewKind::Update);
        if next.is_none() {
            self.confirm_review();
        }
        next
    }

    /// Starts the update. Core checks the sign-in first and refuses with its message.
    pub fn confirm_review(&mut self) {
        let Some(dialog) = self.review.as_ref().filter(|d| d.can_confirm()) else {
            return;
        };
        if self.read_is_viewer(&dialog.root) {
            return;
        }
        let selections: Vec<Selection> = dialog
            .rows
            .iter()
            .filter(|row| row.kind() == ReviewKind::Update)
            .map(|row| Selection {
                path: row.source.path.clone(),
                ranges: parse_ranges(&row.ranges.text, row.source.page_count)
                    .ok()
                    .flatten(),
            })
            .collect();
        let (root, trigger) = (dialog.root.clone(), dialog.trigger);
        if let Some(dialog) = self.review.as_mut() {
            dialog.starting = true;
            dialog.error = None;
        }
        self.start_update_with(root, selections, trigger);
    }

    fn start_update_with(
        &mut self,
        root: String,
        selections: Vec<Selection>,
        trigger: &'static str,
    ) {
        let settings = self.settings.clone().unwrap_or_default();
        let asked = root.clone();
        self.background(
            move |backend| {
                let chosen = provider_and_model(&settings, &root);
                let Some(model) = chosen.model.filter(|m| !m.is_empty()) else {
                    return Err(SELECT_MODEL.to_string());
                };
                backend
                    .start_update(StartUpdateArgs {
                        root,
                        model,
                        selections,
                        trigger: Some(trigger.into()),
                        provider: Some(chosen.provider),
                    })
                    .map_err(|err| err.message)
            },
            move |s, result| {
                let open = s.review.as_mut().filter(|d| d.root == asked && d.starting);
                match result {
                    Ok(jobs) => {
                        if open.is_some() {
                            s.review = None;
                        }
                        if jobs.is_empty() {
                            s.push_log("No new job started.");
                        }
                        for job in jobs {
                            s.push_log(format!("Job {job} started."));
                        }
                        s.jobs_changed(&asked);
                    }
                    Err(message) => {
                        match open {
                            Some(dialog) => {
                                dialog.starting = false;
                                dialog.error = Some(message.clone());
                            }
                            None => {
                                s.push_toast(
                                    ToastVariant::Error,
                                    message.clone(),
                                    Some(ToastAction::ViewLog),
                                );
                            }
                        }
                        s.push_log(format!("Update failed to start: {message}"));
                    }
                }
            },
        );
    }

    /// Update knowledge in the status menu: plan, then review what there is to digest.
    pub fn trigger_update_library(&mut self) {
        self.status_menu_open = false;
        let Some(root) = self.active_root_path() else {
            return;
        };
        let args = PlanUpdateArgs { root: root.clone() };
        self.background(
            move |backend| backend.plan_update(args),
            move |s, result| match result {
                Ok(plan) if !plan.pending.is_empty() => s.show_review(&root, plan, None, "manual"),
                Ok(plan) if !plan.synthesis_pending.is_empty() => {
                    s.start_update_with(root, Vec::new(), "manual");
                }
                Ok(_) => {
                    s.push_log("Nothing to process — everything is up to date.");
                    s.push_toast(ToastVariant::Info, "Library is already up to date", None);
                }
                Err(err) => {
                    s.push_toast(ToastVariant::Error, err.message, Some(ToastAction::ViewLog));
                }
            },
        );
    }

    /// Plans again after a row was acted on. A review that was closed meanwhile stays closed.
    fn replan_review(&mut self) {
        let Some(root) = self.review.as_ref().map(|d| d.root.clone()) else {
            return;
        };
        let args = PlanUpdateArgs { root: root.clone() };
        self.background(
            move |backend| backend.plan_update(args),
            move |s, result| {
                if s.review.as_ref().is_none_or(|d| d.root != root) {
                    return;
                }
                match result {
                    Ok(plan) => s.show_review(&root, plan, None, "manual"),
                    Err(err) => {
                        s.push_toast(ToastVariant::Error, err.message, None);
                    }
                }
            },
        );
    }

    /// Takes the one running row action. `None` while another runs, or with no such row.
    fn begin_row_action(&mut self, path: &str) -> Option<(String, String)> {
        let root = self.review.as_ref()?.root.clone();
        if self.read_is_viewer(&root) {
            return None;
        }
        let dialog = self.review.as_mut()?;
        if dialog.acting.is_some() || dialog.starting {
            return None;
        }
        let row = dialog.rows.iter().find(|r| r.source.path == path)?;
        let course = row.source.course.clone();
        dialog.acting = Some(path.into());
        Some((root, course))
    }

    fn end_row_action(&mut self, root: &str, course: &str, result: Result<(), String>) {
        if let Some(dialog) = self.review.as_mut() {
            dialog.acting = None;
            dialog.replace = None;
        }
        match result {
            Ok(()) => {
                self.refresh_class(root, course);
                self.replan_review();
            }
            Err(message) => {
                self.push_toast(ToastVariant::Error, message, None);
            }
        }
    }

    pub fn act_on_held_row(&mut self, path: &str, action: HeldAction) {
        let Some((root, course)) = self.begin_row_action(path) else {
            return;
        };
        let path = relative_to_root(path, &root);
        let (root_in, course_in) = (root.clone(), course.clone());
        self.background(
            move |backend| {
                let (root, course) = (root_in, course_in);
                match action {
                    HeldAction::NewLecture => backend
                        .split_source(SplitSourceArgs { root, course, path })
                        .map(|_| ()),
                    HeldAction::KeepProgress => {
                        backend.keep_progress(KeepProgressArgs { root, course, path })
                    }
                }
                .map_err(|err| err.message)
            },
            move |s, result| s.end_row_action(&root, &course, result),
        );
    }

    /// Replace on a held-back row: finds its lecture, then asks.
    pub fn ask_replace(&mut self, path: &str) {
        let Some((root, course)) = self.begin_row_action(path) else {
            return;
        };
        let source = relative_to_root(path, &root);
        let prefix = format!("{course}/");
        let args = ListDigestsArgs {
            root,
            course: course.clone(),
        };
        let path = path.to_string();
        self.background(
            move |backend| backend.list_digests(args),
            move |s, result| {
                let Some(dialog) = s.review.as_mut() else {
                    return;
                };
                dialog.acting = None;
                let found = result.map_err(|err| err.message).and_then(|digests| {
                    let mut made: Vec<_> = digests
                        .into_iter()
                        .filter(|d| d.source_path.as_deref() == Some(&source))
                        .collect();
                    match (made.pop(), made.is_empty()) {
                        (Some(only), true) => Ok(only),
                        (Some(_), false) => Err(MORE_THAN_ONE_LECTURE_HINT.to_string()),
                        (None, _) => {
                            Err("Couldn't tell which lecture this file belongs to.".to_string())
                        }
                    }
                });
                match found {
                    Ok(lecture) => {
                        let digest = lecture.path.strip_prefix(&prefix);
                        dialog.replace = Some(ReplaceTarget {
                            path,
                            course,
                            digest: digest.unwrap_or(&lecture.path).to_string(),
                            title: lecture.title,
                        });
                    }
                    Err(message) => {
                        s.push_toast(ToastVariant::Error, message, None);
                    }
                }
            },
        );
    }

    /// "Replace and rebuild". Core holds the lecture's waiting grades while it resets.
    pub fn confirm_replace(&mut self) {
        let Some(target) = self.review.as_ref().and_then(|d| d.replace.clone()) else {
            return;
        };
        let Some((root, course)) = self.begin_row_action(&target.path) else {
            return;
        };
        let digest = format!("{course}/{}", target.digest);
        let args = ReplaceLectureArgs {
            root: root.clone(),
            course: course.clone(),
            digest: target.digest,
        };
        self.background(
            move |backend| {
                backend
                    .replace_lecture(args)
                    .map(|_| ())
                    .map_err(|err| err.message)
            },
            move |s, result| {
                if result.is_ok() {
                    s.forget_reading_marks(&root, &digest);
                }
                s.end_row_action(&root, &course, result);
            },
        );
    }

    // --- Jobs ------------------------------------------------------------------------------------

    fn jobs_key(&self) -> Option<QueryKey> {
        Some(QueryKey::Jobs {
            root: self.active_root_path()?,
            limit: Some(JOBS_LIMIT),
        })
    }

    pub fn jobs_changed(&mut self, root: &str) {
        self.cache
            .invalidate_matching(|key| matches!(key, QueryKey::Jobs { root: r, .. } if r == root));
        if matches!(self.route, Route::Jobs { .. }) {
            self.ensure_route_data();
        }
    }

    /// `None` while the list is on its way.
    pub fn job_list(&self) -> Option<Result<&[JobSummary], &str>> {
        match self.cache.get(&self.jobs_key()?)? {
            Ok(QueryValue::Jobs(rows)) => Some(Ok(rows)),
            Ok(_) => None,
            Err(err) => Some(Err(&err.message)),
        }
    }

    pub fn visible_jobs(&self) -> Vec<&JobSummary> {
        match self.job_list() {
            Some(Ok(rows)) => rows
                .iter()
                .filter(|job| self.jobs.filter.keeps(job))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The picked job, else the first listed: the log always belongs to a listed row.
    pub fn selected_job(&self) -> Option<&JobSummary> {
        let visible = self.visible_jobs();
        let Route::Jobs { job } = &self.route else {
            return None;
        };
        visible
            .iter()
            .find(|row| Some(&row.id) == job.as_ref())
            .or(visible.first())
            .copied()
    }

    pub(crate) fn ensure_jobs_data(&mut self) {
        let Some(key) = self.jobs_key() else {
            return;
        };
        let root = self.active_root_path().unwrap_or_default();
        self.fetch(key);
        let courses: HashSet<String> = match self.job_list() {
            Some(Ok(rows)) => rows.iter().filter_map(|row| row.course.clone()).collect(),
            _ => return,
        };
        for course in courses {
            self.fetch(QueryKey::Digests {
                root: root.clone(),
                course,
            });
        }
        if let Some(job_id) = self.selected_job().map(|job| job.id.clone()) {
            self.fetch(QueryKey::JobEvents { root, job_id });
        }
    }

    pub fn select_job(&mut self, id: &str) {
        self.route = Route::Jobs {
            job: Some(id.into()),
        };
        self.ensure_route_data();
    }

    pub fn set_job_filter(&mut self, filter: JobFilter) {
        self.jobs.filter = filter;
        self.ensure_route_data();
    }

    pub fn add_live_line(&mut self, job: &str, line: &str) {
        let lines = self.jobs.live_lines.entry(job.into()).or_default();
        if lines.len() == MAX_LIVE_LINES {
            lines.remove(0);
        }
        lines.push(line.into());
    }

    pub fn job_events(&self, job: &str) -> Option<Result<&[JobEventRow], &str>> {
        let key = QueryKey::JobEvents {
            root: self.active_root_path()?,
            job_id: job.into(),
        };
        match self.cache.get(&key)? {
            Ok(QueryValue::JobEvents(rows)) => Some(Ok(rows)),
            Ok(_) => None,
            Err(err) => Some(Err(&err.message)),
        }
    }

    /// The log of a job: its stored lines with their time, then the ones that came since.
    pub fn job_log(&self, job: &str) -> Vec<(String, String)> {
        let stored = match self.job_events(job) {
            Some(Ok(rows)) => rows,
            _ => &[],
        };
        let live = self.jobs.live_lines.get(job).into_iter().flatten();
        stored
            .iter()
            .map(|row| (event_time(&row.created_at), row.line.clone()))
            .chain(live.map(|line| (String::new(), line.clone())))
            .collect()
    }

    pub fn copy_job_log(&mut self, job: &str) {
        let text = self
            .job_log(job)
            .into_iter()
            .map(|(time, line)| {
                if time.is_empty() {
                    line
                } else {
                    format!("{time} {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.workspace.pending_copy = Some(text);
        self.push_toast(ToastVariant::Info, "Copied", None);
    }

    // --- Build full ------------------------------------------------------------------------------

    pub fn open_build_full(&mut self, root: &str, course: &str, kind: FullRunKind) {
        if self.read_is_viewer(root) {
            return;
        }
        self.build_full = Some(BuildFullDialog {
            root: root.into(),
            course: course.into(),
            kind,
            provider: None,
            starting: false,
            error: None,
        });
        let settings = self.settings.clone().unwrap_or_default();
        let root = root.to_string();
        self.background(
            move |_| provider_and_model(&settings, &root).provider,
            move |s, provider| {
                if let Some(dialog) = s.build_full.as_mut() {
                    dialog.provider = Some(provider.clone());
                    s.fetch(QueryKey::ProviderUsage { provider });
                }
            },
        );
    }

    /// The provider's limit that is closest to being used up, as its label and the percent used.
    pub fn build_full_usage(&self) -> Option<(String, f64)> {
        let provider = self.build_full.as_ref()?.provider.clone()?;
        match self.cache.get(&QueryKey::ProviderUsage { provider })? {
            Ok(QueryValue::ProviderUsage(usage)) => usage
                .windows
                .iter()
                .max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))
                .map(|w| (w.label.clone(), w.used_percent.clamp(0.0, 100.0))),
            _ => None,
        }
    }

    pub fn confirm_build_full(&mut self) {
        let Some(dialog) = self.build_full.as_mut().filter(|d| !d.starting) else {
            return;
        };
        dialog.starting = true;
        dialog.error = None;
        let skill = match dialog.kind {
            FullRunKind::Deck => "flashcards",
            FullRunKind::Quiz => "quiz",
        };
        let (root, course) = (dialog.root.clone(), dialog.course.clone());
        let settings = self.settings.clone().unwrap_or_default();
        let asked = root.clone();
        self.background(
            move |backend| {
                let chosen = provider_and_model(&settings, &root);
                let Some(model) = chosen.model.filter(|m| !m.is_empty()) else {
                    return Err(SELECT_MODEL.to_string());
                };
                backend
                    .start_study_job(StartStudyJobArgs {
                        root,
                        course,
                        skill: skill.into(),
                        force: Some(true),
                        model: Some(model),
                        provider: Some(chosen.provider),
                        digests: None,
                        from_text: None,
                        thorough: Some(true),
                    })
                    .map_err(|err| err.message)
            },
            move |s, result| match result {
                Ok(job) => {
                    s.build_full = None;
                    s.push_log(format!("Job {job} started."));
                    s.jobs_changed(&asked);
                }
                Err(message) => match s.build_full.as_mut() {
                    Some(dialog) => {
                        dialog.starting = false;
                        dialog.error = Some(message);
                    }
                    None => {
                        s.push_toast(ToastVariant::Error, message, None);
                    }
                },
            },
        );
    }

    // --- sync conflicts ----------------------------------------------------------------------------

    pub fn open_conflict(&mut self, root: &str) {
        self.status_menu_open = false;
        self.conflict = Some(ConflictDialog {
            root: root.into(),
            conflict: None,
            selected: 0,
            edit: TextEdit::new(""),
            busy: false,
            error: None,
        });
        self.load_conflict(root.into(), None);
    }

    /// The dialog, while it is still the one of `root`: a late answer never changes another's.
    fn conflict_of(&mut self, root: &str) -> Option<&mut ConflictDialog> {
        self.conflict.as_mut().filter(|d| d.root == root)
    }

    fn load_conflict(&mut self, root: String, resolved: Option<usize>) {
        let args = ReadSyncConflictArgs { root: root.clone() };
        self.background(
            move |backend| backend.read_sync_conflict(args),
            move |s, result| {
                let Some(dialog) = s.conflict_of(&root) else {
                    return;
                };
                dialog.busy = false;
                match result {
                    Ok(conflict) => {
                        let n = conflict.files.len();
                        let from = resolved.map_or(0, |at| at + 1);
                        let next = (0..n)
                            .map(|step| (from + step) % n)
                            .find(|at| !is_resolved(&conflict.files[*at]));
                        dialog.conflict = Some(conflict);
                        s.select_conflict_file(next.or(resolved).unwrap_or(0));
                    }
                    Err(err) => dialog.error = Some(err.message),
                }
            },
        );
    }

    pub fn select_conflict_file(&mut self, index: usize) {
        let Some(dialog) = self.conflict.as_mut() else {
            return;
        };
        dialog.selected = index;
        let file = dialog.conflict.as_ref().and_then(|c| c.files.get(index));
        let text = file.and_then(|f| match (f.choice.as_deref(), &f.edit_content) {
            (Some("edit"), Some(edited)) => Some(edited.as_str()),
            _ => f.mine.as_deref(),
        });
        dialog.edit = TextEdit::new(text.unwrap_or(""));
    }

    /// `side` is `mine`, `theirs` or `edit`, which sends the text box.
    pub fn resolve_conflict(&mut self, side: &'static str) {
        let Some(dialog) = self.conflict.as_mut().filter(|d| !d.busy) else {
            return;
        };
        let at = dialog.selected;
        let Some(file) = dialog.conflict.as_ref().and_then(|c| c.files.get(at)) else {
            return;
        };
        let args = SyncResolveArgs {
            root: dialog.root.clone(),
            path: file.path.clone(),
            side: side.into(),
            content: (side == "edit").then(|| dialog.edit.text.to_string()),
        };
        dialog.busy = true;
        dialog.error = None;
        let root = dialog.root.clone();
        self.background(
            move |backend| backend.sync_resolve(args),
            move |s, result| match result {
                Ok(_) => s.load_conflict(root, Some(at)),
                Err(err) => s.conflict_failed(&root, err.message),
            },
        );
    }

    fn conflict_failed(&mut self, root: &str, message: String) {
        if let Some(dialog) = self.conflict_of(root) {
            dialog.busy = false;
            dialog.error = Some(message);
        }
    }

    fn close_conflict_of(&mut self, root: &str) {
        if self.conflict_of(root).is_some() {
            self.conflict = None;
        }
    }

    fn begin_conflict_call(&mut self) -> Option<String> {
        let dialog = self.conflict.as_mut().filter(|d| !d.busy)?;
        dialog.busy = true;
        dialog.error = None;
        Some(dialog.root.clone())
    }

    pub fn abort_sync(&mut self) {
        let Some(root) = self.begin_conflict_call() else {
            return;
        };
        let args = SyncAbortArgs { root: root.clone() };
        self.background(
            move |backend| backend.sync_abort(args),
            move |s, result| match result {
                Ok(_) => {
                    s.close_conflict_of(&root);
                    s.conflicted_roots.retain(|r| *r != root);
                    s.push_toast(ToastVariant::Info, "Sync aborted. Jobs resumed.", None);
                }
                Err(err) => s.conflict_failed(&root, err.message),
            },
        );
    }

    pub fn continue_sync(&mut self) {
        let Some(root) = self.begin_conflict_call() else {
            return;
        };
        let args = SyncContinueArgs { root: root.clone() };
        self.background(
            move |backend| backend.sync_continue(args),
            move |s, result| match result {
                Ok(report) if report.ok => {
                    s.close_conflict_of(&root);
                    s.conflicted_roots.retain(|r| *r != root);
                    s.push_toast(ToastVariant::Info, "Synced (integrated).", None);
                    s.invalidate_after_job_finished(&root, None);
                    s.reload_open_screen();
                }
                // the next commit of the sync conflicts too
                Ok(_) => s.load_conflict(root, None),
                Err(err) => s.conflict_failed(&root, err.message),
            },
        );
    }
}
