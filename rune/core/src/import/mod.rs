//! Importing picked files into a class.
//!
//! [`import_sources`] copies the picked files into a class, or into a subfolder of it, and gives the
//! names they are stored under. A picked file whose name matches a source already stored there (a
//! file with the same name once lower-cased, in the same folder) is a clash, and what happens to it
//! is the pick's [`ImportChoice`]; with no choice it is kept as a second file and nothing is
//! overwritten.
//!
//! * `Update` writes the picked file over the stored one, `Rebuild` does that and flags the source
//!   to be digested whole again, `Replace` does that and flags the replacement as confirmed. A
//!   source with no lecture has nothing to rebuild or reset, so those two act as `Update`.
//! * `KeepBoth` stores the file as `<name>-2.<ext>` (`-3`, ...) and flags it to be renamed after its
//!   lecture once the library is idle. `Skip` copies nothing. A file with the stored file's hash is
//!   never copied, whatever its choice.
//!
//! Only `Update`, `Rebuild` and `Replace` write onto a stored file, and they do it through a temp
//! file renamed over it. Every other copy creates its destination exclusively and, when the name has
//! been taken since the scan, lands under the next free one.
//!
//! The copy and the content check run on this machine for every library: a library that names a
//! remote worker is imported like any other, and no choice or check goes to one.
//!
//! # Order
//!
//! Every pick is checked first ([`picked`]: a regular file, a supported type) and the class and
//! the manifest are read, so a refused import has copied nothing. The copy and the flag that goes
//! with it run under the library's repo lock, which holds up the worker's commits and syncs and the
//! start of jobs, taken first when a pick clashes and the plan is made again under it, from the
//! library as it is then. Under the lock a class that has a job running or waiting is refused when
//! a stored file would be written over. The repo lock is taken before the flags lock.
//!
//! # Failing
//!
//! An import that fails partway takes back the files it created and the flags it set on them, so
//! trying again can't store a file twice. A stored file an `Update`, `Rebuild` or `Replace` already
//! wrote over stays written: its old bytes are gone, and the same pick written again changes
//! nothing more. A file it did not create is never touched.
//!
//! What a quit does to an import that is copying: the quit waits for the call up to its grace, as
//! for any call that is not a lookup. A copy that has not ended by then is stopped with the
//! process, and nothing is taken back: the file being written is left part written under the
//! name it was created with (a new file) or under its temp name (a stored file's update).

pub mod picked;
mod plan;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use self::picked::{CopyError, FileId, Picked, ReadHooks, Stamp};
use self::plan::{dest_file_name, plan_import, unique_dest, ImportScan, PickedHashes};
pub(crate) use self::plan::{digest_files_a_check_reads, is_plain_name};
use crate::error::ApiError;
use crate::git::Git;
use crate::library_paths::{resolve_for_write, resolve_in_root, UserNames};
use crate::names::{is_reserved_course_name, validate_path_component};
use crate::repo_locks::{hold_repo_lock_within, RepoLock};
use crate::source_flags::{LazyFlags, SourceFlags};

/// What to do with a picked file whose name matches a source already in the class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportChoice {
    Update,
    Rebuild,
    KeepBoth,
    Replace,
    Skip,
}

/// The file types an import takes.
const SOURCE_EXTENSIONS: &[&str] = &["pdf", "pptx", "docx"];

/// What an import refuses to start while a job is working in the class.
const JOB_RUNNING_IN_CLASS: &str = "A job is running in this class. Try again when it finishes.";

/// What an import needs from the app, passed in so a test needs no running Core.
pub struct ImportEnv<'a> {
    pub git: &'a Git,
    /// Where the name of this user's folder in the library comes from.
    pub names: &'a dyn UserNames,
    /// Whether a job runs or waits in the class.
    pub class_busy: &'a dyn Fn() -> bool,
    /// How long to wait for the repo lock before giving up.
    pub repo_lock_wait: Duration,
    /// How long to wait for the flags lock before giving up.
    pub flags_lock_wait: Duration,
    /// Where a test changes a picked file between reads. [`ReadHooks::none`] in the app.
    pub hooks: &'a ReadHooks<'a>,
}

/// What is imported where.
pub struct ImportRequest<'a> {
    /// The library: an absolute path, as [`crate::api::paths::existing_library`] gives it.
    pub root: &'a Path,
    pub course: &'a str,
    pub paths: &'a [String],
    pub subfolder: Option<&'a str>,
    /// What to do about each picked path that clashes; a key that is not a picked path is ignored.
    pub choices: &'a HashMap<String, ImportChoice>,
}

