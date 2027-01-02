//! The digest group: a class's lectures, the files the screens read, and how far each lecture has
//! been read.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::api::paths;
use crate::api::{
    call, typed, LIST_DIGESTS, READ_MARKDOWN, READ_READING_STATE, READ_STUDY_JSON,
    STUDY_ARTIFACT_STALE, WRITE_READING_STATE,
};
use crate::course_meta::read_course_meta;
use crate::error::{ApiError, ErrorKind};
use crate::library_paths::resolve_in_root;
use crate::log::Level;
use crate::reading_state::ReadingState;
use crate::Core;

// --- list_digests ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListDigestsArgs {
    pub root: String,
    pub course: String,
}

/// One lecture of a class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestInfo {
    /// The digest's first heading, or its date when it has none.
    pub title: String,
    /// The file's name without `.md`; a name that starts with `<day>T<hhmm>` reads `<day> · <hh>:<mm>`.
    pub date: String,
    /// `<class>/digests/<file>.md`.
    pub path: String,
    pub unit: Option<String>,
    pub source_path: Option<String>,
}

#[derive(Deserialize)]
struct CourseManifest {
    records: Option<Vec<DigestRecord>>,
}

#[derive(Deserialize)]
struct DigestRecord {
    source_path: Option<String>,
    digest_file: Option<String>,
}

/// `<class>/arbor-course.json`: what the worker recorded of each digest. A file that is missing or
/// isn't what it should be gives none, as in v0.6.3; one that leads out of the library is refused.
fn course_manifest(root: &Path, course: &str) -> Result<Option<CourseManifest>, ApiError> {
    let path = match resolve_in_root(root, Path::new(course).join("arbor-course.json")) {
        Ok(path) => path,
        Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok()))
}

/// The unit each digest of `course` was given by hand, in `.arbor/courses.json`.
fn units_override(root: &Path, course: &str) -> Result<HashMap<String, String>, ApiError> {
    let courses = read_course_meta(root)?;
    let units = courses
        .get(course)
        .and_then(|entry| entry.get("units"))
        .and_then(Value::as_object);
    Ok(units
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| match value.as_str() {
            Some(unit) if !unit.is_empty() => Some((key.clone(), unit.to_string())),
            _ => None,
        })
        .collect())
}

fn unit_from_source_path(course: &str, source_path: &str) -> Option<String> {
    let rest = source_path.strip_prefix(&format!("{course}/"))?;
    let mut parts = rest.split('/');
    let first = parts.next()?;
    parts.next().map(|_| first.to_string())
}

fn digest_unit_and_source(
    course: &str,
    digest_rel: &str,
    manifest: Option<&CourseManifest>,
    overrides: &HashMap<String, String>,
) -> (Option<String>, Option<String>) {
    let record = manifest
        .and_then(|m| m.records.as_ref())
        .and_then(|records| {
            records
                .iter()
                .find(|rec| rec.digest_file.as_deref() == Some(digest_rel))
        });
    if let Some(unit) = overrides.get(digest_rel) {
        return (
            Some(unit.clone()),
            record.and_then(|rec| rec.source_path.clone()),
        );
    }
    let Some(record) = record else {
        return (None, None);
    };
    let source_path = record.source_path.clone();
    let unit = source_path
        .as_deref()
        .and_then(|path| unit_from_source_path(course, path));
    (unit, source_path)
}

fn date_from_stem(stem: &str) -> String {
    if let Some((day, clock)) = stem.split_once('T') {
        if clock.len() >= 4 && clock.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
            return format!("{day} · {}:{}", &clock[..2], &clock[2..4]);
        }
    }
    stem.to_string()
}

