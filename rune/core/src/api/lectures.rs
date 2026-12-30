//! The commands that act on lectures and their sources: Replace, New lecture (split), Keep
//! progress, the names sources get after their lectures (auto-names) and Rename. They are in the
//! courses group (`api::courses` re-exports them).
//!
//! All but Keep progress run a worker command that commits to the library and moves or removes
//! files, so no job may run beside them: each registers as a library-wide command ([`LibraryCommand`])
//! for as long as it runs. The check that nothing runs or waits in the library, that no sync runs
//! and no sync conflict holds it, and the start of the command are one step; a job submitted
//! meanwhile waits behind it, and starts when the command ends, however it ends. Keep progress
//! only edits this machine's flags and takes no such registration.
//!
//! The order of a command that asks the worker is:
//!
//! 1. the arguments (`Invalid`), the library (`NotFound`) and, for a viewer of a shared library,
//!    v0.6.3's refusal: nothing is asked, registered, locked or changed;
//! 2. the files the worker would read or write, which must not lead out of the library
//!    ("Invalid path"): see `worker_files`;
//! 3. the registration (`Busy` when a job runs or waits or the library is held);
//! 4. the wait for the repository lock, and a look at the hold again once it is won;
//! 5. what the command changes itself (a Replace clears the lecture's reading state, the
//!    auto-names clear the flag of a source whose new name fails the path check);
//! 6. the worker, whose whole answer is read as v0.6.3 read it ([`super::worker_output`]).

use std::cell::Cell;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::paths;
use crate::api::worker_output::{
    failure, failure_message, lecture_command_json, run_captured, stderr_lines,
};
use crate::api::{
    call, typed, worker_files, APPLY_AUTO_NAMES, KEEP_PROGRESS, RENAME_LECTURE, REPLACE_LECTURE,
    SPLIT_SOURCE,
};
use crate::error::ApiError;
use crate::lecture_env::{LectureEnv, LibraryCommand};
use crate::lecture_names::normalize_title;
use crate::lecture_sources::{
    auto_name_of, auto_name_sources, file_name_of, is_the_same_name, renamed_source_name,
};
use crate::library_paths::UserArea;
use crate::log::Level;
use crate::names::{lecture_digest_key, validate_lecture_source_path, validate_path_component};
use crate::python::WorkerOutput;
use crate::reading_state::ReadingState;
use crate::repo_locks::hold_repo_lock_within;
use crate::role::assert_can_write;
use crate::source_flags::FlagsFile;
use crate::Core;

/// What a Replace says when a job runs, waits or a sync holds the library.
pub const REPLACE_BUSY: &str =
    "A job is running in this library. Replace the lecture when it finishes.";

/// What a split says in the same case.
pub const SPLIT_BUSY: &str = "A job is running in this library. Try again when it finishes.";

/// What a Replace removed, as counts: the lecture's cards, its quiz questions, the concept-map
/// nodes that lost their last lecture, and the confirming user's progress entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceRemoved {
    pub cards: u64,
    pub questions: u64,
    pub nodes: u64,
    pub progress: u64,
}

/// The lecture that was reset (`digests/<stem>.md`) and what was removed from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceLectureResult {
    pub digest_file: String,
    pub removed: ReplaceRemoved,
}

/// One source moved to a new name, both paths relative to the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMove {
    pub from: String,
    pub to: String,
}

/// Hands `body` the app's own parts a library command needs: Core's hub, log and clock, the
/// runner that starts what a command frees when it ends, and the wait for the repository lock.
fn with_lecture_env<T>(core: &Core, body: impl FnOnce(&LectureEnv) -> T) -> T {
    let advance = |next| core.runner().advance(next);
    let lecture = LectureEnv {
        hub: core.runner().hub(),
        log: core.log(),
        clock: core.clock(),
        advance: &advance,
        repo_lock_timeout: core.lock_waits().import_repo_lock,
    };
    body(&lecture)
}

/// Runs the worker command `sub` as a library-wide command on `root`: registered, after the
/// repository lock is won and with no hold on the library, after `before` has run. `busy` is what
/// a refusal for a job or a hold says.
///
/// Errors: `Busy` `busy` when the library is not free to register (or came to be held while the
/// lock was awaited), `Busy` "The library is busy. Try again in a moment." when the lock stays
/// held; what `before` fails with; what the worker's end says ([`lecture_command_json`]).
fn run_command(
    core: &Core,
    root: &Path,
    busy: &str,
    before: impl FnOnce() -> Result<(), ApiError>,
    sub: &[String],
) -> Result<Value, ApiError> {
    run_command_with(core, root, busy, before, || sub.to_vec(), |_| ())
}

