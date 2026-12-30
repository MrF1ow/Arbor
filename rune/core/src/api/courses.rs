//! The courses group: the class settings (icon, colour, exam date and the unit each lecture is
//! filed under, in `.arbor/courses.json`, which the worker writes and Core reads), the import
//! of picked files into a class with the check that comes before it, and the commands that act on
//! a lecture or a source (Replace, New lecture, Keep progress: see [`crate::api::lectures`]).

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::api::paths;
use crate::api::{
    call, typed, worker_files, worker_json, CLASSIFY_IMPORT, IMPORT_SOURCES, READ_COURSE_META,
    SET_COURSE_META,
};
use crate::course_meta::{course_meta_fields_for_command, read_course_meta as read_courses_file};
use crate::error::ApiError;
use crate::import::picked::{Picked, ReadHooks};
use crate::import::{self, ImportEnv, ImportRequest};
use crate::job_scheduler::RemoveOnDrop;
use crate::library_paths::resolve_in_root;
use crate::role::assert_can_write;
use crate::Core;

pub use crate::api::lectures::{
    apply_auto_names, keep_progress, rename_lecture, replace_lecture, split_source,
    ApplyAutoNamesArgs, AutoNamesResult, KeepProgressArgs, RenameLectureArgs, RenameLectureResult,
    ReplaceLectureArgs, ReplaceLectureResult, ReplaceRemoved, SourceMove, SplitSourceArgs,
};
pub use crate::import::ImportChoice;