/// A class as every api call takes one: one plain name that is not reserved.
///
/// Errors: `Invalid`.
pub(crate) fn validate_course(course: &str) -> Result<(), ApiError> {
    crate::api::paths::course(course)
}

/// A subfolder of a class: one plain name that does not start with a dot and is not reserved.
///
/// Errors: `Invalid`.
pub(crate) fn validate_subfolder(subfolder: &str) -> Result<(), ApiError> {
    validate_path_component(subfolder, "subfolder")?;
    if subfolder.contains('\0') || subfolder.starts_with('.') {
        return Err(ApiError::invalid("Invalid subfolder"));
    }
    if is_reserved_course_name(subfolder) {
        return Err(ApiError::invalid(format!(
            "\"{subfolder}\" is reserved. Choose a different folder name."
        )));
    }
    Ok(())
}

/// The flag an import sets on a source, with the source's path relative to the library root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlagChange {
    Rebuild,
    ReplacePending,
}

impl FlagChange {
    fn apply(self, flags: &mut SourceFlags) {
        match self {
            FlagChange::Rebuild => flags.rebuild = true,
            FlagChange::ReplacePending => flags.replace_pending = true,
        }
    }
}

enum CopyKind {
    /// A new file, or a second file kept beside a clashing one. It is created exclusively, so it
    /// never replaces anything: a name taken by the time of the copy sends it to the next free one
    /// (and `auto_name` is set on whatever name it lands under).
    Create { auto_name: bool },
    /// Update, Rebuild and Replace: the one copy that writes onto a stored source. Its flag, a path
    /// relative to the library root, is set before the copy and taken back if it fails.
    Overwrite {
        flag: Option<(String, FlagChange)>,
        /// The manifest has the source but its file is gone, so there is nothing to write over and
        /// the copy is made as a new file is: one that lands at the name meanwhile is kept.
        missing: bool,
    },
}

struct CopyStep {
    src: PathBuf,
    /// Where the plan puts it; a `Create` that finds the name taken lands elsewhere.
    dest: PathBuf,
    kind: CopyKind,
    /// What the file was when its hash was taken for the plan, if one was: a file that differs
    /// when it is copied is not the file the plan was made of.
    hashed_at: Option<Stamp>,
}

impl CopyStep {
    /// The file clashed with a source: its copy and flag happen under the repo lock.
    fn clashes(&self) -> bool {
        matches!(
            self.kind,
            CopyKind::Create { auto_name: true } | CopyKind::Overwrite { .. }
        )
    }

    /// The copy writes over a stored source, so it can't run while a job works in the class.
    fn overwrites(&self) -> bool {
        matches!(self.kind, CopyKind::Overwrite { .. })
    }

    /// The copy comes with a flag write, so the flags file has to be one Arbor can change.
    fn sets_a_flag(&self) -> bool {
        matches!(
            self.kind,
            CopyKind::Create { auto_name: true } | CopyKind::Overwrite { flag: Some(_), .. }
        )
    }
}

enum ImportStep {
    /// The picked file is already in the import folder: it stays where it is.
    InPlace(String),
    Skip,
    Copy(CopyStep),
}

/// A file this import created, kept so a failure later in the batch can take it back.
struct CreatedCopy {
    path: PathBuf,
    /// Which file it made there.
    file: FileId,
    /// The flags this import set for it, once that was done.
    flagged: Option<FlagsSet>,
}

/// Flags this import set on a source, kept so a failure can take them back.
struct FlagsSet {
    /// The source's path relative to the root.
    rel: String,
    before: SourceFlags,
    after: SourceFlags,
}

impl FlagsSet {
    /// Puts back each flag this import changed. One that the worker set or cleared meanwhile, and
    /// this import didn't, stays as it is.
    fn take_back(&self, flags: &LazyFlags, wait: Duration) -> Result<(), ApiError> {
        let FlagsSet { rel, before, after } = self;
        let undo = |now: &mut bool, before: bool, after: bool| {
            if before != after {
                *now = before;
            }
        };
        flags
            .update(
                rel,
                |now| {
                    undo(&mut now.auto_name, before.auto_name, after.auto_name);
                    undo(&mut now.rebuild, before.rebuild, after.rebuild);
                    undo(
                        &mut now.replace_pending,
                        before.replace_pending,
                        after.replace_pending,
                    );
                },
                wait,
            )
            .map(drop)
    }
}