/// The lectures of a class, newest path first. A class with no `digests` folder has none.
pub fn list_digests(core: &Core, args: ListDigestsArgs) -> Result<Vec<DigestInfo>, ApiError> {
    call(core, &LIST_DIGESTS, args, |core, args| {
        paths::course(&args.course)?;
        let root = paths::existing_library(&args.root)?;
        let course = args.course.as_str();
        let dir = match resolve_in_root(&root, Path::new(course).join("digests")) {
            Ok(dir) => dir,
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let manifest = course_manifest(&root, course)?;
        let overrides = units_override(&root, course)?;
        let mut digests = Vec::new();
        let mut skipped = 0usize;
        for entry in fs::read_dir(&dir).map_err(|e| ApiError::io(e.to_string()))? {
            let entry = entry.map_err(|e| ApiError::io(e.to_string()))?;
            // A link is not a file here: `file_type` does not follow it.
            let is_file = entry
                .file_type()
                .map_err(|e| ApiError::io(e.to_string()))?
                .is_file();
            let Ok(name) = entry.file_name().into_string() else {
                skipped += 1;
                continue;
            };
            if !is_file || Path::new(&name).extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let stem = name.strip_suffix(".md").unwrap_or(&name);
            let date = date_from_stem(stem);
            let title = core
                .digest_title(&root, &entry.path())
                .unwrap_or_else(|| date.clone());
            let (unit, source_path) = digest_unit_and_source(
                course,
                &format!("digests/{name}"),
                manifest.as_ref(),
                &overrides,
            );
            digests.push(DigestInfo {
                title,
                date,
                path: format!("{course}/digests/{name}"),
                unit,
                source_path,
            });
        }
        if skipped > 0 {
            core.log().log(
                Level::Warn,
                "api",
                &format!(
                    "list_digests skipped {skipped} file(s) of {course} whose names are not UTF-8"
                ),
            );
        }
        digests.sort_by(|a, b| b.path.cmp(&a.path));
        Ok(digests)
    })
}

// --- read_markdown -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadMarkdownArgs {
    pub root: String,
    pub relative_path: String,
}

/// A file of the library as text.
///
/// Errors: `Invalid` "Invalid path" for a path that is absolute, holds `..` or leads out of the
/// library, `NotFound` "File not found: <path>".
pub fn read_markdown(core: &Core, args: ReadMarkdownArgs) -> Result<String, ApiError> {
    call(core, &READ_MARKDOWN, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let path = resolve_in_root(&root, &args.relative_path)?;
        if !path.is_file() {
            return Err(ApiError::not_found(format!(
                "File not found: {}",
                args.relative_path
            )));
        }
        fs::read_to_string(&path).map_err(|e| ApiError::io(e.to_string()))
    })
}

// --- read_study_json ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadStudyJsonArgs {
    pub root: String,
    pub course: String,
    pub file: String,
}

/// One card, question or concept of a study file. Only `id` is known; whatever else it holds is
/// kept as it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StudyItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A file of `<class>/study/`: `flashcards.json`, `quiz.json`, `concepts.json` and the manifest.
/// What the file holds beyond the fields named here is in `extra`, and written back with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StudyFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub course: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cards: Option<Vec<StudyItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<StudyItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concepts: Option<Vec<StudyItem>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A study file of a class.
///
/// The file is read as [`StudyFile`], typed, where v0.6.3 gave any JSON the file held: a file whose
/// fields are not of the types named there (an `id` that is a number, `cards` that is not a list, a
/// file that is a list) is an error, not a value. This stays, and `rune/PARITY.md` lists it as a
/// known difference. A key that stands twice is its last, as in v0.6.3.
///
/// Errors: `Invalid` for a class or file name that is not one plain name, and "Invalid path" for a
/// link that leads out of the library; `NotFound` ("No such file or directory (os error 2)", the
/// system's text, as in v0.6.3) for a file that is not there; `Io` for one that is not JSON of the
/// right shape, with the parser's text.
pub fn read_study_json(core: &Core, args: ReadStudyJsonArgs) -> Result<StudyFile, ApiError> {
    call(core, &READ_STUDY_JSON, args, |_core, args| {
        paths::course(&args.course)?;
        paths::component(&args.file, "study file")?;
        let root = paths::existing_library(&args.root)?;
        let path = match resolve_in_root(
            &root,
            Path::new(&args.course).join("study").join(&args.file),
        ) {
            Ok(path) => path,
            Err(error) if error.kind == ErrorKind::NotFound => {
                return Err(ApiError::not_found(
                    "No such file or directory (os error 2)",
                ))
            }
            Err(error) => return Err(error),
        };
        let bytes = fs::read(path).map_err(|e| ApiError::io(e.to_string()))?;
        // As a JSON value first, as v0.6.3 read it: a key that stands twice is its last, where a
        // read straight into the types would refuse the file for "duplicate field".
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|e| ApiError::io(e.to_string()))?;
        serde_json::from_value(value).map_err(|e| ApiError::io(e.to_string()))
    })
}

// --- study_artifact_stale ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyArtifactStaleArgs {
    pub root: String,
    pub course: String,
    pub skill: String,
}

