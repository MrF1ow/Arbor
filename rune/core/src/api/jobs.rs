//! The jobs group: what an Update would do, the two calls that start a job, the list of a
//! library's jobs with their output, and the cancels.
//!
//! A job is started with the provider [`crate::provider_choice`] gives unless the caller names one,
//! and only after that provider's forced sign-in check has said yes ([`Core::require_sign_in`]).
//! A viewer of a shared library starts none; the plan of an Update and the reads stay open to them.
//!
//! # The order of a start
//!
//! The arguments, the library, the role, the files the worker would read, the provider, the
//! sign-in check, and only then the row of the job, its files and its place in the queue. A start
//! that fails before the row leaves nothing behind: no row, no file, no job. A job is always
//! made for the class as its folder is spelled on disk, whichever way the caller spelled it, so
//! the hub, an import and a second job of the class all see one class.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::Arc;

use crate::api::paths;
use crate::api::{
    call, provider_for, providers, typed, worker_files, worker_json, CANCEL_ALL_JOBS, CANCEL_JOB,
    GET_JOB_EVENTS, LIST_JOBS, PLAN_UPDATE, START_STUDY_JOB, START_UPDATE,
};
use crate::error::ApiError;
use crate::events::{CoreEvent, UpdatePlan, WorkerEvent};
use crate::job_args::{
    normalize_study_model, resolve_study_from_text, resolve_study_job_digests, write_from_text_temp,
};
use crate::job_rows::{self, JobEventRow, JobSummary, RowStatus};
use crate::job_scheduler::{
    Admit, JobKind, JobScope, JobTicket, LaunchSpec, RemoveOnDrop, Selection,
};
use crate::job_trigger::JobTrigger;
use crate::json_keys::sorted_keys;
use crate::library_paths::UserArea;
use crate::log::Level;
use crate::role::assert_can_write;
use crate::settings::DEFAULT_PROVIDER_ID;
use crate::Core;

/// How many rows the list gives when the caller names no limit.
pub const DEFAULT_JOB_LIMIT: u32 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanUpdateArgs {
    pub root: String,
}