/// Takes back what a failed import made, so a retry finds the library as it was: the files it
/// created (made exclusively, so they are its own to remove) and the flags it set on them. A file
/// that was stored before, or that another writer put there, is never touched (a second import can
/// have written over a file this one made, which is the user's file since), and neither is a
/// stored file an update wrote over: only the file's old bytes could undo that. Best effort. The
/// flags are put back only until one can't be, so a flags lock that stays held costs one wait and
/// not one per file.
fn take_back_copies(flags: &LazyFlags, created: Vec<CreatedCopy>, wait: Duration) {
    let mut flagged = Vec::new();
    for copy in created.into_iter().rev() {
        if picked::remove_own(&copy.path, copy.file) {
            flagged.extend(copy.flagged);
        }
    }
    for set in flagged {
        if set.take_back(flags, wait).is_err() {
            break;
        }
    }
}

/// The repo lock, taken the first time it is needed and held until this drops. An import that
/// clashes with a stored source takes it up front; one that only adds new files takes it only if a
/// name turns out to be taken at copy time, so a plain import never waits for a sync.
struct RepoLockHold<'a> {
    root: &'a Path,
    wait: Duration,
    /// `Some(None)`: taken, but the library has no git folder, so there is no lock to hold.
    held: Option<Option<RepoLock>>,
}

impl<'a> RepoLockHold<'a> {
    fn new(root: &'a Path, wait: Duration) -> Self {
        RepoLockHold {
            root,
            wait,
            held: None,
        }
    }

    fn take(&mut self) -> Result<(), ApiError> {
        if self.held.is_none() {
            self.held = Some(hold_repo_lock_within(self.root, self.wait)?);
        }
        Ok(())
    }
}

/// A file that differs from what the plan was made of is not the file to copy.
fn same_as_planned(copy: &CopyStep, picked: &Picked) -> Result<(), ApiError> {
    match copy.hashed_at {
        Some(planned) if planned != picked.stamp() => Err(picked::changed_error(&copy.src)),
        _ => Ok(()),
    }
}

/// Copies the picked file to `dest`, or, when that name is taken by the time of the copy, to the
/// next free `-2`, `-3`, ... as a file kept beside another is named. Returns where the file landed,
/// whether that is not `dest`, and which file it is. `on_taken` runs the first time a name is found
/// taken, before the next one is made: a file that has to be renamed is written under the repo
/// lock, and the caller takes it there.
///
/// Errors: `Invalid` "Invalid path" when `src` has no last part; whatever `on_taken` fails with;
/// `Io` naming the file when the copy fails or the picked file changed while it was read. The file
/// the failed copy was making is removed.
pub fn copy_to_free_name(
    picked: &mut Picked,
    src: &Path,
    dest: PathBuf,
    taken: &mut HashSet<String>,
    on_taken: &mut dyn FnMut() -> Result<(), ApiError>,
) -> Result<(PathBuf, bool, FileId), ApiError> {
    let file_name = src
        .file_name()
        .ok_or_else(|| ApiError::invalid(format!("Invalid path: {}", src.display())))?;
    let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = picked.name();
    let mut dest = dest;
    let mut moved = false;
    loop {
        match picked::copy_new(picked, &dest, &name) {
            Ok(file) => return Ok((dest, moved, file)),
            Err(CopyError::Taken) => {
                on_taken()?;
                taken.insert(dest_file_name(&dest)?.to_lowercase());
                dest = unique_dest(&dir, file_name, taken);
                moved = true;
            }
            Err(CopyError::Failed(error)) => return Err(error),
        }
    }
}

/// How many bytes of the stored file's name its temp file's name keeps: 1 for the dot, 11 for
/// `.arbor-tmp-`, at most 10 + 1 + 32 + 1 + 20 for the rest, so the whole name is at most 176 bytes.
const TEMP_NAME_PART_MAX: usize = 100;

