//! The library group: opening a library's folder, making one, listing its classes and its own
//! settings.
//!
//! `init_knowledge_repo` runs `git init` and then a commit. They are one [`Sequence`] of the
//! fleet, so a quit that comes between the two lets the commit run: a repository with no commit
//! is never repaired.
//!
//! `open_folder` starts the system's own program for it. What starts it is [`FolderOpener`], and
//! the only one that can start a program is [`SystemOpener`], which Core makes for itself only when
//! its bridge is not a test's; a test gets [`RefusingOpener`] or one of its own.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::paths;
use crate::api::{
    call, typed, CREATE_COURSE, GET_KNOWLEDGE_SETTINGS, INIT_ARBOR_DB, INIT_KNOWLEDGE_REPO,
    LIBRARY_SHOW, LIST_COURSES, OPEN_DEADLINE, OPEN_FOLDER, SAVE_KNOWLEDGE_SETTINGS,
    START_FOLDER_WATCH,
};
use crate::calls::QUITTING;
use crate::db::{remove_stale_vector_index, with_connection};
use crate::error::ApiError;
use crate::library_paths::{resolve_for_write, resolve_in_root};
use crate::log::Level;
use crate::names::is_course_dir_name;
use crate::process::{self, End, Fleet, RunOptions};
use crate::python::rules::worker_deadline;
use crate::Core;

/// What starts the system's file manager on a folder.
pub trait FolderOpener: Send + Sync {
    /// Runs `command` and waits for it to end. `fleet` is where a child is entered, so a quit can
    /// end it.
    fn open(&self, command: &OpenCommand, fleet: &Fleet) -> Result<(), ApiError>;
}

/// The program and arguments that open a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// The command that opens `path`: the system's program and the one absolute path, which no program
/// can read as an option.
///
/// Errors: `Invalid` for a path that is not absolute or holds a NUL byte, `Io` on a system that has
/// no such program.
pub(crate) fn open_command(path: &str) -> Result<OpenCommand, ApiError> {
    if path.contains('\0') || !Path::new(path).is_absolute() {
        return Err(ApiError::invalid(format!(
            "The folder must be an absolute path: {path}"
        )));
    }
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if cfg!(target_os = "linux") {
        "/usr/bin/xdg-open"
    } else {
        return Err(ApiError::io("open_folder not supported on this platform"));
    };
    Ok(OpenCommand {
        program: PathBuf::from(program),
        args: vec![OsString::from(path)],
    })
}

/// The opener of the app: starts the system's program.
pub(crate) struct SystemOpener;

impl FolderOpener for SystemOpener {
    fn open(&self, command: &OpenCommand, fleet: &Fleet) -> Result<(), ApiError> {
        let child = process::Command::new(&command.program)
            .args(&command.args)
            .in_fleet(fleet, false);
        let finished = process::run(child, RunOptions::new().deadline(OPEN_DEADLINE))
            .map_err(|error| ApiError::io(error.to_string()))?;
        match finished.end {
            End::Exited(status) if status.success() => Ok(()),
            End::Exited(status) => {
                let said = String::from_utf8_lossy(&finished.stderr).trim().to_string();
                Err(ApiError::io(if said.is_empty() {
                    format!("{} exited with {status}", command.program.display())
                } else {
                    said
                }))
            }
            End::Deadline => Err(ApiError::io("the file manager took too long")),
            End::OutputLimit => Err(ApiError::io("the file manager printed too much")),
            End::Cancelled => Err(ApiError::cancelled("opening the folder was cancelled")),
        }
    }
}

/// What a test's Core has until the test puts its own in place: it starts nothing.
pub(crate) struct RefusingOpener;

impl FolderOpener for RefusingOpener {
    fn open(&self, _command: &OpenCommand, _fleet: &Fleet) -> Result<(), ApiError> {
        Err(ApiError::io(
            "A Core made for a test does not open the system's file manager.",
        ))
    }
}

// --- open_folder -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFolderArgs {
    pub path: String,
}

/// Opens `path` in the system's file manager.
pub fn open_folder(core: &Core, args: OpenFolderArgs) -> Result<(), ApiError> {
    call(core, &OPEN_FOLDER, args, |core, args| {
        let command = open_command(&args.path)?;
        core.folder_opener().open(&command, core.fleet())
    })
}

// --- init_knowledge_repo -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitKnowledgeRepoArgs {
    pub path: String,
}

const FIRST_COMMIT: &str = "Initialize Arbor knowledge library";

/// One lock for each folder being made a library, by its resolved path. The table has a lock of its
/// own, held only to look one up.
static BEING_MADE: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// The lock of the folder `root`: whoever holds it is the only caller that looks for `.git` and
/// makes it. A second call on the same folder waits for the first and then finds it made, so the
/// folder has one repository and one commit, and not two `git init`s that collide.
fn making(root: &Path) -> Arc<Mutex<()>> {
    let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    BEING_MADE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key)
        .or_default()
        .clone()
}