/// [`run_command`] for a command whose arguments are known only once `before` has run. `ended` is
/// told of the worker's end before its answer is read.
fn run_command_with(
    core: &Core,
    root: &Path,
    busy: &str,
    before: impl FnOnce() -> Result<(), ApiError>,
    sub: impl FnOnce() -> Vec<String>,
    ended: impl FnOnce(&WorkerOutput),
) -> Result<Value, ApiError> {
    let root_text = root.to_string_lossy().into_owned();
    with_lecture_env(core, |lecture| {
        let Some(command) = LibraryCommand::begin(lecture, &root_text) else {
            return Err(ApiError::busy(busy));
        };
        let ran = command.run_after(before, || {
            let output = run_captured(core, &sub())?;
            ended(&output);
            lecture_command_json(&output)
        });
        let result = match ran {
            Ok(Some(answer)) => Ok(answer),
            // The library came to be held while the command waited for the lock: nothing ran.
            Ok(None) => return Err(ApiError::busy(busy)),
            Err(error) => Err(error),
        };
        command.note_result(&result);
        result
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceLectureArgs {
    pub root: String,
    pub course: String,
    /// `digests/<stem>.md` or `<class>/digests/<stem>.md`.
    pub digest: String,
}

/// Resets a lecture so it can be rebuilt from a new file: its reading state, cards, quiz
/// questions, the confirming user's progress and its title are removed, and its source is flagged
/// for a full rebuild. Safe to run twice. The reading state goes after the repository lock is won
/// and before the worker runs; a Replace that is refused, or whose lock stays held, leaves the
/// lecture as read as it was. A Replace the worker itself refuses (its source is missing, say) has
/// cleared it already, so a run again finds nothing to clear and the cards, flags and commits are
/// as they were.
///
/// Errors: `Invalid` for a class or digest that is not what it should be, for a viewer of a shared
/// library (v0.6.3's refusal, before anything is asked) and "Invalid path" for a file the worker
/// would read or write that leads out of the library; `NotFound` for a library that is not there;
/// `Busy` "A job is running in this library. Replace the lecture when it finishes." while a job
/// runs or waits in the library, a sync runs in it or a sync conflict holds it (nothing is
/// changed), and "The library is busy. Try again in a moment." when a sync keeps the repository
/// lock past the wait (the reading state is kept); `Io` with the worker's one-line refusal (the
/// source file is missing, the file has more than one lecture, ...).
///
/// The lecture's waiting grades are held first, before anything is asked, reset or locked (see
/// [`Core::hold_grades`]): the look at the disk that says which lane is the lecture's class, when
/// the lanes do not know it yet, and a grade of the lecture that is on its way are waited for, for
/// both as long as the wait for the library's lock, and the Replace answers `Busy` "The library is
/// busy. Try again in a moment." (or "Arbor is quitting.") when they do not end, with the grades
/// back in their lane and nothing changed. A Replace that finds the queue's file unwritable
/// answers `Io` "... the Replace was not started." before anything is reset. Held grades a past
/// run left for the lecture are judged first, as the start judges them: they are held when the
/// digest's hash is the one they kept, and dropped when it is not. The held grades are dropped when
/// the lecture was reset (the worker exited 0, whatever it printed) and put back at the front of
/// their lane when it was not. A worker that was killed, by its deadline or by the quit, is taken
/// not to have reset it.
pub fn replace_lecture(
    core: &Core,
    args: ReplaceLectureArgs,
) -> Result<ReplaceLectureResult, ApiError> {
    call(core, &REPLACE_LECTURE, args, |core, args| {
        paths::course(&args.course)?;
        let key = lecture_digest_key(&args.course, &args.digest)?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let area = core.user_area(&root)?;
        worker_files::replace_lecture(&root, &area, &args.course)?;
        let lecture_id = format!("{}/{key}", args.course);
        let names = core.user_names();
        let reading = ReadingState {
            names: &names,
            clock: core.clock(),
        };
        let sub = vec![
            "replace-lecture".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
            "--course".to_string(),
            args.course.clone(),
            "--digest".to_string(),
            key,
        ];
        // The lecture's waiting grades are held before anything is asked, reset or locked: sent
        // after the reset they would land on the rebuilt lecture. The hold ends with the call:
        // dropped when the lecture was reset, put back when it was not, however the call ends. A
        // worker that exited 0 has reset it, also when its answer can't be read.
        let hold = core.hold_grades(&args.root, &args.course, &args.digest)?;
        // The files the worker moves are not new files: the watch is not believed until a while
        // after the call ends.
        let _window = core.watch_window(&root);
        let reset = Cell::new(false);
        let answer = run_command_with(
            core,
            &root,
            REPLACE_BUSY,
            || {
                // Looked at again once the lock is won: the journal and the flags may have changed
                // while the command waited, and nothing is cleared for a refusal.
                worker_files::replace_lecture(&root, &area, &args.course)?;
                reading.remove(&root, &lecture_id).map(drop)
            },
            || sub,
            |output| reset.set(output.code == Some(0)),
        );
        if reset.get() {
            hold.discard();
        } else {
            hold.release();
        }
        typed(answer?)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitSourceArgs {
    pub root: String,
    pub course: String,
    /// The source's path from the library: `<class>/.../<file>`.
    pub path: String,
}

/// New lecture: moves a source of the class to `<name>-2.<ext>` (counting up past names that are
/// taken) and flags it for its auto-name, so the next update digests it as a new file. The old
/// lecture stays as a lecture whose source is gone. Returns the move, both paths from the library.
///
/// Errors: as [`replace_lecture`], with "Invalid path" for a path that is not a plain path under
/// the class, and `Busy` "A job is running in this library. Try again when it finishes." for a job
/// or a hold; `Io` with the worker's one-line refusal ("Invalid path" for a path that is no source
/// of the class, ...).
pub fn split_source(core: &Core, args: SplitSourceArgs) -> Result<SourceMove, ApiError> {
    call(core, &SPLIT_SOURCE, args, |core, args| {
        paths::course(&args.course)?;
        validate_lecture_source_path(&args.course, &args.path)?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let area = core.user_area(&root)?;
        worker_files::split_source(&root, &area, &args.course, &args.path)?;
        let _window = core.watch_window(&root);
        let sub = vec![
            "split-source".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
            "--course".to_string(),
            args.course.clone(),
            "--path".to_string(),
            args.path.clone(),
        ];
        let answer = run_command(
            core,
            &root,
            SPLIT_BUSY,
            || worker_files::split_source(&root, &area, &args.course, &args.path),
            &sub,
        )?;
        typed(answer)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepProgressArgs {
    pub root: String,
    pub course: String,
    /// The source's path from the library: `<class>/.../<file>`.
    pub path: String,
}

/// Keeps a lecture's progress on a "Replace not finished" source: its `replace_pending` flag
/// becomes `rebuild`, and the source is digested again into its lecture. It edits this machine's
/// flags only, so it asks the worker for nothing, is no library-wide command, is refused to no
/// role, and works whatever state the lecture's digest is in and while a sync conflict holds the
/// library. It takes the repository lock before the flags lock, never the other way round. A
/// source that is not `replace_pending` is left as it is.
///
/// Errors: `Invalid` for a class or path that is not what it should be and "Invalid path" for a
/// flags file that leads out of the library; `NotFound` for a library that is not there; `Busy`
/// "The library is busy. Try again in a moment." when the repository lock stays held; `Io`
/// "Couldn't update the library's flags. Try again." when the flags lock stays held, and for a
/// flags file that is damaged. Nothing is changed by an error.
pub fn keep_progress(core: &Core, args: KeepProgressArgs) -> Result<(), ApiError> {
    call(core, &KEEP_PROGRESS, args, |core, args| {
        paths::course(&args.course)?;
        validate_lecture_source_path(&args.course, &args.path)?;
        let root = paths::existing_library(&args.root)?;
        let waits = core.lock_waits();
        let _repo_lock = hold_repo_lock_within(&root, waits.import_repo_lock)?;
        let names = core.user_names();
        FlagsFile::open(&root, &names, core.git())?.update(
            &args.path,
            |flags| {
                if flags.replace_pending {
                    flags.replace_pending = false;
                    flags.rebuild = true;
                }
            },
            waits.flags_lock,
        )?;
        Ok(())
    })
}

/// What `apply_auto_names` returns: the sources it renamed, and one line for each source it could
/// not name. Both can be set: the moves made stay made, and the failed sources keep their flag, so
/// the next call tries them again. `moves` is empty while a job runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoNamesResult {
    pub moves: Vec<SourceMove>,
    pub failures: Vec<String>,
}

/// What every per-source failure line of `apply-auto-names` starts with: "Couldn't name <path>
/// after its title: ..." and "Couldn't finish an earlier change to <path>: ...". Its standard
/// error holds other lines too, which are no failure of a source: `uv run` reports a rebuilt
/// environment there.
const AUTO_NAME_FAILURE_PREFIX: &str = "Couldn't ";

/// The per-source failure lines of an `apply-auto-names` that ended in an error.
fn auto_name_failure_lines(stderr: &str) -> Vec<String> {
    let mut lines = stderr_lines(stderr);
    lines.retain(|line| line.starts_with(AUTO_NAME_FAILURE_PREFIX));
    lines
}

/// `apply-auto-names`, read as v0.6.3 read it: a clean run, a run that named some sources and
/// failed on others (exit 1, the moves still on stdout, one failure line each on stderr: a partial
/// success), or a failure with nothing named. Only the worker's failure lines are failures of
/// sources. An error that is none of them (the library can't be written, an unknown end) is the
/// worker's last line, so a failure is never reported as nothing.
fn auto_names_result(output: &WorkerOutput) -> Result<AutoNamesResult, ApiError> {
    let moves = crate::python::parse::parse_worker_json_output(&output.stdout, "", Some(0))
        .ok()
        .and_then(|value| serde_json::from_value::<Vec<SourceMove>>(value).ok());
    match (output.code, moves) {
        (Some(0), Some(moves)) => Ok(AutoNamesResult {
            moves,
            failures: Vec::new(),
        }),
        (Some(0), None) => Err(ApiError::io(
            "The worker's answer to apply-auto-names was not a list of moves.",
        )),
        (_, Some(moves)) => {
            let mut failures = auto_name_failure_lines(&output.stderr);
            if failures.is_empty() {
                failures.push(failure_message(output));
            }
            Ok(AutoNamesResult { moves, failures })
        }
        (_, None) => {
            let lines = auto_name_failure_lines(&output.stderr);
            if output.code == Some(1) && !lines.is_empty() {
                Err(ApiError::io(lines.join("\n")))
            } else {
                Err(failure(output))
            }
        }
    }
}

/// Whether the worker's answer says that this call moved no file: a list of moves with none in it,
/// or a refusal that is its own failure lines (exit 1, nothing on standard output). Any other end,
/// such as an answer that can't be read or a worker that was stopped, may follow moves.
///
/// The answer covers this call's own new moves, and no more. The worker first finishes a move that
/// a killed worker left in its journal, and moves a file back when its commit fails, and lists
/// neither: a call that did either can still answer `[]`, or fail with only failure lines. The
/// window is then given back, and the watch's report of those moves is believed. That costs one
/// plan (a read, one worker call), which finds nothing pending: a finished move carries the file's
/// path in the manifest and its flags with it, and an undone one puts them back, so nothing starts
/// and no review opens (see `backend/auto_update.rs`: nothing pending, nothing starts).
fn answered_moving_nothing(
    output: &WorkerOutput,
    result: &Result<AutoNamesResult, ApiError>,
) -> bool {
    match result {
        Ok(done) => done.moves.is_empty(),
        Err(_) => {
            output.code == Some(1)
                && output.stdout.trim().is_empty()
                && !auto_name_failure_lines(&output.stderr).is_empty()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyAutoNamesArgs {
    pub root: String,
}

/// Looks at what `apply-auto-names` would read and write in the library as it is now.
fn check_auto_name_files(root: &Path, area: &UserArea, flags: &FlagsFile) -> Result<(), ApiError> {
    let flagged = flags.auto_named();
    worker_files::apply_auto_names(root, area, &flagged)
}

/// Clears the `auto_name` flag of each flagged source whose new name fails the path check, which
/// the worker would give it and would not look at. The worker can't be changed and names every
/// flagged source in one run, so the check is made here, before it runs; a refused name is
/// skipped with one log line that names neither the title nor the file. A source the worker
/// leaves to itself (no lecture yet, its file gone, no title, a name of its own) is not looked
/// at: clearing its flag is the worker's to decide. A source a job would hold back is one the
/// worker doesn't name, and Core can't tell it from the others: its flag is cleared too, and
/// stays so after the user's rebuild.
///
/// Errors: `Io` "Couldn't update the library's flags. Try again." when the flags lock stays held.
fn skip_refused_names(core: &Core, root: &Path, flags: &FlagsFile) -> Result<(), ApiError> {
    let flagged = flags.auto_named();
    for source in auto_name_sources(root, &flagged) {
        let Some(name) = auto_name_of(root, &source) else {
            continue;
        };
        if is_the_same_name(file_name_of(&source.path), &name)
            || validate_path_component(&name, "file name").is_ok()
        {
            continue;
        }
        flags.update(
            &source.path,
            |flags| flags.auto_name = false,
            core.lock_waits().flags_lock,
        )?;
        core.log().log(
            Level::Warn,
            "lectures",
            "a source was left under its name: the name a model chose for it fails the path check",
        );
    }
    Ok(())
}

/// Names every flagged source after its lecture's title. Does nothing while a job runs or waits in
/// the library or it is held (a sync runs, or a sync conflict holds it), whoever asked: that gives
/// the same empty result as a run with nothing to name. Names some and fails on others: the moves
/// are returned with one line per failure, which is a partial success; nothing named and something
/// failed is an error carrying those lines.
///
/// A name the worker would give that fails the path check is skipped before any file moves: see
/// [`skip_refused_names`]. Core asks at start and each time a library goes from busy to idle
/// after a job ran in it (see the follow-up module of the backend).
///
/// The files it moves are Core's own, so the folder watch is not believed about them for the
/// length of the call and for [`Timings::watch_ignore`](crate::Timings::watch_ignore) after it.
/// The window is given back only when this call can have made no new move: the library kept the
/// call out, the call was refused before the worker was asked, or the worker answered that it
/// moved nothing. Any other end renews it, an error included (a deadline, an answer that can't be
/// read, a worker that died), because the worker may have moved files before it failed, and a
/// report of such a move believed would start an Update that costs the user money. v0.6.3 gave
/// the window back on every error; this is a deliberate difference.
///
/// The answer does not cover every file the worker touches: it first finishes a move that a killed
/// worker left in its journal, and moves a file back when its commit fails, and lists neither. A
/// call that did either gives the window back too, and the report of those moves is believed once:
/// one plan, which finds nothing pending (see [`answered_moving_nothing`]).
///
/// Errors: `Invalid` for a viewer of a shared library (v0.6.3's refusal, before anything is asked)
/// and "Invalid path" for a file the worker would read or write that leads out of the library;
/// `NotFound` for a library that is not there; `Busy` "The library is busy. Try again in a moment."
/// when a sync keeps the repository lock past the wait (nothing is changed); `Io` "Couldn't update
/// the library's flags. Try again." when the flags lock stays held, and the worker's failure lines
/// or its last line when nothing could be named.
pub fn apply_auto_names(
    core: &Core,
    args: ApplyAutoNamesArgs,
) -> Result<AutoNamesResult, ApiError> {
    Ok(apply_auto_names_if_taken(core, args)?.unwrap_or_default())
}

/// [`apply_auto_names`] that says whether the library took the call: `None` when a job, a sync or
/// a conflict kept it out (nothing was asked of the worker), and `Some` with what the worker named
/// otherwise, which is empty when there was nothing to name.
pub(crate) fn apply_auto_names_if_taken(
    core: &Core,
    args: ApplyAutoNamesArgs,
) -> Result<Option<AutoNamesResult>, ApiError> {
    call(core, &APPLY_AUTO_NAMES, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let area = core.user_area(&root)?;
        let names = core.user_names();
        let flags = FlagsFile::open(&root, &names, core.git())?;
        check_auto_name_files(&root, &area, &flags)?;
        let root_text = root.to_string_lossy().into_owned();
        let sub = vec![
            "apply-auto-names".to_string(),
            "--root".to_string(),
            root_text.clone(),
        ];
        // The files it moves are not new files. A window is given back (and never one a later
        // call opened) only when nothing can have moved: a file the user drops into a class
        // folder just after a job ended is not one of its moves.
        let window = core.watch_window(&root);
        let asked = Cell::new(false);
        let moved_nothing = Cell::new(false);
        let outcome = with_lecture_env(core, |lecture| {
            let Some(command) = LibraryCommand::begin(lecture, &root_text) else {
                return Ok(None);
            };
            let ran = command.run_after(
                || {
                    // Looked at again once the lock is won: what the worker reads may have
                    // changed while the command waited.
                    check_auto_name_files(&root, &area, &flags)?;
                    skip_refused_names(core, &root, &flags)
                },
                || {
                    asked.set(true);
                    run_captured(core, &sub)
                },
            );
            let Some(output) = ran? else {
                // The library came to be held while the command waited for the lock.
                return Ok(None);
            };
            let result = auto_names_result(&output);
            moved_nothing.set(answered_moving_nothing(&output, &result));
            command.note_result(&match &result {
                Ok(done) => Ok(serde_json::to_value(&done.moves).unwrap_or_default()),
                Err(error) => Err(error.clone()),
            });
            result.map(Some)
        });
        // Once the worker was asked, any end but its own word that it moved nothing (a deadline,
        // an answer that can't be read, a worker that died) may follow moves it made, and their
        // reports are still to come.
        if asked.get() && !moved_nothing.get() {
            drop(window);
        } else {
            window.lift();
        }
        outcome
    })
}

/// What a rename says when a job runs, waits or a sync holds the library.
pub const RENAME_BUSY: &str =
    "A job is running in this library. Rename the lecture when it finishes.";

/// What `rename_lecture` returns: the worker's answer. `source_path` is where the lecture's source
/// is now, and `None` when the lecture has none; `commit` is the revision of the rename, and
/// `None` when nothing was committed (no work tree to commit to yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameLectureResult {
    /// The lecture: `<class>/digests/<file>.md`.
    pub digest: String,
    /// The title as the worker keeps it: white space collapsed.
    pub title: String,
    pub source_path: Option<String>,
    pub source_renamed: bool,
    pub commit: Option<String>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameLectureArgs {
    pub root: String,
    pub course: String,
    /// `digests/<stem>.md` or `<class>/digests/<stem>.md`.
    pub digest: String,
    pub title: String,
}

/// Renames a lecture: the digest's `# title` and, when the lecture owns it, its source file. The
/// dated digest file keeps its name, so progress, chats and citations stay attached.
///
/// The title is trimmed. When the file name the title makes fails the path check, the title is
/// changed and the source keeps its name (`--keep-source-name`), with one log line that names
/// neither title nor file. The command registers like the others, so no job starts beside it, and
/// is refused for the same reasons.
///
/// Errors: `Invalid` for a class or digest that is not what it should be, for a title the worker
/// would refuse (empty, over 120 characters, a control character: its own words, before anything
/// is asked), for a viewer of a shared library, and "Invalid path" for a file the worker would read
/// or write that leads out of the library; `NotFound` for a library that is not there; `Busy`
/// [`RENAME_BUSY`] while a job runs or waits, a sync runs or a conflict holds the library, and "The
/// library is busy. Try again in a moment." when a sync keeps the repository lock past the wait;
/// `Io` with the worker's one-line refusal (the lecture is not there, a file of that name is
/// already in the folder, ...).
pub fn rename_lecture(
    core: &Core,
    args: RenameLectureArgs,
) -> Result<RenameLectureResult, ApiError> {
    call(core, &RENAME_LECTURE, args, |core, args| {
        paths::course(&args.course)?;
        let key = lecture_digest_key(&args.course, &args.digest)?;
        let title = args.title.trim();
        let kept = normalize_title(title).map_err(ApiError::invalid)?;
        let root = paths::existing_library(&args.root)?;
        assert_can_write(core.git(), &root)?;
        let area = core.user_area(&root)?;
        worker_files::rename_lecture(&root, &area, &args.course, &key)?;
        let _window = core.watch_window(&root);
        let keep_source_name = Cell::new(false);
        let answer = run_command_with(
            core,
            &root,
            RENAME_BUSY,
            || {
                worker_files::rename_lecture(&root, &area, &args.course, &key)?;
                // The name is worked out from the library as it is once the lock is won.
                if let Some(name) = renamed_source_name(&root, &args.course, &key, &kept) {
                    if validate_path_component(&name, "file name").is_err() {
                        keep_source_name.set(true);
                        core.log().log(
                            Level::Warn,
                            "lectures",
                            "a lecture was renamed and its source left under its name: the name the title makes fails the path check",
                        );
                    }
                }
                Ok(())
            },
            || {
                let mut sub = vec![
                    "rename-lecture".to_string(),
                    "--root".to_string(),
                    root.to_string_lossy().into_owned(),
                    "--course".to_string(),
                    args.course.clone(),
                    "--digest".to_string(),
                    key.clone(),
                    // `--title=` so a title that starts with a dash is not read as an option.
                    format!("--title={title}"),
                ];
                if keep_source_name.get() {
                    sub.push("--keep-source-name".to_string());
                }
                sub
            },
            |_| (),
        )?;
        typed(answer)
    })
}