/// The first `max` bytes of `text`, or fewer when `max` falls inside a character.
fn truncate_on_char_boundary(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// "Couldn't copy <name>: File exists", for a copy that has no other name to go to.
fn name_taken(name: &str) -> ApiError {
    let taken = std::io::Error::from_raw_os_error(libc::EEXIST);
    ApiError::io(format!("Couldn't copy {name}: {taken}"))
}

/// Puts a file at `dest` by writing a temp file beside it and renaming that over `dest`, so a copy
/// that fails partway leaves the old `dest` whole and no temp behind. `fill` writes the temp file,
/// which does not exist yet.
///
/// Errors: `Io` naming the file when `fill` fails (a name taken by another file at the temp's
/// place says "File exists" and that file is left alone) or the rename fails. The temp file is
/// removed and `dest` is as it was.
pub fn overwrite_via_temp(
    dest: &Path,
    fill: impl FnOnce(&Path) -> Result<(), CopyError>,
) -> Result<(), ApiError> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // A hidden name that no supported extension ends, so nothing mistakes it for a source. It names
    // the file it is for, but only the first bytes of that name: a file name is at most 255 bytes
    // and a stored source can have one of 250, so the whole name plus the suffix would not fit.
    let dest_name = dest.file_name().unwrap_or_default().to_string_lossy();
    let temp = dest.with_file_name(format!(
        ".{}.arbor-tmp-{}-{nanos:x}-{}",
        truncate_on_char_boundary(&dest_name, TEMP_NAME_PART_MAX),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let name = dest_name.to_string();
    match fill(&temp) {
        // The name was not ours to begin with: that file is left alone.
        Err(CopyError::Taken) => Err(name_taken(&name)),
        Err(CopyError::Failed(error)) => Err(error),
        Ok(()) => fs::rename(&temp, dest).map_err(|error| {
            let _ = fs::remove_file(&temp);
            ApiError::io(format!("Couldn't copy {name}: {error}"))
        }),
    }
}

/// Imports the picked files, and gives the names they are stored under (a picked file that is
/// already in the import folder is named as it is, one skipped is left out).
///
/// Errors: `Invalid` for a course or subfolder that is not one plain name, a pick that is not a
/// regular file ("Can't read <name>: not a file") or not a supported type, and a path that leads
/// out of the library ("Invalid path"); `NotFound` "Class not found: <course>"; `Busy` "The library
/// is busy. Try again in a moment." when a sync or commit holds the repo lock for too long, and
/// "A job is running in this class. Try again when it finishes." when a stored file would be
/// written over; `Io` for a file that changed while it was read, a flags file that is damaged or
/// locked, and any copy that fails (naming the file). A failed import has taken back what it made.
pub fn import_sources(request: &ImportRequest, setup: &ImportEnv) -> Result<Vec<String>, ApiError> {
    let ImportRequest {
        root,
        course,
        paths,
        subfolder,
        choices,
    } = *request;
    validate_course(course)?;
    match resolve_in_root(root, course) {
        Ok(dir) if dir.is_dir() => {}
        Ok(_) => return Err(class_not_found(course)),
        Err(error) if error.kind == crate::ErrorKind::NotFound => {
            return Err(class_not_found(course))
        }
        Err(error) => return Err(error),
    };
    let place = match subfolder {
        Some(sub) => {
            validate_subfolder(sub)?;
            Path::new(course).join(sub)
        }
        None => PathBuf::from(course),
    };
    let mut dest_dir = resolve_for_write(root, &place)?;
    for src in paths {
        let src_path = Path::new(src);
        drop(Picked::open(src_path, setup.hooks)?);
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !SOURCE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(ApiError::invalid(format!("Unsupported file type: {src}")));
        }
    }

    let flags = LazyFlags::new(root, setup.names, setup.git);
    let mut hashes = PickedHashes::new(setup.hooks);
    let mut scan = ImportScan::new(root, course, subfolder, &dest_dir)?;
    let mut steps = plan_import(root, &mut scan, &dest_dir, paths, choices, &mut hashes)?;

    // The copy and the flag write that goes with it run under the repo lock, so a job that starts
    // meanwhile starts after both, and the class is checked for a running job under it.
    let mut repo_lock = RepoLockHold::new(root, setup.repo_lock_wait);
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.clashes()))
    {
        repo_lock.take()?;
        // The wait for the lock can be as long as a sync, and the sync may pull a new manifest or
        // files. What decides an overwrite, a flag or the busy refusal is the library as it is now
        // that nothing else writes it: look at the folder and plan again. A picked file's hash is
        // not read again unless the file changed meanwhile.
        dest_dir = resolve_for_write(root, &place)?;
        scan = ImportScan::new(root, course, subfolder, &dest_dir)?;
        steps = plan_import(root, &mut scan, &dest_dir, paths, choices, &mut hashes)?;
    }
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.overwrites()))
        && (setup.class_busy)()
    {
        return Err(ApiError::busy(JOB_RUNNING_IN_CLASS));
    }
    // A flags file Arbor won't change fails the import at its first flag write: say so before
    // anything is copied.
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.sets_a_flag()))
    {
        flags.ensure_changeable()?;
    }
    if steps.iter().any(|step| matches!(step, ImportStep::Copy(_))) && !dest_dir.is_dir() {
        fs::create_dir_all(&dest_dir).map_err(|e| ApiError::io(e.to_string()))?;
    }

    // A failure partway (a flags lock that stays held, a repo lock that does, a copy that fails)
    // leaves no new file behind. The repo lock is still held while they are taken back.
    let mut created = Vec::new();
    let result = run_import_steps(
        steps,
        &mut scan,
        &mut repo_lock,
        &flags,
        setup,
        &mut created,
    );
    if result.is_err() {
        take_back_copies(&flags, created, setup.flags_lock_wait);
    }
    result
}

