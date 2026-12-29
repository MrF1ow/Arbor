//! The study group: flashcard and quiz progress, adding a card, today's plan and the task list of a
//! class's study plan.
//!
//! Progress is a file Core reads and writes itself ([`crate::progress_files`]); a viewer of a shared
//! library saves their own progress as anyone does. The rest runs the Python worker with v0.6.3's
//! arguments until its module is ported: `append_card` writes the shared deck, so a viewer is
//! refused it before the worker is asked, and `study_plan_toggle` is a per-user record, so a viewer
//! may use it.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::api::paths;
use crate::api::{
    call, provider_for, typed, worker_files, worker_json, APPEND_CARD, READ_FLASHCARD_PROGRESS,
    READ_QUIZ_PROGRESS, STUDY_PLAN, STUDY_PLAN_STATUS, STUDY_PLAN_TOGGLE, STUDY_TODAY,
    WRITE_FLASHCARD_PROGRESS, WRITE_QUIZ_PROGRESS,
};
use crate::error::ApiError;
use crate::names::is_reserved_course_name;
use crate::progress_files::{self, Kind, ProgressFile};
use crate::role::assert_can_write;
use crate::Core;

// --- what the worker prints ---------------------------------------------------------------------

/// A field of a worker's answer that the worker can leave out, print as `null` or print as another
/// type than the one it has when it holds something (a topic's heading comes from a file of the
/// class, a row's numbers are not worked out for a class the worker could not read): it is the
/// field's default then, and the answer is a good one all the same.
fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

// --- progress ----------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFlashcardProgressArgs {
    pub root: String,
    pub course: String,
}

fn read_progress(
    core: &Core,
    root: &str,
    course: &str,
    kind: Kind,
) -> Result<ProgressFile, ApiError> {
    paths::course(course)?;
    let root = paths::existing_library(root)?;
    let area = core.user_area(&root)?;
    progress_files::read(&root, &area, course, kind)
}

fn write_progress(
    core: &Core,
    root: &str,
    course: &str,
    kind: Kind,
    data: &ProgressFile,
) -> Result<(), ApiError> {
    paths::course(course)?;
    let root = paths::existing_library(root)?;
    let area = core.user_area(&root)?;
    progress_files::write(&root, &area, course, kind, data)
}