/// What an Update would do: the sources waiting to be digested, with the rows an Update holds
/// back for the user's choice among them (`content_status` `different` with no `rebuild`), and the
/// classes that owe work with no file to send (`synthesis_pending`).
///
/// A read: a viewer of a shared library may ask. It starts no job and needs no sign-in.
///
/// Errors: `NotFound` for a library that is not there, "Invalid path" for a link that leaves the
/// library, the worker's text, kind `Io`, for a library it can't plan.
pub fn plan_update(core: &Core, args: PlanUpdateArgs) -> Result<UpdatePlan, ApiError> {
    call(core, &PLAN_UPDATE, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::plan_update(&root, &area)?;
        let sub = vec![
            "plan-update".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        typed(worker_json(core, &sub)?)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListJobsArgs {
    pub root: String,
    /// How many rows, newest first; [`DEFAULT_JOB_LIMIT`] when `None`.
    pub limit: Option<u32>,
}

/// The newest jobs of a library. First the library's hold for a conflict is looked at and the rows
/// an app that closed left `running` or `queued` are ended, as v0.6.3 did; a failure of that is a
/// line in the log, not an error.
pub fn list_jobs(core: &Core, args: ListJobsArgs) -> Result<Vec<JobSummary>, ApiError> {
    call(core, &LIST_JOBS, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let hub = core.runner().hub();
        hub.refresh_conflict_hold(&root.to_string_lossy());
        if let Err(error) = hub.reconcile_library(&root) {
            core.log().log(
                Level::Warn,
                "jobs",
                &format!("could not end stale jobs: {error}"),
            );
        }
        hub.rows()
            .list(&root, args.limit.unwrap_or(DEFAULT_JOB_LIMIT))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetJobEventsArgs {
    pub root: String,
    pub job_id: String,
}

/// The lines a job printed, oldest first, as the worker printed them. A job the library has no row
/// for has none.
///
/// Errors: `Invalid` for a job id that is not one plain name.
pub fn get_job_events(core: &Core, args: GetJobEventsArgs) -> Result<Vec<JobEventRow>, ApiError> {
    call(core, &GET_JOB_EVENTS, args, |core, args| {
        paths::component(&args.job_id, "job id")?;
        let root = paths::existing_library(&args.root)?;
        core.runner().hub().rows().events(&root, &args.job_id)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelJobArgs {
    pub job_id: String,
}

/// Cancels one job: a waiting job leaves the queue and ends cancelled at once (what waited behind it
/// may start), a running one is told to stop and ends when its worker does. A job that is unknown or
/// has ended is `Ok` and left alone. Works whenever a job can still run, a quit included.
pub fn cancel_job(core: &Core, args: CancelJobArgs) -> Result<(), ApiError> {
    call(core, &CANCEL_JOB, args, |core, args| {
        core.runner().cancel(&args.job_id);
        Ok(())
    })
}

/// Cancels every waiting and every running job, in every library.
pub fn cancel_all_jobs(core: &Core) -> Result<(), ApiError> {
    call(core, &CANCEL_ALL_JOBS, (), |core, ()| {
        core.runner().cancel_all();
        Ok(())
    })
}

// --- start_update ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartUpdateArgs {
    pub root: String,
    /// The model, passed on as it is. With `provider` `None` it has to be one of the provider that
    /// [`crate::provider_choice::choose`] gives, whose `model_id` is the one that goes with it.
    pub model: String,
    /// The files to digest, each `<class>/<path>` with the page ranges to take. Empty: the classes
    /// an Update that was cancelled left with an unbuilt notebook.
    pub selections: Vec<Selection>,
    /// `watch` or `study`; anything else, or none, is a manual Update, as in v0.6.3.
    pub trigger: Option<String>,
    /// The provider to run with; `None` (or blank) follows [`crate::provider_choice`].
    pub provider: Option<String>,
}

/// One class of an Update and the files picked in it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassSelection {
    course: String,
    selections: Vec<Selection>,
}

/// The picked files by class (the first part of each path), in the order the classes first appear.
/// A path is refused as v0.6.3 refused it (blank, a `..` part, no class), and also when a part of
/// it is `.` or empty or it is absolute, as the library's resolver refuses it.
fn split_selections_by_class(selections: &[Selection]) -> Result<Vec<ClassSelection>, ApiError> {
    let mut classes: Vec<ClassSelection> = Vec::new();
    for selection in selections {
        let path = selection.path.trim();
        if path.is_empty() {
            return Err(ApiError::invalid("selection path: required"));
        }
        if Path::new(path)
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(ApiError::invalid(format!(
                "selection path: invalid `{path}`"
            )));
        }
        let Some((course, _)) = path.split_once('/') else {
            return Err(ApiError::invalid(format!(
                "selection path must include course: `{path}`"
            )));
        };
        let plain =
            !path.contains('\0') && path.split('/').all(|part| !part.is_empty() && part != ".");
        if course.is_empty() || !plain {
            return Err(ApiError::invalid(format!(
                "selection path: invalid `{path}`"
            )));
        }
        paths::course(course)?;
        match classes.iter_mut().find(|class| class.course == course) {
            Some(class) => class.selections.push(selection.clone()),
            None => classes.push(ClassSelection {
                course: course.to_string(),
                selections: vec![selection.clone()],
            }),
        }
    }
    Ok(classes)
}

/// The class `course` as its folder in `root` is spelled, when the file system folds case and the
/// caller spelled it another way: the entry of `root` that is the same file. A class that is not
/// there, or whose entry can't be found, keeps the spelling it was given.
fn stored_spelling(root: &Path, course: &str) -> String {
    let Ok(wanted) = fs::symlink_metadata(root.join(course)) else {
        return course.to_string();
    };
    let Ok(entries) = fs::read_dir(root) else {
        return course.to_string();
    };
    let mut same = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == course {
            return course.to_string();
        }
        let is_it = entry
            .metadata()
            .is_ok_and(|meta| meta.dev() == wanted.dev() && meta.ino() == wanted.ino());
        if is_it && same.is_none() {
            same = Some(name.to_string());
        }
    }
    same.unwrap_or_else(|| course.to_string())
}

/// `path` (`<class>/<rest>`) with its class spelled `course`. The worker knows a file only by the
/// spelling its folder has.
fn in_class(course: &str, path: &str) -> String {
    match path.trim().split_once('/') {
        Some((given, rest)) if given != course => format!("{course}/{rest}"),
        _ => path.to_string(),
    }
}

/// `classes` with each class as it is spelled on disk, in the paths of its files too; two spellings
/// of one class become one, with the files of both, at the place of the first.
fn on_disk_spelling(root: &Path, classes: Vec<ClassSelection>) -> Vec<ClassSelection> {
    let mut merged: Vec<ClassSelection> = Vec::new();
    for mut class in classes {
        let course = stored_spelling(root, &class.course);
        for selection in &mut class.selections {
            selection.path = in_class(&course, &selection.path);
        }
        match merged.iter_mut().find(|known| known.course == course) {
            Some(known) => known.selections.extend(class.selections),
            None => merged.push(ClassSelection {
                course,
                selections: class.selections,
            }),
        }
    }
    merged
}

/// A line of the library's own log, which belongs to no job.
fn library_line(core: &Core, root: &Path, line: &str) {
    core.runner().hub().emit(CoreEvent::Progress {
        job: None,
        root: root.to_path_buf(),
        line: WorkerEvent::parse(line),
    });
}

/// What one new job is made from.
struct NewJob<'a> {
    kind: JobKind,
    trigger: JobTrigger,
    selected_at: u128,
    /// The class the job waits for, as its folder is spelled.
    course: &'a str,
    /// What the row keeps of the model and the plan.
    model: &'a str,
    plan_json: &'a str,
    spec: LaunchSpec,
}

/// Makes the job's row and hands the job to the runner. The job is withdrawn, and its row ends
/// cancelled, when Arbor began to quit meanwhile.
fn make_and_submit(
    core: &Core,
    root: &Path,
    job: NewJob<'_>,
    go: &dyn Fn() -> bool,
) -> Result<String, ApiError> {
    if core.is_quitting() {
        return Err(ApiError::busy(crate::calls::QUITTING));
    }
    // The last look before the row is made: a start whose caller gave up on it makes nothing.
    if !go() {
        return Err(ApiError::busy(WITHDRAWN));
    }
    let runner = core.runner();
    let id = runner
        .hub()
        .rows()
        .create(
            root,
            job.trigger,
            job.model,
            job.plan_json,
            RowStatus::Queued,
        )?
        .0;
    let ticket = JobTicket {
        id: id.clone(),
        scope: JobScope::Class {
            root: root.to_string_lossy().into_owned(),
            course: job.course.to_string(),
        },
        selected_at: job.selected_at,
        kind: job.kind,
        trigger: job.trigger,
    };
    let admit = runner.submit(ticket, job.spec, job.course);
    if admit != Admit::Started && core.is_quitting() {
        // A job that waits now would never be released. One that began meanwhile is the quit's
        // to end, and it ends cancelled without starting.
        if let Some(next) = runner.hub().cancel_queued_job(&id) {
            runner.advance(next);
            return Err(ApiError::busy(crate::calls::QUITTING));
        }
    }
    Ok(id)
}

/// Starts an Update: one job for each class of the selection, in the order the classes first
/// appear, each running at once unless its class is busy, and then it waits its turn. With no
/// files, one job for each class an Update that was cancelled left with an unbuilt notebook. A
/// folder-watch trigger for a class that has a waiting watch job adds its files to that job. A
/// failure after the first job gives back the ids made so far and says in the library's log what
/// could not start.
///
/// With `provider` `None` the Update follows the library's choice of provider; nothing is made
/// before that provider's sign-in check has said yes.
///
/// Errors: `Invalid` for a path of the selection that has no class or leaves the library ("Invalid
/// path"), for a class that is not one plain name, an unknown provider and a viewer of a shared
/// library (v0.6.3's text); `NotFound` for a library that is not there; `Auth` with v0.6.3's text for
/// a provider that is signed out or whose check failed; `Busy` while Arbor quits.
pub fn start_update(core: &Core, args: StartUpdateArgs) -> Result<Vec<String>, ApiError> {
    start_update_if(core, args, Arc::new(|| true))
}

/// [`start_update`] for a caller that may give up on the start while it waits for the sign-in
/// check: `go` is asked once more for each class, just before its job's row is made, and for a
/// watch trigger also before its files join the class's waiting watch job. A `false` is `Busy`
/// [`WITHDRAWN`] with no row made and no file added for that class. Every check and the order of a
/// start are the same.
pub(crate) fn start_update_if(
    core: &Core,
    args: StartUpdateArgs,
    go: Go,
) -> Result<Vec<String>, ApiError> {
    call(core, &START_UPDATE, (args, go), |core, (args, go)| {
        let picked = if args.selections.is_empty() {
            None
        } else {
            Some(split_selections_by_class(&args.selections)?)
        };
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        for selection in &args.selections {
            paths::worker_may_read(&root, selection.path.trim())?;
        }
        let provider = provider_for(core, &root, args.provider.as_deref())?;
        let area = core.user_area(&root)?;
        // The job's worker plans the whole library again, whatever was picked.
        worker_files::plan_update(&root, &area)?;
        for class in picked.iter().flatten() {
            worker_files::job(&root, &area, &class.course)?;
        }
        core.require_sign_in(&provider)?;
        let classes = match picked {
            Some(classes) => classes,
            None => unbuilt_classes(core, &root, &area)?,
        };
        let classes = on_disk_spelling(&root, classes);

        let root_text = root.to_string_lossy().into_owned();
        let hub = core.runner().hub();
        hub.refresh_conflict_hold(&root_text);
        let trigger = JobTrigger::from_arg(args.trigger.as_deref());
        let selected_at = job_rows::selected_at(core.clock());
        let mut ids = Vec::new();
        // Whether files of a class joined a watch job that waits.
        let mut joined = false;
        for class in classes {
            let course = class.course.clone();
            let how = UpdateStart {
                model: &args.model,
                provider: &provider,
                trigger,
                selected_at,
                go: &*go,
            };
            let watch = trigger == JobTrigger::Watch;
            // Files that join a waiting watch job are more work for it, as a new job is: they are
            // asked for like one, before anything is added.
            let started = if watch && !go() {
                Err(ApiError::busy(WITHDRAWN))
            } else if watch
                && hub.merge_into_queued_watch_job(&root_text, &class.course, &class.selections)
            {
                library_line(
                    core,
                    &root,
                    &format!(
                        "Folder watch: {} already queued; new files will be included.",
                        class.course
                    ),
                );
                joined = true;
                continue;
            } else {
                start_class_update(core, &root, &how, class)
            };
            match started {
                Ok(id) => ids.push(id),
                // The jobs that were made go on: their ids are given back and the log says what
                // failed. So for a start withdrawn after files joined a waiting job: told that the
                // whole start was withdrawn, the caller would offer those files a second time.
                Err(error) if !ids.is_empty() || (joined && error.message == WITHDRAWN) => {
                    library_line(core, &root, &format!("Could not start {course}: {error}"));
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(ids)
    })
}

/// The classes an Update that was cancelled left with an unbuilt notebook, as the worker's plan
/// names them.
fn unbuilt_classes(
    core: &Core,
    root: &Path,
    area: &UserArea,
) -> Result<Vec<ClassSelection>, ApiError> {
    let sub = vec![
        "plan-update".to_string(),
        "--root".to_string(),
        root.to_string_lossy().into_owned(),
    ];
    let plan: UpdatePlan = typed(worker_json(core, &sub)?)?;
    plan.synthesis_pending
        .into_iter()
        .map(|course| {
            paths::course(&course)?;
            worker_files::job(root, area, &course)?;
            Ok(ClassSelection {
                course,
                selections: Vec::new(),
            })
        })
        .collect()
}

/// What every class of one Update start has in common.
#[derive(Clone, Copy)]
struct UpdateStart<'a> {
    model: &'a str,
    provider: &'a str,
    trigger: JobTrigger,
    selected_at: u128,
    /// Asked once more just before the job's row is made.
    go: &'a dyn Fn() -> bool,
}

fn start_class_update(
    core: &Core,
    root: &Path,
    how: &UpdateStart<'_>,
    class: ClassSelection,
) -> Result<String, ApiError> {
    let UpdateStart {
        model,
        provider,
        trigger,
        selected_at,
        go,
    } = *how;
    let plan_json = sorted_keys(&serde_json::json!({
        "selections": class.selections,
        "courses": [class.course],
    }))
    .to_string();
    let spec = LaunchSpec::Update {
        root: root.to_string_lossy().into_owned(),
        model: model.to_string(),
        provider: provider.to_string(),
        selections: class.selections.clone(),
        courses: vec![class.course.clone()],
        trigger,
    };
    make_and_submit(
        core,
        root,
        NewJob {
            kind: JobKind::Update,
            trigger,
            selected_at,
            course: &class.course,
            model,
            plan_json: &plan_json,
            spec,
        },
        go,
    )
}

// --- start_study_job ---------------------------------------------------------------------------

/// The skills a study job makes.
pub const STUDY_SKILLS: [&str; 5] = ["flashcards", "quiz", "concepts", "diagrams", "citations"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartStudyJobArgs {
    pub root: String,
    pub course: String,
    /// One of [`STUDY_SKILLS`].
    pub skill: String,
    pub force: Option<bool>,
    /// The model. None or blank: the offline fake provider runs, no provider is asked and no
    /// sign-in is checked. With `provider` `None` it has to be one of the provider that
    /// [`crate::provider_choice::choose`] gives, whose `model_id` is the one that goes with it.
    pub model: Option<String>,
    /// The provider to run with; `None` (or blank) follows [`crate::provider_choice`].
    pub provider: Option<String>,
    /// Limits flashcards or a quiz to these digests (`<class>/digests/<file>.md`).
    pub digests: Option<Vec<String>>,
    /// Chat text to make flashcards or a quiz from, with at least one digest.
    pub from_text: Option<String>,
    /// The whole-class deck or quiz that covers every topic.
    pub thorough: Option<bool>,
}

/// Starts a study job for one class and gives its id. The job waits for its class like an Update.
///
/// With a model, and `provider` `None`, the job follows the library's choice of provider and
/// nothing is made before that provider's sign-in check has said yes. The chat text of `from_text`
/// is kept in a file that belongs to the job: it is gone when the job ends, is cancelled while it
/// waits, or the start fails.
///
/// Errors: `Invalid` for a class that is not one plain name, an unknown skill or provider, a
/// digest that is not one of the class, a `from_text` that is blank, too long or has no digest or
/// the wrong skill, and a viewer of a shared library (v0.6.3's text); `NotFound` for a library that
/// is not there; `Auth` with v0.6.3's text for a provider that is signed out or whose check
/// failed; `Busy` while Arbor quits.
pub fn start_study_job(core: &Core, args: StartStudyJobArgs) -> Result<String, ApiError> {
    start_study_job_if(core, args, Arc::new(|| true))
}

/// What a start asks, just before it makes a job's row (or adds files to a waiting watch job),
/// whether it is still wanted. What the caller does about a `false` is its own to judge: the user's
/// own calls pass one that always says yes.
pub(crate) type Go = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a start says when [`Go`] said no: a follow-up that was given up on starts nothing.
pub(crate) const WITHDRAWN: &str = "Not started: the follow-up that asked for it was given up.";

/// [`start_study_job`] for a caller that may give up on the start while it waits for the sign-in
/// check: `go` is asked once more just before the job's row is made, and a `false` is `Busy`
/// [`WITHDRAWN`] with nothing made. Every check and the order of a start are the same.
pub(crate) fn start_study_job_if(
    core: &Core,
    args: StartStudyJobArgs,
    go: Go,
) -> Result<String, ApiError> {
    call(core, &START_STUDY_JOB, (args, go), |core, (args, go)| {
        paths::course(&args.course)?;
        if !STUDY_SKILLS.contains(&args.skill.as_str()) {
            return Err(ApiError::invalid(format!(
                "unknown study skill: {}",
                args.skill
            )));
        }
        let given = args
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if given.is_some() {
            providers::provider_id(given)?;
        }
        let model = normalize_study_model(args.model.clone());
        let from_text =
            resolve_study_from_text(&args.skill, &args.digests, args.from_text.as_deref())?;
        let digests = resolve_study_job_digests(&args.course, &args.skill, args.digests.clone())?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        worker_files::job(&root, &core.user_area(&root)?, &args.course)?;
        // With no model nothing is asked of a provider: the job runs the offline fake one.
        let provider = match &model {
            Some(_) => {
                let provider = provider_for(core, &root, given)?;
                core.require_sign_in(&provider)?;
                provider
            }
            None => given.unwrap_or(DEFAULT_PROVIDER_ID).to_string(),
        };
        let course = stored_spelling(&root, &args.course);
        let digests: Option<Vec<String>> =
            digests.map(|forms| forms.iter().map(|form| in_class(&course, form)).collect());
        let plan_json = sorted_keys(&serde_json::json!({
            "course": course,
            "skill": args.skill,
            "force": args.force.unwrap_or(false),
            "thorough": args.thorough.unwrap_or(false),
            "digests": digests,
        }))
        .to_string();
        // From here the file is the launch spec's: it goes when the job ends or is cancelled
        // while it waits, and with this call when the start fails before the job is queued.
        let from_text_file = match from_text {
            Some(text) => Some(RemoveOnDrop(write_from_text_temp(core.job_files(), &text)?)),
            None => None,
        };
        let root_text = root.to_string_lossy().into_owned();
        core.runner().hub().refresh_conflict_hold(&root_text);
        let spec = LaunchSpec::Study {
            root: root_text,
            course: course.clone(),
            skill: args.skill.clone(),
            force: args.force.unwrap_or(false),
            thorough: args.thorough.unwrap_or(false),
            digests: digests.unwrap_or_default(),
            model: model.clone().unwrap_or_default(),
            provider,
            from_text_file,
        };
        make_and_submit(
            core,
            &root,
            NewJob {
                kind: JobKind::Study,
                trigger: JobTrigger::Study,
                selected_at: job_rows::selected_at(core.clock()),
                course: &course,
                model: model.as_deref().unwrap_or("fake"),
                plan_json: &plan_json,
                spec,
            },
            &*go,
        )
    })
}