/// Makes the folder at `path` a library: its database, and a git repository with one empty
/// commit. True when the repository was made, false when the folder already was one.
///
/// Calls on one folder take turns, and a call answers false whenever `.git` is there when its turn
/// comes. That is so when another call made the repository a moment before, and also when the
/// other call's commit was refused (`git init` made `.git`, `git commit` failed, say for want of an
/// identity): the call that waited for it finds `.git`, answers false and makes no commit, as a
/// later call on that folder does. Only the call that made `.git` has the commit's error.
pub fn init_knowledge_repo(core: &Core, args: InitKnowledgeRepoArgs) -> Result<bool, ApiError> {
    call(core, &INIT_KNOWLEDGE_REPO, args, |core, args| {
        let root = paths::library_root(&args.path, |path| format!("Not a folder: {path}"))?;
        with_connection(&root, core.log(), |_| Ok(()))?;
        // Held from the look for `.git` to the end: a call on the same folder waits here, and
        // finds the repository made.
        let lock = making(&root);
        let _turn = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if root.join(".git").exists() {
            return Ok(false);
        }
        // A `.git` that is a link to nothing does not exist by the look above, but `git init`
        // would follow it and make the repository where it leads.
        resolve_for_write(&root, ".git")?;
        // Held from before `git init` to after the commit: a quit lets both run.
        let sequence = core
            .fleet()
            .sequence()
            .ok_or_else(|| ApiError::busy(QUITTING))?;
        let git = core.git().in_sequence(&sequence);
        for step in [
            &["init"][..],
            &["commit", "--allow-empty", "-m", FIRST_COMMIT][..],
        ] {
            let output = git.run(Some(&root), step, &[])?;
            if !output.success() {
                let said = output.stderr_lossy().trim().to_string();
                return Err(ApiError::io(if said.is_empty() {
                    format!(
                        "git {} failed with exit code {}",
                        step[0],
                        output
                            .code
                            .map_or("none".to_string(), |code| code.to_string())
                    )
                } else {
                    said
                }));
            }
        }
        Ok(true)
    })
}

// --- init_arbor_db -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitArborDbArgs {
    pub root: String,
}

/// Makes the library's database and its tables if they are not there, and removes the retired
/// semantic index.
pub fn init_arbor_db(core: &Core, args: InitArborDbArgs) -> Result<(), ApiError> {
    call(core, &INIT_ARBOR_DB, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        with_connection(&root, core.log(), |_| Ok(()))?;
        remove_stale_vector_index(&root, core.log());
        Ok(())
    })
}

// --- start_folder_watch ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFolderWatchArgs {
    pub root: String,
}

/// Watches the library at `root` for changes, and stops watching the one watched before.
pub fn start_folder_watch(core: &Core, args: StartFolderWatchArgs) -> Result<(), ApiError> {
    call(core, &START_FOLDER_WATCH, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        core.start_watch(&root);
        Ok(())
    })
}

// --- list_courses, create_course ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCoursesArgs {
    pub root: String,
}

/// The classes of a library: its folders that are not Arbor's own, with no link among them,
/// sorted by lower-cased name.
///
/// Errors: `NotFound` "Not a folder: <root>".
pub fn list_courses(core: &Core, args: ListCoursesArgs) -> Result<Vec<String>, ApiError> {
    call(core, &LIST_COURSES, args, |core, args| {
        let root = paths::library_root(&args.root, |root| format!("Not a folder: {root}"))?;
        let mut courses = Vec::new();
        let mut skipped = 0usize;
        for entry in fs::read_dir(&root).map_err(|e| ApiError::io(e.to_string()))? {
            let entry = entry.map_err(|e| ApiError::io(e.to_string()))?;
            // A link is not a folder here: `file_type` does not follow it.
            if !entry
                .file_type()
                .map_err(|e| ApiError::io(e.to_string()))?
                .is_dir()
            {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                skipped += 1;
                continue;
            };
            if is_course_dir_name(&name) {
                courses.push(name);
            }
        }
        if skipped > 0 {
            core.log().log(
                Level::Warn,
                "api",
                &format!(
                    "list_courses skipped {skipped} folder(s) of {} whose names are not UTF-8",
                    root.display()
                ),
            );
        }
        // Equal lower-cased names are told apart by the name, so the order is the same every time.
        courses.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
        Ok(courses)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCourseArgs {
    pub root: String,
    pub name: String,
}

/// Makes a class folder named `name` (trimmed) and gives back the name.
///
/// Errors: `Invalid` for an empty, reserved or path-like name and for one that is taken.
pub fn create_course(core: &Core, args: CreateCourseArgs) -> Result<String, ApiError> {
    call(core, &CREATE_COURSE, args, |_core, args| {
        let name = args.name.trim();
        if name.is_empty() {
            return Err(ApiError::invalid("Class name cannot be empty"));
        }
        paths::course(name)?;
        let root = paths::existing_library(&args.root)?;
        // A link at the name, or one on the way, that leads out is refused before anything is made.
        let path = resolve_for_write(&root, name)?;
        if path.exists() || fs::symlink_metadata(root.join(name)).is_ok() {
            return Err(ApiError::invalid(format!(
                "A class named {name} already exists"
            )));
        }
        fs::create_dir(&path).map_err(|e| ApiError::io(e.to_string()))?;
        Ok(name.to_string())
    })
}

// --- library_show ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryShowArgs {
    pub root: String,
}

/// A member of a shared library.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Member {
    pub email: String,
    pub role: String,
}

/// The provider a shared library names for its members.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LibraryProvider {
    pub id: String,
    pub model: String,
}