/// The user's flashcard progress of a class: every card's counts by id, `{}` when there is none.
///
/// Errors: `Io` for a file that is not a JSON object; "Invalid path" for a link that leaves the
/// library.
pub fn read_flashcard_progress(
    core: &Core,
    args: ReadFlashcardProgressArgs,
) -> Result<ProgressFile, ApiError> {
    call(core, &READ_FLASHCARD_PROGRESS, args, |core, args| {
        read_progress(core, &args.root, &args.course, Kind::Flashcards)
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct WriteFlashcardProgressArgs {
    pub root: String,
    pub course: String,
    pub data: ProgressFile,
}

/// Replaces the user's flashcard progress of a class. A viewer of a shared library may.
pub fn write_flashcard_progress(
    core: &Core,
    args: WriteFlashcardProgressArgs,
) -> Result<(), ApiError> {
    call(core, &WRITE_FLASHCARD_PROGRESS, args, |core, args| {
        write_progress(core, &args.root, &args.course, Kind::Flashcards, &args.data)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadQuizProgressArgs {
    pub root: String,
    pub course: String,
}

/// The user's quiz progress of a class: every question's counts by id, `{}` when there is none.
pub fn read_quiz_progress(
    core: &Core,
    args: ReadQuizProgressArgs,
) -> Result<ProgressFile, ApiError> {
    call(core, &READ_QUIZ_PROGRESS, args, |core, args| {
        read_progress(core, &args.root, &args.course, Kind::Quiz)
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct WriteQuizProgressArgs {
    pub root: String,
    pub course: String,
    pub data: ProgressFile,
}

/// Replaces the user's quiz progress of a class. A viewer of a shared library may.
pub fn write_quiz_progress(core: &Core, args: WriteQuizProgressArgs) -> Result<(), ApiError> {
    call(core, &WRITE_QUIZ_PROGRESS, args, |core, args| {
        write_progress(core, &args.root, &args.course, Kind::Quiz, &args.data)
    })
}

// --- append_card -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendCardArgs {
    pub root: String,
    pub course: String,
    pub front: String,
    pub back: String,
    pub digest: String,
    pub heading: Option<String>,
    pub page: Option<String>,
}

/// Where a card came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSource {
    pub digest: String,
    #[serde(default, deserialize_with = "or_default")]
    pub heading: Option<String>,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<String>,
}

/// A card as the worker prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flashcard {
    pub id: String,
    pub front: String,
    pub back: String,
    #[serde(default, deserialize_with = "or_default")]
    pub tags: Vec<String>,
    pub source: CardSource,
}

/// The arguments of `append-card`, as v0.6.3 built them: the texts are passed as they are (the
/// worker trims them), the heading and page only when they are not blank once trimmed.
fn append_card_argv(args: &AppendCardArgs, root: &Path) -> Vec<String> {
    let mut argv: Vec<String> = [
        "append-card",
        "--root",
        &root.to_string_lossy(),
        "--course",
        &args.course,
        "--front",
        &args.front,
        "--back",
        &args.back,
        "--digest",
        &args.digest,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    for (flag, value) in [("--heading", &args.heading), ("--page", &args.page)] {
        if let Some(text) = value.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            argv.push(flag.to_string());
            argv.push(text.to_string());
        }
    }
    argv
}

/// The three texts a card needs: v0.6.3's refusal of a blank one, before anything else.
fn check_texts(args: &AppendCardArgs) -> Result<(), ApiError> {
    for (text, name) in [
        (&args.front, "front"),
        (&args.back, "back"),
        (&args.digest, "digest"),
    ] {
        if text.trim().is_empty() {
            return Err(ApiError::invalid(format!("{name} is required")));
        }
    }
    Ok(())
}

/// Whether the worker would accept `digest` as `digests/<file>.md`: only then does it read it.
fn worker_reads_digest(digest: &str) -> bool {
    let parts: Vec<&str> = digest.split('/').collect();
    !digest.contains('\\')
        && !digest.contains("..")
        && !digest.starts_with('/')
        && digest.ends_with(".md")
        && parts.len() == 2
        && parts[0] == "digests"
        && !parts[1].is_empty()
}

/// Adds one card to a class's deck and returns it.
///
/// Errors: `Invalid` "front is required" (also back, digest) for a blank text, for a class that is
/// not one plain name, for a viewer of a shared library (v0.6.3's refusal, before the worker is
/// asked and before any file is made), and "Invalid path" for a link that leaves the library; the
/// worker's text, kind `Io`, for a card it refuses.
pub fn append_card(core: &Core, args: AppendCardArgs) -> Result<Flashcard, ApiError> {
    call(core, &APPEND_CARD, args, |core, args| {
        check_texts(&args)?;
        paths::course(&args.course)?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let area = core.user_area(&root)?;
        worker_files::append_card(
            &root,
            &area,
            &args.course,
            if worker_reads_digest(&args.digest) {
                &args.digest
            } else {
                "digests"
            },
        )?;
        let sub = append_card_argv(&args, &root);
        typed(worker_json(core, &sub)?)
    })
}

// --- study_today -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyTodayArgs {
    pub root: String,
    /// The instant "today" is worked out at (ISO 8601); Core's clock when blank or absent.
    pub now: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanProgress {
    pub done: u64,
    pub total: u64,
}

/// One class of the Today screen. `error` is set when the worker could not read the class; the
/// other fields are then empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodayCourse {
    pub course: String,
    #[serde(default, deserialize_with = "or_default")]
    pub digest_count: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub due_ids: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub deck_count: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub mastered: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub mastery: Option<f64>,
    #[serde(default, deserialize_with = "or_default")]
    pub exam_date: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub days_to_exam: Option<i64>,
    #[serde(default, deserialize_with = "or_default")]
    pub plan: Option<PlanProgress>,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeakTopic {
    pub course: String,
    #[serde(default, deserialize_with = "or_default")]
    pub label: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub digest: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub heading: Option<String>,
    pub wrong_rate: f64,
    pub wrong: u64,
    pub correct: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accuracy {
    pub correct: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuizAccuracy {
    pub this_week: Accuracy,
    pub last_week: Accuracy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextExam {
    pub course: String,
    pub exam_date: String,
    pub days_to_exam: i64,
}

/// The Today summary of one library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StudyToday {
    pub courses: Vec<TodayCourse>,
    pub weak_topics: Vec<WeakTopic>,
    pub quiz_accuracy: QuizAccuracy,
    pub next_exam: Option<NextExam>,
}

/// Today across every class of the library: what is due, what is weak, the quiz accuracy of this
/// week and last, and the next exam. The worker commits the progress it finds changed.
pub fn study_today(core: &Core, args: StudyTodayArgs) -> Result<StudyToday, ApiError> {
    call(core, &STUDY_TODAY, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::study_today(&root, &area)?;
        let mut sub = vec![
            "study-today".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        // The bridge adds Core's clock when no `--now` is here.
        if let Some(now) = args.now.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            sub.push("--now".to_string());
            sub.push(now.to_string());
        }
        typed(worker_json(core, &sub)?)
    })
}

// --- the plan's tasks --------------------------------------------------------------------------

/// A class for the plan commands: v0.6.3's own texts.
fn plan_course(course: &str) -> Result<(), ApiError> {
    paths::component(course, "course")?;
    if is_reserved_course_name(course) {
        return Err(ApiError::invalid(format!(
            "{course} is a reserved name and cannot be used as a class"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTask {
    pub id: String,
    pub text: String,
    pub done: bool,
}

/// The tasks of a class's plan and how many are done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStatus {
    pub done: u64,
    pub total: u64,
    pub tasks: Vec<PlanTask>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyPlanToggleArgs {
    pub root: String,
    pub course: String,
    pub task: String,
    pub done: bool,
}

/// Marks one task of the plan done or not done, for the user. A viewer of a shared library may.
///
/// Errors: `Invalid` "task must be a 10-character hex id" for an id that is not 10 characters of
/// `0-9a-f`; the worker's text for a class with no plan or a task the plan does not have.
pub fn study_plan_toggle(core: &Core, args: StudyPlanToggleArgs) -> Result<PlanStatus, ApiError> {
    call(core, &STUDY_PLAN_TOGGLE, args, |core, args| {
        plan_course(&args.course)?;
        if args.task.len() != 10
            || !args
                .task
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(ApiError::invalid("task must be a 10-character hex id"));
        }
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::plan_toggle(&root, &area, &args.course)?;
        let sub: Vec<String> = [
            "study-plan",
            "--root",
            &root.to_string_lossy(),
            "--course",
            &args.course,
            "toggle",
            "--task",
            &args.task,
            "--done",
            if args.done { "true" } else { "false" },
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        typed(worker_json(core, &sub)?)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyPlanStatusArgs {
    pub root: String,
    pub course: String,
}

/// The tasks of a class's plan and which are done; none when the class has no plan.
pub fn study_plan_status(core: &Core, args: StudyPlanStatusArgs) -> Result<PlanStatus, ApiError> {
    call(core, &STUDY_PLAN_STATUS, args, |core, args| {
        plan_course(&args.course)?;
        let root = paths::existing_library(&args.root)?;
        let area = core.user_area(&root)?;
        worker_files::plan_status(&root, &area, &args.course)?;
        let sub: Vec<String> = [
            "study-plan",
            "--root",
            &root.to_string_lossy(),
            "--course",
            &args.course,
            "status",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        typed(worker_json(core, &sub)?)
    })
}

// --- study_plan --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyPlanArgs {
    pub root: String,
    pub course: String,
    /// The provider to plan with; `None` (or blank) follows [`crate::provider_choice`].
    pub provider: Option<String>,
    /// The model, passed on as it is. With `provider` `None` it has to be one of the provider that
    /// [`crate::provider_choice::choose`] gives, whose `model_id` is the one that goes with it.
    pub model: String,
    /// `YYYY-MM-DD`; blank or `None` keeps the class's own, and a date given is stored as the
    /// class's exam date.
    pub exam_date: Option<String>,
}

/// Where the plan was written, as the worker prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudyPlanFile {
    /// `<class>/study/plan.md`.
    pub path: String,
    /// Its size in bytes.
    pub bytes: u64,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// An exam date as v0.6.3 checked it before the worker was asked: ten characters, `YYYY-MM-DD`.
/// Blank is no date. (The worker also refuses a day that is not on the calendar.)
fn exam_date(text: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(at, byte)| at == 4 || at == 7 || byte.is_ascii_digit());
    if shaped {
        Ok(Some(text.to_string()))
    } else {
        Err(ApiError::invalid("exam date must be YYYY-MM-DD"))
    }
}

/// Makes the study plan of a class with a model, writes it as `<class>/study/plan.md` and commits it.
///
/// With `provider` `None` the plan follows the library's choice of provider (the settings'
/// override for the library, the provider the shared library names, the settings' own). Nothing
/// is asked of the worker, written or committed before that provider's sign-in check has said yes.
///
/// Errors: `Invalid` "model is required" for a blank model, "exam date must be YYYY-MM-DD", an
/// unknown provider, a class that is not one plain name, a viewer of a shared library (v0.6.3's
/// text) and "Invalid path" for a link that leaves the library; `NotFound` for a library that is
/// not there; `Auth` with v0.6.3's text for a provider that is signed out or whose check failed
/// ([`Core::require_sign_in`]); the worker's text, kind `Io`, for a plan it refuses.
pub fn study_plan(core: &Core, args: StudyPlanArgs) -> Result<StudyPlanFile, ApiError> {
    call(core, &STUDY_PLAN, args, |core, args| {
        paths::course(&args.course)?;
        if args.model.trim().is_empty() {
            return Err(ApiError::invalid("model is required"));
        }
        let date = exam_date(args.exam_date.as_deref())?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let provider = provider_for(core, &root, args.provider.as_deref())?;
        let area = core.user_area(&root)?;
        worker_files::study_plan(&root, &area, &args.course, date.is_some())?;
        core.require_sign_in(&provider)?;
        let mut sub: Vec<String> = [
            "study-plan",
            "--root",
            &root.to_string_lossy(),
            "--course",
            &args.course,
            "--provider",
            &provider,
            "--model",
            &args.model,
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        if let Some(date) = date {
            sub.push("--exam-date".to_string());
            sub.push(date);
        }
        typed(worker_json(core, &sub)?)
    })
}