fn class_not_found(course: &str) -> ApiError {
    ApiError::not_found(format!("Class not found: {course}"))
}

/// Does what the plan says, in order, noting each file it creates in `created`.
fn run_import_steps(
    steps: Vec<ImportStep>,
    scan: &mut ImportScan,
    repo_lock: &mut RepoLockHold,
    flags: &LazyFlags,
    setup: &ImportEnv,
    created: &mut Vec<CreatedCopy>,
) -> Result<Vec<String>, ApiError> {
    let wait = setup.flags_lock_wait;
    let mut imported = Vec::new();
    for step in steps {
        match step {
            ImportStep::InPlace(name) => imported.push(name),
            ImportStep::Skip => {}
            ImportStep::Copy(copy) => {
                let mut picked = Picked::open(&copy.src, setup.hooks)?;
                same_as_planned(&copy, &picked)?;
                match copy.kind {
                    CopyKind::Create { auto_name } => {
                        // Nothing here replaces a file: a name taken since the scan (a file that
                        // landed meanwhile, a name the filesystem folds onto another) gives the
                        // file the next free one, flagged like a file kept beside another.
                        let (dest, moved, file) = copy_to_free_name(
                            &mut picked,
                            &copy.src,
                            copy.dest,
                            &mut scan.taken,
                            &mut || repo_lock.take(),
                        )?;
                        let made = created.len();
                        created.push(CreatedCopy {
                            path: dest.clone(),
                            file,
                            flagged: None,
                        });
                        let out_name = dest_file_name(&dest)?;
                        let rel = format!("{}/{out_name}", scan.folder());
                        // The copy made a new file, so flags already kept for its path belong to a
                        // file that is gone (a kept copy deleted before it was digested, or one a
                        // failed import took back without its flag): the new file gets exactly the
                        // flags this import means, and a file that didn't clash keeps the name the
                        // user gave it. Only a leftover entry costs a lock and a write.
                        let wanted = SourceFlags {
                            auto_name: auto_name || moved,
                            ..Default::default()
                        };
                        if wanted.auto_name || flags.read(&rel) != wanted {
                            repo_lock.take()?;
                            let before = flags.update(&rel, |now| *now = wanted, wait)?;
                            created[made].flagged = Some(FlagsSet {
                                rel,
                                before,
                                after: wanted,
                            });
                        }
                        imported.push(out_name);
                    }
                    CopyKind::Overwrite { flag, missing } => {
                        let out_name = dest_file_name(&copy.dest)?;
                        // The flag goes first, so a failed flag write leaves the stored file as it
                        // was; a failed copy takes it back.
                        let flagged = match flag {
                            Some((rel, change)) => {
                                let before = flags.update(&rel, |now| change.apply(now), wait)?;
                                let mut after = before;
                                change.apply(&mut after);
                                Some(FlagsSet { rel, before, after })
                            }
                            None => None,
                        };
                        let copied = if missing {
                            match picked::copy_new(&mut picked, &copy.dest, &out_name) {
                                Ok(file) => Ok(Some(file)),
                                Err(CopyError::Taken) => Err(name_taken(&out_name)),
                                Err(CopyError::Failed(error)) => Err(error),
                            }
                        } else {
                            overwrite_via_temp(&copy.dest, |temp| {
                                picked::copy_new(&mut picked, temp, &out_name).map(drop)
                            })
                            .map(|()| None)
                        };
                        match copied {
                            Ok(Some(file)) => created.push(CreatedCopy {
                                path: copy.dest,
                                file,
                                flagged,
                            }),
                            Ok(None) => {}
                            Err(error) => {
                                if let Some(set) = flagged {
                                    let _ = set.take_back(flags, wait);
                                }
                                return Err(error);
                            }
                        }
                        imported.push(out_name);
                    }
                }
            }
        }
    }
    Ok(imported)
}