/// What is set for one class. What a file holds beyond these fields is in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CourseMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exam_date: Option<String>,
    /// The unit of each digest (`digests/<file>.md`) that was filed by hand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CourseMeta {
    /// One class's entry of the file. A field of the wrong type reads as not set, and so does
    /// everything of an entry that is no object: it hides nothing else of the class or the file.
    fn of(entry: Value) -> CourseMeta {
        let Value::Object(mut fields) = entry else {
            return CourseMeta::default();
        };
        let mut text = |name: &str| match fields.remove(name) {
            Some(Value::String(text)) => Some(text),
            _ => None,
        };
        let (icon, color, exam_date) = (text("icon"), text("color"), text("exam_date"));
        let units = match fields.remove("units") {
            Some(Value::Object(units)) => Some(
                units
                    .into_iter()
                    .filter_map(|(digest, unit)| match unit {
                        Value::String(unit) => Some((digest, unit)),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        };
        CourseMeta {
            icon,
            color,
            exam_date,
            units,
            extra: fields,
        }
    }
}

/// What is set for each class, by class name.
pub type CourseMetas = BTreeMap<String, CourseMeta>;

/// The settings in a `courses` object, from the file or as the worker prints it.
fn course_metas(courses: BTreeMap<String, Value>) -> CourseMetas {
    courses
        .into_iter()
        .map(|(course, entry)| (course, CourseMeta::of(entry)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadCourseMetaArgs {
    pub root: String,
}

/// The settings of every class that has any. A file that is missing or is not what it should be
/// reads as no settings, a field of the wrong type as not set, and neither is ever repaired.
///
/// Errors: `Invalid` "Invalid path" when the file leads out of the library.
pub fn read_course_meta(core: &Core, args: ReadCourseMetaArgs) -> Result<CourseMetas, ApiError> {
    call(core, &READ_COURSE_META, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let value = read_courses_file(&root)?;
        Ok(course_metas(typed(value)?))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCourseMetaArgs {
    pub root: String,
    pub course: String,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub exam_date: Option<String>,
    pub units: Option<BTreeMap<String, String>>,
}

/// Changes the settings of one class and returns the settings of every class. With only `icon`
/// and `color` both are set (`None` clears); once `exam_date` or `units` is given, only what is
/// given changes, and `exam_date: Some("")` or empty `units` clears.
///
/// Errors: `Invalid` for a class that is not one plain name and, for a viewer of a shared library,
/// v0.6.3's refusal (before anything is read or made); "Invalid path" for a link that leaves the
/// library; the worker's text for a value it refuses.
pub fn set_course_meta(core: &Core, args: SetCourseMetaArgs) -> Result<CourseMetas, ApiError> {
    call(core, &SET_COURSE_META, args, |core, args| {
        paths::course(&args.course)?;
        let root = paths::existing_library(&args.root)?;
        let units: Option<Map<String, Value>> = args.units.as_ref().map(|units| {
            units
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect()
        });
        let fields = course_meta_fields_for_command(
            args.icon.as_deref(),
            args.color.as_deref(),
            args.exam_date.as_deref(),
            units.as_ref(),
        )?;
        assert_can_write(core.git(), &root)?;
        worker_files::course_meta(&root)?;
        let sub = vec![
            "course-meta".to_string(),
            "set".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
            "--course".to_string(),
            args.course.clone(),
            "--fields".to_string(),
            fields,
        ];
        Ok(course_metas(typed(worker_json(core, &sub)?)?))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSourcesArgs {
    pub root: String,
    pub course: String,
    /// The files to import, each a regular file anywhere on this machine (links are followed).
    pub paths: Vec<String>,
    /// A folder of the class to import into; made when it is not there.
    pub subfolder: Option<String>,
    /// What to do with each clashing pick. The choice is one of the five words, so "Invalid
    /// choice" can't come from here. A path that was not picked is ignored; with no choice a
    /// clashing file is kept as a second file and nothing is overwritten.
    pub choices: Option<HashMap<String, ImportChoice>>,
}

/// Imports the picked files into a class and gives the names they are stored under: a file
/// already in the import folder under its own name, a copy under the next free name when its name
/// is taken, none for a skipped one. See [`crate::import`] for what each choice does and what a
/// failed import leaves.
///
/// Errors: `Invalid` for a class or subfolder that is not one plain name, a pick that is not a
/// regular file ("Can't read <name>: not a file") or not a PDF, PPTX or DOCX, and a link that
/// leaves the library ("Invalid path"); `NotFound` for a library or class that is not there;
/// `Busy` when the library's repo lock stays held ("The library is busy. Try again in a moment.")
/// or a job works in the class and a stored file would be written over; `Io` when a picked file
/// changes while it is read ("<name> changed while it was being read. Try again."), the flags file
/// is damaged or locked, or a copy fails.
pub fn import_sources(core: &Core, args: ImportSourcesArgs) -> Result<Vec<String>, ApiError> {
    call(core, &IMPORT_SOURCES, args, |core, args| {
        import::validate_course(&args.course)?;
        if let Some(subfolder) = &args.subfolder {
            paths::component(subfolder, "subfolder")?;
        }
        let root = paths::existing_library(&args.root)?;
        // The files it stores are not new files for the watch to report: it is not believed until
        // a while after the import ends.
        let _window = core.watch_window(&root);
        let root_text = root.to_string_lossy().into_owned();
        let busy = || {
            core.runner()
                .hub()
                .read(|jobs| jobs.is_active_for(&root_text, Some(&args.course)))
        };
        let names = core.user_names();
        let waits = core.lock_waits();
        let hooks = ReadHooks::none();
        let setup = ImportEnv {
            git: core.git(),
            names: &names,
            class_busy: &busy,
            repo_lock_wait: waits.import_repo_lock,
            flags_lock_wait: waits.flags_lock,
            hooks: &hooks,
        };
        let choices = args.choices.clone().unwrap_or_default();
        let stored = import::import_sources(
            &ImportRequest {
                root: &root,
                course: &args.course,
                paths: &args.paths,
                subfolder: args.subfolder.as_deref(),
                choices: &choices,
            },
            &setup,
        )?;
        // The library wants a plan for what it holds now, whether or not the folder watch is on.
        core.imported(&root);
        Ok(stored)
    })
}

/// What the content check says of a picked file that has the name of a stored source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportStatus {
    /// The same bytes as the stored source's latest version.
    Same,
    /// Every page that was digested is in the new file.
    ContainsOld,
    Different,
    /// The stored file was never digested.
    NotDigested,
    /// A word this version does not know. The v0.6.3 screen offers such a row only to keep both or
    /// skip, and never to overwrite.
    Other(String),
}

impl ImportStatus {
    pub fn as_str(&self) -> &str {
        match self {
            ImportStatus::Same => "same",
            ImportStatus::ContainsOld => "contains_old",
            ImportStatus::Different => "different",
            ImportStatus::NotDigested => "not_digested",
            ImportStatus::Other(word) => word,
        }
    }
}

impl Serialize for ImportStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ImportStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        Ok(match word.as_str() {
            "same" => ImportStatus::Same,
            "contains_old" => ImportStatus::ContainsOld,
            "different" => ImportStatus::Different,
            "not_digested" => ImportStatus::NotDigested,
            _ => ImportStatus::Other(word),
        })
    }
}

/// A lecture of a stored source: its digest file and the title it is listed under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportLecture {
    pub digest_file: String,
    pub title: String,
}

/// The answer for one picked file, matched to the pick by `path`, which is the string it was given.
/// With no clash `status` and both page counts are `None` and `lectures` is empty. `error` is set
/// when the file could not be read: its `status` is then `Different`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCheck {
    pub path: String,
    pub name: String,
    pub clash: bool,
    #[serde(default)]
    pub status: Option<ImportStatus>,
    #[serde(default)]
    pub old_pages: Option<u64>,
    #[serde(default)]
    pub new_pages: Option<u64>,
    pub lectures: Vec<ImportLecture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifyImportArgs {
    pub root: String,
    pub course: String,
    pub paths: Vec<String>,
    pub subfolder: Option<String>,
}

/// Checks picked files against the class's sources by name and content, one row for each pick in
/// the order given. It only reads: the import dialog asks before `import_sources`. The worker runs
/// on this machine for every library, a remote one included.
///
/// Errors: `Invalid` for a class or subfolder that is not one plain name, a pick that is not a
/// regular file ("Can't read <name>: not a file"), and a link that leaves the library ("Invalid
/// path"); the worker is not started for any of them. `NotFound` for a library or class that is
/// not there. `Io` with the worker's text when the check fails (a manifest it can't read), or
/// "invalid worker json: <why>" when a row lacks a field the worker always prints.
pub fn classify_import(
    core: &Core,
    args: ClassifyImportArgs,
) -> Result<Vec<ImportCheck>, ApiError> {
    call(core, &CLASSIFY_IMPORT, args, |core, args| {
        import::validate_course(&args.course)?;
        if let Some(subfolder) = &args.subfolder {
            import::validate_subfolder(subfolder)?;
        }
        let root = paths::existing_library(&args.root)?;
        match resolve_in_root(&root, &args.course) {
            Ok(class) if class.is_dir() => {}
            Ok(_) => return Err(class_not_found(&args.course)),
            Err(e) if e.kind == crate::ErrorKind::NotFound => {
                return Err(class_not_found(&args.course))
            }
            Err(e) => return Err(e),
        }
        let hooks = ReadHooks::none();
        for pick in &args.paths {
            drop(Picked::open(Path::new(pick), &hooks)?);
        }
        worker_files::classify_import(&root, &args.course, args.subfolder.as_deref(), &args.paths)?;
        // The picked paths go in a private file, so a long list can't overflow the worker's
        // arguments; the file is removed on every way out of this function.
        let list = write_paths_file(core.job_files(), &args.paths)?;
        let mut sub = vec![
            "classify-import".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
            "--course".to_string(),
            args.course.clone(),
        ];
        if let Some(subfolder) = &args.subfolder {
            sub.extend(["--subfolder".to_string(), subfolder.clone()]);
        }
        sub.extend([
            "--files-file".to_string(),
            list.0.to_string_lossy().into_owned(),
        ]);
        typed(worker_json(core, &sub)?)
    })
}

fn class_not_found(course: &str) -> ApiError {
    ApiError::not_found(format!("Class not found: {course}"))
}

/// The picked paths as a JSON array in a new file of `dir` that only its owner can read, made
/// exclusively. The file is removed when the guard drops, and at once when writing it fails.
fn write_paths_file(dir: &Path, paths: &[String]) -> Result<RemoveOnDrop, ApiError> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let io = |error: std::io::Error| ApiError::io(error.to_string());
    std::fs::create_dir_all(dir).map_err(io)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| ApiError::io(e.to_string()))?
        .as_nanos();
    let path: PathBuf = dir.join(format!(
        "arbor-classify-{nanos:x}-{}.json",
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    let guard = RemoveOnDrop(path);
    let bytes = serde_json::to_vec(paths).map_err(|e| ApiError::io(e.to_string()))?;
    file.write_all(&bytes).map_err(io)?;
    Ok(guard)
}