/// A shared library's own file, and the user's role in it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LibraryInfo {
    pub name: String,
    pub created_by: String,
    pub members: Vec<Member>,
    #[serde(default)]
    pub provider: Option<LibraryProvider>,
    pub role: String,
}

/// What `library-show` says: `{"present": false}` for a folder with no library file, otherwise
/// the library's name, members and the user's role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryShow {
    Absent,
    Present(LibraryInfo),
}

/// Reads the worker's answer. The worker prints `present` in both its answers, and the rest of the
/// first (`name`, `created_by`, `members`, `role`) whenever a library file is there; `provider` is
/// printed only when the file names one.
fn library_show_of(value: Value) -> Result<LibraryShow, ApiError> {
    match value.get("present").and_then(Value::as_bool) {
        Some(false) => Ok(LibraryShow::Absent),
        Some(true) => typed(value).map(LibraryShow::Present),
        None => Err(ApiError::io("invalid worker json: missing field `present`")),
    }
}

/// The library's name, members and the user's role, from the worker.
pub fn library_show(core: &Core, args: LibraryShowArgs) -> Result<LibraryShow, ApiError> {
    call(core, &LIBRARY_SHOW, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        paths::worker_may_read(&root, ".arbor/library.json")?;
        let sub = vec![
            "library-show".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        let answer = core.bridge().run_json(&sub, worker_deadline(&sub))?;
        library_show_of(answer)
    })
}

// --- the library's own settings ----------------------------------------------------------------

fn default_true() -> bool {
    true
}

/// Whether a class's flashcards and quiz are made after each update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct AutoGenerate {
    #[serde(default)]
    pub flashcards: bool,
    #[serde(default)]
    pub quiz: bool,
}

/// `<library>/.arbor/settings.json`: what is true of one library whoever opens it. The file is
/// written whole, with these fields and no others; `auto_embed`, which older files carry, is read
/// and never written.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct KnowledgeSettings {
    #[serde(default)]
    pub delete_sources_after_digest: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default, skip_serializing)]
    pub auto_embed: bool,
    #[serde(default = "default_true")]
    pub watch_enabled: bool,
    #[serde(default)]
    pub auto_generate: AutoGenerate,
    #[serde(default)]
    pub sync_after_commit: bool,
}

impl Default for KnowledgeSettings {
    fn default() -> Self {
        KnowledgeSettings {
            delete_sources_after_digest: false,
            auto_update: false,
            auto_embed: false,
            watch_enabled: true,
            auto_generate: AutoGenerate::default(),
            sync_after_commit: false,
        }
    }
}

const SETTINGS_FILE: [&str; 2] = [".arbor", "settings.json"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetKnowledgeSettingsArgs {
    pub root: String,
}

/// The library's own settings, or the defaults when it has none.
///
/// Errors: `Io` with the parser's text for a file that isn't JSON of the right shape.
pub fn get_knowledge_settings(
    core: &Core,
    args: GetKnowledgeSettingsArgs,
) -> Result<KnowledgeSettings, ApiError> {
    call(core, &GET_KNOWLEDGE_SETTINGS, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let path = match resolve_in_root(&root, paths::below(&SETTINGS_FILE)) {
            Ok(path) => path,
            Err(error) if error.kind == crate::ErrorKind::NotFound => {
                return Ok(KnowledgeSettings::default())
            }
            Err(error) => return Err(error),
        };
        if !path.is_file() {
            return Ok(KnowledgeSettings::default());
        }
        let text = fs::read_to_string(&path).map_err(|e| ApiError::io(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| ApiError::io(e.to_string()))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveKnowledgeSettingsArgs {
    pub root: String,
    pub settings: KnowledgeSettings,
}

/// Writes the library's own settings, the whole file.
pub fn save_knowledge_settings(
    core: &Core,
    args: SaveKnowledgeSettingsArgs,
) -> Result<(), ApiError> {
    call(core, &SAVE_KNOWLEDGE_SETTINGS, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let path = resolve_for_write(&root, paths::below(&SETTINGS_FILE))?;
        let text = serde_json::to_string_pretty(&args.settings)
            .map_err(|e| ApiError::io(e.to_string()))?;
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(|e| ApiError::io(e.to_string()))?;
        }
        fs::write(&path, text).map_err(|e| ApiError::io(e.to_string()))
    })
}