#[derive(Deserialize)]
struct StaleManifest {
    artifacts: HashMap<String, StaleArtifact>,
}

#[derive(Deserialize)]
struct StaleArtifact {
    content_sha256: String,
}

/// The SHA-256 of the class's digests, each as its bytes, in the order of their names.
fn digests_hash(root: &Path, course: &str, core: &Core) -> Result<String, ApiError> {
    let dir =
        resolve_in_root(root, Path::new(course).join("digests")).map_err(|error| {
            match error.kind {
                ErrorKind::NotFound => ApiError::io("No such file or directory (os error 2)"),
                _ => error,
            }
        })?;
    let mut names: Vec<OsString> = Vec::new();
    let mut skipped = 0usize;
    for entry in fs::read_dir(&dir).map_err(|e| ApiError::io(e.to_string()))? {
        let name = entry.map_err(|e| ApiError::io(e.to_string()))?.file_name();
        if Path::new(&name).extension().and_then(|ext| ext.to_str()) == Some("md") {
            names.push(name);
        } else if name.to_str().is_none() {
            skipped += 1;
        }
    }
    if skipped > 0 {
        core.log().log(
            Level::Warn,
            "api",
            &format!("study_artifact_stale skipped {skipped} file(s) of {course} whose names are not UTF-8"),
        );
    }
    // Compared as bytes, as the path order of v0.6.3 was.
    names.sort();
    let mut hasher = Sha256::new();
    for name in names {
        let path = resolve_in_root(root, Path::new(course).join("digests").join(&name))?;
        hasher.update(fs::read(path).map_err(|e| ApiError::io(e.to_string()))?);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Whether the class's digests have changed since `skill`'s artifact was made: false when there
/// is no manifest or it has no entry for the skill.
///
/// Errors: `Invalid` for a class or skill that is not one plain name, and "Invalid path" for a
/// link that leads out of the library; `Io` for a manifest that is not JSON of the right shape and
/// for a digests folder that is not there (the manifest names an artifact, so v0.6.3 read the
/// folder and failed with the system's text).
pub fn study_artifact_stale(core: &Core, args: StudyArtifactStaleArgs) -> Result<bool, ApiError> {
    call(core, &STUDY_ARTIFACT_STALE, args, |core, args| {
        paths::course(&args.course)?;
        paths::component(&args.skill, "skill name")?;
        let root = paths::existing_library(&args.root)?;
        let manifest_path = match resolve_in_root(
            &root,
            Path::new(&args.course).join("study").join("manifest.json"),
        ) {
            Ok(path) if path.is_file() => path,
            Ok(_) => return Ok(false),
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let bytes = fs::read(manifest_path).map_err(|e| ApiError::io(e.to_string()))?;
        let manifest: StaleManifest =
            serde_json::from_slice(&bytes).map_err(|e| ApiError::io(e.to_string()))?;
        let Some(artifact) = manifest.artifacts.get(&args.skill) else {
            return Ok(false);
        };
        Ok(digests_hash(&root, &args.course, core)? != artifact.content_sha256)
    })
}

// --- reading state -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadReadingStateArgs {
    pub root: String,
}

/// How far the user has read one lecture.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ReadingEntry {
    pub fraction: f64,
    pub last_opened: String,
    /// True from 90 % on.
    pub read: bool,
}

/// Every lecture with an entry, by its digest path, in the order of the paths.
pub fn read_reading_state(
    core: &Core,
    args: ReadReadingStateArgs,
) -> Result<BTreeMap<String, ReadingEntry>, ApiError> {
    call(core, &READ_READING_STATE, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        let names = core.user_names();
        let state = ReadingState {
            names: &names,
            clock: core.clock(),
        };
        typed(state.read(&root)?)
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct WriteReadingStateArgs {
    pub root: String,
    pub digest: String,
    pub fraction: f64,
}

/// Notes that `digest` (`<class>/digests/<file>.md`) was read up to `fraction`, kept between 0 and
/// 1: the furthest point ever read stays.
pub fn write_reading_state(core: &Core, args: WriteReadingStateArgs) -> Result<(), ApiError> {
    call(core, &WRITE_READING_STATE, args, |core, args| {
        crate::names::validate_digest_path(&args.digest)?;
        let root = paths::existing_library(&args.root)?;
        let names = core.user_names();
        let state = ReadingState {
            names: &names,
            clock: core.clock(),
        };
        state.write(&root, &args.digest, args.fraction)
    })
}
