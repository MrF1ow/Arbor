//! The files the Python worker reads or writes by itself for the study commands and class settings. The worker
//! follows links, so each is checked before a library is handed to it: one that leads out of the
//! library is "Invalid path" and the worker is not asked. A file that is not there is fine.
//!
//! What each command touches is read from `python/src/arbor_worker/`:
//!
//! * `study-plan status`: `<class>/study/plan.md` and `.arbor/users/<me>/<class>/plan_state/*.jsonl`.
//! * `study-plan toggle`: those, and it writes `plan_state/<machine id>.jsonl`, takes the machine
//!   id from `.arbor/users/<me>/local/machine.json` (made, with `.machine.json.lock`, when it is
//!   not there, and `.git/info/exclude` is added to), locks `.git/arbor-locks/progress-<class>.lock`,
//!   and commits the progress files it finds changed.
//! * `append-card`: the digest, `<class>/study/flashcards.json` and `origins.json` (both
//!   written), and `.git/arbor-locks/study-<class>.lock`.
//! * `study-today`: for every class folder, what the two plan commands and the progress commands
//!   read (decks, quizzes, concepts, plan, the user's `progress.json`, every user's `history`,
//!   the older progress files and `<class>/study/progress.json`, `.arbor/courses.json`) and write
//!   (progress, history, the locks and `applied-<class>.json`, the machine id, the older files'
//!   `.bak`).
//! * `course-meta set`: `.arbor/courses.json`, through `.arbor/.courses.json.tmp`.
//! * `replace-lecture`: see [`replace_lecture`]; `split-source`: see [`split_source`]. Both first
//!   finish a move a killed worker left in the journal (`source-moves.json`, beside the flags),
//!   which names files of the class: [`journal`].
//!
//! * `sync --show`: [`sync_show`]; `sync --shared` and `--no-shared`: [`sync_set_shared`];
//!   `sync --set-remote`: nothing of the library's own. `sync` and `sync-continue`: [`sync_run`];
//!   `sync-resolve`: [`sync_resolve`]; `sync-abort`: [`sync_abort`]. What a sync touches
//!   ([`sync_touches`]) is one list, which the commits that sync after themselves use too.
//!
//! Every one but `status` commits, under `.git/arbor-locks/git.lock`, and reads the user's role
//! from `.arbor/library.json` for it. After the commit, all but
//! `course-meta set` read `.arbor/settings.json` and, where it asks for that, sync the library:
//! that reads `jobs-running` and what a sync touches ([`sync_touches`]).
//!
//! The worker keeps its locks, and adds to `.git/info/exclude`, only when `<library>/.git` is a
//! folder (a link to one counts). Where `.git` is a file (a linked worktree or a submodule) or is
//! not there, its locks are in `.arbor/locks/` and it adds `.arbor/locks` to the library's
//! `.gitignore`; the exclude file, and `git.lock` where `.git` is a file, are then in the folder git
//! names, which is not the library's. So the
//! `.git/...` files are checked in the first case and the other two places in the second.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::api::paths::{worker_may_index, worker_may_index_class, worker_may_read};
use crate::casefold::casefold;
use crate::error::ApiError;
use crate::import::is_plain_name;
use crate::lecture_sources::{
    abspath, auto_name_sources, class_of_source, is_inside_library, source_of_lecture,
    LectureSource,
};
use crate::library_paths::{resolve_entry, resolve_for_write, UserArea};
use crate::python_json::read_like_python;

/// Fails as "Invalid path" when `relative`, which the worker writes, leads out of the library. A
/// name longer than the system takes can't be a link: the worker fails on it with its own words.
fn may_write(root: &Path, relative: impl AsRef<Path>) -> Result<(), ApiError> {
    let relative = relative.as_ref();
    let looked_up = fs::symlink_metadata(root.join(relative));
    if looked_up.is_err_and(|error| error.kind() == ErrorKind::InvalidFilename) {
        return Ok(());
    }
    resolve_for_write(root, relative).map(drop)
}

/// The names of the files in `dir` that end with `suffix`, as the worker's `glob` takes them (the
/// bare name `.md` is one for `*.md`). A folder that is not there, or can't be listed, has none.
fn names_ending(root: &Path, dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join(dir)) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| name.as_encoded_bytes().ends_with(suffix.as_bytes()))
        .map(|name| dir.join(name))
        .collect()
}

fn read_all_ending(root: &Path, dir: &Path, suffix: &str) -> Result<(), ApiError> {
    worker_may_read(root, dir)?;
    for file in names_ending(root, dir, suffix) {
        worker_may_read(root, file)?;
    }
    Ok(())
}

/// Whether `id` is a UUID as Python writes one, the only form the worker takes for a machine id:
/// lower-case hex digits in groups of 8, 4, 4, 4 and 12.
fn is_canonical_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// The machine id the worker would use, when `machine.json` has one that is a canonical UUID. The
/// worker makes a new id where it has none.
///
/// Errors: `Invalid` "Invalid path" for a link that leads out of the library, which is not opened.
fn machine_id(root: &Path, area: &UserArea) -> Result<Option<String>, ApiError> {
    let file = area.relative("local").join("machine.json");
    worker_may_read(root, &file)?;
    let text = fs::read_to_string(root.join(file)).unwrap_or_default();
    let value = read_like_python(&text).unwrap_or_default();
    Ok(value
        .get("machine_id")
        .and_then(Value::as_str)
        .filter(|id| is_canonical_uuid(id))
        .map(str::to_string))
}

/// Whether the worker takes `<root>/.git` for a folder, as Python's `Path.is_dir()` does: a link
/// to one is a folder too.
fn git_is_a_folder(root: &Path) -> bool {
    root.join(".git").is_dir()
}

/// The locks the worker takes, where it keeps them: `.git/arbor-locks/` with the library's
/// `.git/info/exclude`, or `.arbor/locks/` with the library's `.gitignore`.
fn writes_locks(root: &Path, locks: &[String], exclude: bool) -> Result<(), ApiError> {
    if git_is_a_folder(root) {
        if exclude {
            may_write(root, ".git/info/exclude")?;
        }
        for lock in locks {
            may_write(root, Path::new(".git").join("arbor-locks").join(lock))?;
        }
        return Ok(());
    }
    for lock in locks {
        may_write(root, Path::new(".arbor").join("locks").join(lock))?;
    }
    if !locks.is_empty() {
        may_write(root, ".gitignore")?;
    }
    Ok(())
}

/// What the worker touches for every commit: the member list, which has the user's role, and the
/// lock of a library whose `.git` is a folder.
fn commits(root: &Path) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/library.json")?;
    if git_is_a_folder(root) {
        may_write(root, ".git/arbor-locks/git.lock")?;
    }
    Ok(())
}

/// Whether the library may ask for a sync after every commit. A settings file that isn't JSON here
/// counts as asking: Python also reads `NaN` and `Infinity`.
fn syncs_after_commit(root: &Path) -> bool {
    let Ok(text) = fs::read_to_string(root.join(".arbor/settings.json")) else {
        return false;
    };
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(&text) else {
        return true;
    };
    !matches!(
        settings.get("sync_after_commit"),
        None | Some(serde_json::Value::Null | serde_json::Value::Bool(false))
    )
}

/// The conflict session of a sync, which a person can read and edit.
const CONFLICT_SESSION: &str = ".arbor/sync-conflict.json";

/// What a sync touches in the library, from its first look at the role to the index it rebuilds
/// after a pull. What git itself brings in or takes out (the working tree, `.git/config`, the
/// refs) is git's to place.
///
/// * `.arbor/library.json`, for the role, is the commit's own ([`commits`]).
/// * `.arbor/sync.json` (`_read_shared`, `sync.py:179`) picks merge or rebase.
/// * `.gitignore` (`_append_gitignore_entries`, `sync.py:234`) is read, appended to and, when
///   it changed, committed.
/// * The conflict session (`_write_conflict_session`, `sync.py:453`, and `_load_conflict_session`,
///   `sync.py:459`) is written when a pull conflicts and read again when it goes on.
/// * `.arbor/users/<me>/local/sync.json` (`write_last_synced_at`, `sync.py:540`) records the time
///   of a good sync, and `.git/info/exclude` (`ensure_local_state_excluded`, `sync.py:493`) gets
///   the line that keeps that folder out of git.
/// * `.git/arbor-locks/sync-owed` (`clear_sync_owed`, `gitstate.py:180`) is removed by a good sync.
/// * After a pull that moved the head the worker indexes the whole library again
///   (`_rebuild_after_sync`, `sync.py:472`): every class and its files are read and the database
///   is written ([`crate::db::stays_inside`], [`worker_may_index`]).
fn sync_touches(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/sync.json")?;
    worker_may_read(root, ".gitignore")?;
    may_write(root, ".gitignore")?;
    worker_may_read(root, CONFLICT_SESSION)?;
    may_write(root, CONFLICT_SESSION)?;
    may_write(root, area.relative("local").join("sync.json"))?;
    if git_is_a_folder(root) {
        may_write(root, ".git/info/exclude")?;
        may_write(root, ".git/arbor-locks/sync-owed")?;
    }
    crate::db::stays_inside(root)?;
    worker_may_index(root)
}

/// What the worker reads and writes for a commit that a sync may follow: the lock, the settings
/// that ask for the sync and, where they do, what a sync touches ([`sync_touches`]) and its
/// marker for running jobs.
fn commits_and_syncs(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    commits(root)?;
    worker_may_read(root, ".arbor/settings.json")?;
    if !syncs_after_commit(root) {
        return Ok(());
    }
    sync_touches(root, area)?;
    if git_is_a_folder(root) {
        worker_may_read(root, ".git/arbor-locks/jobs-running")?;
    }
    Ok(())
}

/// What `sync --show` reads (`commands.py:1694-1708`): the shared flag in `.arbor/sync.json`
/// (`sync.py:179`) and the time of the user's last sync in `.arbor/users/<me>/local/sync.json`
/// (`read_last_synced_at`, `sync.py:524`). The remote is git's own answer. It writes nothing.
pub(crate) fn sync_show(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/sync.json")?;
    worker_may_read(root, area.relative("local").join("sync.json"))
}

/// What `sync --shared` and `--no-shared` write (`set_shared`, `sync.py:198`): `.arbor/sync.json`,
/// whose folder it makes. `sync --set-remote` opens no file of the library: `git remote` writes
/// git's own config.
pub(crate) fn sync_set_shared(root: &Path) -> Result<(), ApiError> {
    may_write(root, ".arbor/sync.json")
}

/// What `sync` and `sync-continue` touch: the lock and the member list a commit takes
/// ([`commits`], for the role), and what a sync touches ([`sync_touches`]). `sync-continue` also
/// writes each file of the conflict session that has a choice (`_apply_file_choice`,
/// `sync.py:727`): the session is a file anyone can edit, so each path in it is looked at as the
/// worker writes it, `root / path`.
pub(crate) fn sync_run(root: &Path, area: &UserArea, continues: bool) -> Result<(), ApiError> {
    commits(root)?;
    sync_touches(root, area)?;
    if continues {
        for path in conflict_paths(root) {
            may_write(root, below_root(root, &path)?)?;
        }
    }
    Ok(())
}

/// The paths of the files of the conflict session that the worker may write: those it does not
/// call binary. A session that is not there or not JSON has none, as the worker reads none.
fn conflict_paths(root: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(root.join(CONFLICT_SESSION)) else {
        return Vec::new();
    };
    let session = read_like_python(&text).unwrap_or_default();
    let Some(Value::Array(files)) = session.get("files") else {
        return Vec::new();
    };
    files
        .iter()
        .filter(|file| file.get("binary").and_then(Value::as_bool) != Some(true))
        .filter_map(|file| file.get("path").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// What `sync-resolve` reads and writes (`resolve_conflict`, `sync.py:699`): the conflict
/// session, loaded and written back whole.
pub(crate) fn sync_resolve(root: &Path) -> Result<(), ApiError> {
    worker_may_read(root, CONFLICT_SESSION)?;
    may_write(root, CONFLICT_SESSION)
}

/// What `sync-abort` touches (`abort_sync`, `sync.py:791`): the lock, the conflict session
/// (looked at and removed) and the marker of an owed sync (removed). The rebase or merge it ends
/// is git's.
pub(crate) fn sync_abort(root: &Path) -> Result<(), ApiError> {
    if git_is_a_folder(root) {
        may_write(root, ".git/arbor-locks/git.lock")?;
        may_write(root, ".git/arbor-locks/sync-owed")?;
    }
    worker_may_read(root, CONFLICT_SESSION)?;
    may_write(root, CONFLICT_SESSION)
}

/// What `library-create` reads and writes (`create_shared_library`, `library.py:354`): the member
/// list (read when it is there already, then by the commit for the user's role), `.arbor/sync.json`
/// (`set_shared`, `sync.py:198`, which makes `.arbor/`), `.arbor/library.json` (written when it was
/// not there) and the lock of the commit that follows it. The remote and the user's email are
/// git's own answers. Nothing else of the library is opened, and no sync follows.
pub(crate) fn library_create(root: &Path) -> Result<(), ApiError> {
    commits(root)?;
    worker_may_read(root, ".arbor/sync.json")?;
    may_write(root, ".arbor/library.json")?;
    may_write(root, ".arbor/sync.json")
}

/// What `library-members` and `library-provider` read and write (`set_library_members` and
/// `set_library_provider`, `library.py:305` and `:330`): the member list, read for the role and
/// written back whole, the lock of the one commit that follows, and nothing else. No sync follows.
pub(crate) fn library_write(root: &Path) -> Result<(), ApiError> {
    commits(root)?;
    may_write(root, ".arbor/library.json")
}

/// What `classify-import` reads: the library's settings, the class folder and the folder picked
/// files are imported into (which it lists for names), the class's manifest and the digest files
/// of the lectures whose sources a pick's name clashes with. It writes nothing, and reads the picked
/// files themselves, which are the user's own.
pub(crate) fn classify_import(
    root: &Path,
    course: &str,
    subfolder: Option<&str>,
    picks: &[String],
) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/settings.json")?;
    let class = Path::new(course);
    worker_may_read(root, class)?;
    if let Some(sub) = subfolder {
        worker_may_read(root, class.join(sub))?;
    }
    worker_may_read(root, class.join("arbor-course.json"))?;
    for digest in crate::import::digest_files_a_check_reads(root, course, subfolder, picks)? {
        worker_may_read(root, class.join(digest))?;
    }
    Ok(())
}

/// What `course-meta set` reads and writes. No sync follows its commit.
pub(crate) fn course_meta(root: &Path) -> Result<(), ApiError> {
    for file in [".arbor/courses.json", ".arbor/.courses.json.tmp"] {
        may_write(root, file)?;
    }
    commits(root)
}

/// The machine id and the user's lock of a library: written by every command that records
/// something.
fn writes_machine_and_locks(
    root: &Path,
    area: &UserArea,
    locks: &[String],
) -> Result<(), ApiError> {
    let local = area.relative("local");
    worker_may_read(root, local.join("machine.json"))?;
    may_write(root, local.join("machine.json"))?;
    may_write(root, local.join(".machine.json.lock"))?;
    writes_locks(root, locks, true)
}

/// The plan of a class and the user's record of which tasks are done.
fn reads_plan(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    worker_may_read(root, Path::new(course).join("study"))?;
    worker_may_read(root, Path::new(course).join("study").join("plan.md"))?;
    read_all_ending(
        root,
        &area.relative(Path::new(course).join("plan_state")),
        ".jsonl",
    )
}

/// What `study-plan status` reads.
pub(crate) fn plan_status(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    reads_plan(root, area, course)
}

/// What `study-plan toggle` reads and writes.
pub(crate) fn plan_toggle(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    reads_plan(root, area, course)?;
    writes_machine_and_locks(root, area, &[format!("progress-{course}.lock")])?;
    let state = area.relative(Path::new(course).join("plan_state"));
    let file = match machine_id(root, area)? {
        Some(id) => format!("{id}.jsonl"),
        None => "machine.jsonl".to_string(),
    };
    may_write(root, state.join(file))?;
    commit_files(root, area, course)?;
    commits_and_syncs(root, area)
}

/// The progress files a commit of a class's progress looks at.
fn commit_files(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    worker_may_read(root, area.relative(Path::new(course).join("progress.json")))?;
    worker_may_read(root, Path::new(course).join("study").join("progress.json"))?;
    read_all_ending(
        root,
        &area.relative(Path::new(course).join("history")),
        ".jsonl",
    )
}

/// What `append-card` reads and writes for one digest.
pub(crate) fn append_card(
    root: &Path,
    area: &UserArea,
    course: &str,
    digest: &str,
) -> Result<(), ApiError> {
    let class = Path::new(course);
    worker_may_read(root, class.join(digest))?;
    let study = class.join("study");
    worker_may_read(root, &study)?;
    for name in ["flashcards.json", "origins.json"] {
        worker_may_read(root, study.join(name))?;
        may_write(root, study.join(name))?;
    }
    writes_locks(root, &[format!("study-{course}.lock")], false)?;
    commits_and_syncs(root, area)
}

/// The folders of the top of a library that are never a class, whatever case they are in.
const NOT_CLASSES: [&str; 5] = ["_arbor_cache", "study", "digests", "local", "chat"];

/// Whether the worker's `list_knowledge_courses` lists the folder `name` as a class: not hidden, not
/// one of the reserved names (compared case-folded), and a name `validate_course_name` takes. A
/// link to a folder is not one either; the caller sees to that with the kind of the entry.
fn worker_lists_as_class(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !NOT_CLASSES.contains(&casefold(name).as_str())
}

/// What `study-today` reads and writes for the whole library: every class folder the worker
/// lists, which is what [`worker_lists_as_class`] and a folder that is no link say.
pub(crate) fn study_today(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    let me = area;
    writes_machine_and_locks(root, me, &[])?;
    commits_and_syncs(root, me)?;
    worker_may_read(root, ".arbor/courses.json")?;
    worker_may_read(root, ".arbor/users")?;
    let users = names_ending(root, Path::new(".arbor/users"), "");
    for entry in fs::read_dir(root).map_err(|e| ApiError::io(e.to_string()))? {
        let Ok(entry) = entry else { continue };
        let is_class = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_class || !worker_lists_as_class(&name) {
            continue;
        }
        study_class(root, me, &name, &users)?;
    }
    Ok(())
}

/// What `study-today` reads and writes for one class `name`, which every user's history it reads
/// (`users`) the names of: the class's decks, plan and progress files, the older progress files
/// and their backups, the machine id, the locks and the commit. `study-plan` reads the same for the
/// class it plans.
fn study_class(root: &Path, me: &UserArea, name: &str, users: &[PathBuf]) -> Result<(), ApiError> {
    let class = Path::new(name);
    worker_may_read(root, class.join("digests"))?;
    reads_plan(root, me, name)?;
    for file in ["flashcards.json", "quiz.json", "concepts.json"] {
        worker_may_read(root, class.join("study").join(file))?;
    }
    for kind in ["flashcards", "quiz"] {
        let old = Path::new(".arbor")
            .join("progress")
            .join(format!("{name}.{kind}.json"));
        worker_may_read(root, &old)?;
        may_write(root, old.with_extension("json.bak"))?;
    }
    writes_machine_and_locks(
        root,
        me,
        &[
            format!("progress-{name}.lock"),
            format!("applied-{name}.json"),
        ],
    )?;
    commit_files(root, me, name)?;
    may_write(root, me.relative(class.join("progress.json")))?;
    // `lecture_reset` rows of every user's history decide which items a replace removed.
    for user in users {
        read_all_ending(root, &user.join(name).join("history"), ".jsonl")?;
    }
    if let Some(id) = machine_id(root, me)? {
        may_write(
            root,
            me.relative(class.join("history").join(format!("{id}.jsonl"))),
        )?;
    }
    Ok(())
}

/// What `study-plan` (making a plan) reads and writes for the class `course`: the due cards and
/// weak topics it works out, which read and migrate the class's progress as `study-today` does,
/// the exam date it reads from `.arbor/courses.json` (and writes there, through `course-meta`'s
/// files, when one is given), the plan file it replaces, and the commit of that file.
pub(crate) fn study_plan(
    root: &Path,
    area: &UserArea,
    course: &str,
    sets_exam_date: bool,
) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/courses.json")?;
    worker_may_read(root, ".arbor/users")?;
    let users = names_ending(root, Path::new(".arbor/users"), "");
    study_class(root, area, course, &users)?;
    if sets_exam_date {
        course_meta(root)?;
    }
    let study = Path::new(course).join("study");
    may_write(root, study.join("plan.md"))?;
    commits_and_syncs(root, area)
}

/// What `study-progress` reads and writes for the class `course`, whichever action it is: every
/// action loads the class's progress as `study-today` does for each class (migrating an older
/// file, which writes the progress, the machine id and the locks), and every one commits what it
/// finds changed, which a sync may follow.
pub(crate) fn study_progress(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/courses.json")?;
    worker_may_read(root, ".arbor/users")?;
    let users = names_ending(root, Path::new(".arbor/users"), "");
    study_class(root, area, course, &users)?;
    commits_and_syncs(root, area)
}

/// What the worker of an Update or a study job reads and writes of the class `course`: the library's
/// cache folder and `.gitignore`, the class's manifest, notebook, digests and part notes, the study
/// files, the class's lock, the index, and the commit. (It looks at each part note itself, and
/// refuses one behind a link.) An Update also reads what [`plan_update`] checks: it plans the whole
/// library again.
pub(crate) fn job(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    for path in ["_arbor_cache", ".gitignore"] {
        may_write(root, path)?;
    }
    reindexes(root, course)?;
    let class = Path::new(course);
    for file in ["arbor-course.json", "course.md"] {
        may_write(root, class.join(file))?;
    }
    may_write(root, class.join("digests").join("parts"))?;
    let study = class.join("study");
    may_write(root, &study)?;
    for file in REPLACED_STUDY_FILES {
        may_write(root, study.join(file))?;
    }
    may_write(root, study.join("citations.json"))?;
    writes_locks(root, &[format!("study-{course}.lock")], false)?;
    commits_and_syncs(root, area)
}

/// The folders of a class the worker never takes a source from.
const NOT_SOURCE_FOLDERS: [&str; 5] = [".git", ".arbor", "study", "digests", "_arbor_cache"];

/// Whether the worker takes the file called `name` for a source: a PDF, a slide deck or a Word
/// document, by its last extension in any case (a name that is only an extension has none).
fn is_source_name(name: &std::ffi::OsStr) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["pdf", "pptx", "docx"]
                .iter()
                .any(|source| source.eq_ignore_ascii_case(extension))
        })
}

/// Reads every source below `folder` of a class as the worker's discovery does: each file below it
/// but in a folder of [`NOT_SOURCE_FOLDERS`], a link to a file included, and no folder that is a
/// link.
fn reads_sources_in(root: &Path, folder: &Path) -> Result<(), ApiError> {
    let Ok(entries) = fs::read_dir(root.join(folder)) else {
        return Ok(());
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let path = folder.join(&name);
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let skipped = name
                .to_str()
                .is_some_and(|name| NOT_SOURCE_FOLDERS.contains(&name));
            if !skipped {
                reads_sources_in(root, &path)?;
            }
        } else if is_source_name(&name) && root.join(&path).is_file() {
            worker_may_read(root, &path)?;
        }
    }
    Ok(())
}

/// What `plan-update` reads and writes for the whole library: the settings, this user's source flags,
/// every class folder the worker lists (its manifest, the sources it hashes and counts the pages of,
/// the digest files it compares). When this user's journal holds a record it also finishes the moves
/// there ([`journal`]), which writes and commits; a viewer's plan does not, and the worker settles
/// nothing then, but the files a settle would write are checked all the same, since which of the two
/// it is depends on the role the worker asks.
pub(crate) fn plan_update(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    worker_may_read(root, ".arbor/settings.json")?;
    worker_may_read(root, area.relative("local").join("source-flags.json"))?;
    let courses = journal_courses(root, area)?;
    if !journal_records(root, area)?.is_empty() {
        commits_and_syncs(root, area)?;
        reads_jobs_marker(root)?;
        flags_and_journal_files(root, area)?;
        for course in &courses {
            journal(root, area, course)?;
        }
    }
    for entry in fs::read_dir(root).map_err(|e| ApiError::io(e.to_string()))? {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // As `Path.is_dir()`: a link to a folder is one.
        if NOT_SOURCE_FOLDERS.contains(&name.as_str()) || !entry.path().is_dir() {
            continue;
        }
        let class = Path::new(&name);
        worker_may_read(root, class)?;
        worker_may_read(root, class.join("arbor-course.json"))?;
        read_all_ending(root, &class.join("digests"), ".md")?;
        reads_sources_in(root, class)?;
    }
    Ok(())
}

/// What `chat` reads to answer one question: the library's search index and the lectures it can
/// bring up, which are the files `reindex` reads (the class's folder and notebook, its digests and
/// study files; for the whole library, every class's). It writes nothing of its own.
pub(crate) fn chat(root: &Path, course: Option<&str>) -> Result<(), ApiError> {
    crate::db::stays_inside(root)?;
    match course {
        Some(course) => worker_may_index_class(root, Path::new(course)),
        None => worker_may_index(root),
    }
}

// --- the lecture commands ----------------------------------------------------------------------

/// Where the flags of this user's sources, the journal of the moves in flight and their lock are,
/// relative to the library: `.arbor/users/<me>/local/`.
const FLAGS_FILES: [&str; 3] = [
    "source-flags.json",
    "source-moves.json",
    "source-flags.lock",
];

/// The flags and the journal: read, and written under their lock. A link at any of them or at
/// a folder on the way leads the worker's write out of the library.
fn flags_and_journal_files(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    let local = area.relative("local");
    for name in FLAGS_FILES {
        worker_may_read(root, local.join(name))?;
        may_write(root, local.join(name))?;
    }
    if git_is_a_folder(root) {
        may_write(root, ".git/info/exclude")?;
    }
    Ok(())
}

/// The file a path of a journal record is, relative to the library, when the worker takes it for a
/// file of the class `course` (`_check_record_paths`: under the class folder, not the folder
/// itself, as `abspath` reads it), in any way it can be written ([`below_root`]). `None` for a path the worker refuses before it touches anything.
///
/// Errors: `Invalid` "Invalid path" for a path with a `..` part that leads out of the library
/// through a link ([`below_root`]).
fn named_in_class(root: &Path, course: &str, named: &str) -> Result<Option<PathBuf>, ApiError> {
    named_under(root, Path::new(course), named)
}

/// The path from `root` of the file the worker opens as `root / named`: a full path into the library
/// is taken from its root, empty and `.` parts are left out, and each `..` part is taken as the
/// system takes it: up from the folder before it, which may be a link to another one. The path may
/// climb above the library and come back. A folder that is not there is left as written: nothing
/// can be opened through it.
///
/// Errors: `Invalid` "Invalid path" when that leads out of the library.
fn below_root(root: &Path, named: &str) -> Result<PathBuf, ApiError> {
    let invalid = || ApiError::invalid("Invalid path");
    let real_root = root.canonicalize().map_err(|_| invalid())?;
    let mut out = PathBuf::new();
    for part in root.join(named).components() {
        match part {
            Component::ParentDir => {
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.strip_prefix(root)
        .or_else(|_| out.strip_prefix(&real_root))
        .map(Path::to_path_buf)
        .map_err(|_| invalid())
}

/// [`named_in_class`] for any folder `base` of the library: the library itself (an empty `base`)
/// for a path the manifest names.
fn named_under(root: &Path, base: &Path, named: &str) -> Result<Option<PathBuf>, ApiError> {
    if named.contains('\0') {
        return Ok(None);
    }
    let base = abspath(&root.join(base));
    let target = abspath(&root.join(named));
    if target == base || !target.starts_with(&base) {
        return Ok(None);
    }
    below_root(root, named).map(Some)
}

/// The records of the journal. One that can't be read, or is not what the worker reads, has none:
/// the worker reads it as empty too.
///
/// Errors: `Invalid` "Invalid path" for a link that leads out of the library, which is not opened.
fn journal_records(root: &Path, area: &UserArea) -> Result<Vec<Value>, ApiError> {
    let file = area.relative("local").join("source-moves.json");
    worker_may_read(root, &file)?;
    let text = fs::read_to_string(root.join(file)).unwrap_or_default();
    let mut doc = read_like_python(&text).unwrap_or_default();
    Ok(match doc.get_mut("moves").map(Value::take) {
        Some(Value::Array(moves)) => moves,
        _ => Vec::new(),
    })
}

/// The class a record of the journal says it is of.
fn course_of(record: &Value) -> Option<&str> {
    record.get("course").and_then(Value::as_str)
}

/// The classes the journal has a record of that the worker takes for a class: one plain folder of
/// the library. A record of any other class is refused by the worker before it touches a file.
fn journal_courses(root: &Path, area: &UserArea) -> Result<Vec<String>, ApiError> {
    let mut courses: Vec<String> = journal_records(root, area)?
        .iter()
        .filter_map(course_of)
        .filter(|course| crate::lecture_sources::is_plain_relative(course) && !course.contains('/'))
        .map(str::to_string)
        .collect();
    courses.sort();
    courses.dedup();
    Ok(courses)
}

/// What finishing the moves a killed worker left in this class touches. The journal is a file
/// anyone can edit: each record names a source's old and new path, the paths it commits and a
/// digest, and a recovery moves, rewrites and commits them. The worker refuses the names that are
/// not in the class; each of the others is checked here: a source as the entry that is moved, and the
/// digest, which is read and written in place, as what a link at it leads to. A recovery also rewrites the
/// class manifest and the titles in `.arbor/courses.json`.
fn journal(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    let mut records = journal_records(root, area)?;
    records.retain(|record| course_of(record) == Some(course));
    if records.is_empty() {
        return Ok(());
    }
    let mut names: Vec<String> = Vec::new();
    for record in &records {
        for key in ["old", "new"] {
            names.extend(record.get(key).and_then(Value::as_str).map(str::to_string));
        }
        if let Some(Value::Array(paths)) = record.get("paths") {
            names.extend(paths.iter().filter_map(Value::as_str).map(str::to_string));
        }
        if let Some(digest) = record.get("digest").and_then(Value::as_str) {
            if let Some(file) = named_in_class(root, course, &format!("{course}/{digest}"))? {
                worker_may_read(root, &file)?;
                may_write(root, &file)?;
            }
        }
    }
    for named in names {
        if let Some(file) = named_in_class(root, course, &named)? {
            may_move(root, &file)?;
        }
    }
    let manifest = Path::new(course).join("arbor-course.json");
    worker_may_read(root, &manifest)?;
    may_write(root, &manifest)?;
    course_meta(root)
}

/// Fails as "Invalid path" when the folders of `relative` lead out of the library. A link at the
/// end is the entry that is moved or replaced, and what it leads to is not touched.
fn may_move(root: &Path, relative: impl AsRef<Path>) -> Result<(), ApiError> {
    let relative = relative.as_ref();
    let looked_up = fs::symlink_metadata(root.join(relative));
    if looked_up.is_err_and(|error| error.kind() == ErrorKind::InvalidFilename) {
        return Ok(());
    }
    resolve_entry(root, relative).map(drop)
}

/// What the worker's reindex of one class reads, and the database it writes.
fn reindexes(root: &Path, course: &str) -> Result<(), ApiError> {
    crate::db::stays_inside(root)?;
    worker_may_index_class(root, Path::new(course))
}

/// The study files a Replace plans from and writes: the deck, the quiz, the concept map, the
/// manifest of what was generated and the origins of the cards.
const REPLACED_STUDY_FILES: [&str; 5] = [
    "flashcards.json",
    "quiz.json",
    "concepts.json",
    "manifest.json",
    "origins.json",
];

/// What `replace-lecture` reads and writes for the lecture `key` (`digests/<file>.md`) of a class.
///
/// It never opens the digest or the source: it looks at whether they are files, and the lecture's
/// source is only a key of the flags. It reads the class manifest, the user's progress and every
/// user's history, and the study files; writes the study files, the user's progress, this
/// machine's history, the titles in `.arbor/courses.json` and the flags, under the locks of the
/// class's progress, the library's git and the class's study files; commits, which may sync; and
/// reindexes the class (which makes and writes the database). Before all of it, it finishes the
/// moves in the journal ([`journal`]).
pub(crate) fn replace_lecture(root: &Path, area: &UserArea, course: &str) -> Result<(), ApiError> {
    let class = Path::new(course);
    journal(root, area, course)?;
    commit_files(root, area, course)?;
    may_write(root, area.relative(class.join("progress.json")))?;
    may_write(root, class.join("study").join("progress.json"))?;
    may_write(root, class.join("study").join("progress.json.bak"))?;
    for user in names_ending(root, Path::new(".arbor/users"), "") {
        read_all_ending(root, &user.join(course).join("history"), ".jsonl")?;
    }
    let history = area.relative(class.join("history"));
    let file = match machine_id(root, area)? {
        Some(id) => format!("{id}.jsonl"),
        None => "machine.jsonl".to_string(),
    };
    may_write(root, history.join(file))?;
    let study = class.join("study");
    worker_may_read(root, &study)?;
    for name in REPLACED_STUDY_FILES {
        worker_may_read(root, study.join(name))?;
        may_write(root, study.join(name))?;
    }
    writes_machine_and_locks(
        root,
        area,
        &[
            format!("progress-{course}.lock"),
            format!("study-{course}.lock"),
        ],
    )?;
    flags_and_journal_files(root, area)?;
    course_meta(root)?;
    commits_and_syncs(root, area)?;
    reindexes(root, course)
}

/// What `split-source` reads and writes for the source `path` (`<class>/.../<file>`, which the
/// worker refuses unless it is written plainly: nothing is touched then).
///
/// It lists the folder of the source for names, reads the manifest of the class and of each folder
/// above the source (to tell whether a name is a source's), moves the source to a new name beside
/// it, writes the flags and the journal under their lock, commits, which may sync, and reindexes
/// the class. Before all of it, it finishes the moves in the journal ([`journal`]).
pub(crate) fn split_source(
    root: &Path,
    area: &UserArea,
    course: &str,
    path: &str,
) -> Result<(), ApiError> {
    let plain = !path.starts_with('/') && path.split('/').all(is_plain_name);
    if !plain || !path.starts_with(&format!("{course}/")) {
        return Ok(());
    }
    journal(root, area, course)?;
    let source = Path::new(path);
    let folder = source.parent().unwrap_or(Path::new(course));
    worker_may_read(root, folder)?;
    for above in folder
        .ancestors()
        .take_while(|above| *above != Path::new(""))
    {
        worker_may_read(root, above.join("arbor-course.json"))?;
    }
    may_move(root, source)?;
    flags_and_journal_files(root, area)?;
    commits_and_syncs(root, area)?;
    reindexes(root, course)
}

/// What the worker reads of a library to see whether a job runs: the marker of the app's own jobs.
fn reads_jobs_marker(root: &Path) -> Result<(), ApiError> {
    if git_is_a_folder(root) {
        worker_may_read(root, ".git/arbor-locks/jobs-running")?;
    }
    Ok(())
}

/// What `apply-auto-names` reads and writes for a library whose flags name `flagged`: every source
/// with its `auto_name` flag set.
///
/// It asks who the user is and takes the library's lock, checks for a running job, finishes the
/// moves the journal holds for every class ([`journal`] for each), reads the flags and the manifest
/// of the class of each flagged source and, for each source it takes as far as a name
/// ([`auto_name_sources`]): reads the digest of the lecture and the source (to see
/// whether a job would hold it back), lists its folder for names, moves it, rewrites the manifest and
/// the flags, commits (which may sync) and reindexes the class. A flag it only clears (the source's
/// file is gone) is a write to the flags and nothing more.
pub(crate) fn apply_auto_names(
    root: &Path,
    area: &UserArea,
    flagged: &[String],
) -> Result<(), ApiError> {
    commits(root)?;
    reads_jobs_marker(root)?;
    let courses = journal_courses(root, area)?;
    for course in &courses {
        journal(root, area, course)?;
    }
    if flagged.is_empty() && courses.is_empty() {
        return worker_may_read(root, area.relative("local").join("source-flags.json"));
    }
    flags_and_journal_files(root, area)?;
    // Before Core reads one itself, and also for a source that comes to no name.
    for course in flagged.iter().filter_map(|path| class_of_source(path)) {
        worker_may_read(root, Path::new(course).join("arbor-course.json"))?;
    }
    let sources = auto_name_sources(root, flagged);
    if sources.is_empty() && courses.is_empty() {
        return Ok(());
    }
    commits_and_syncs(root, area)?;
    let mut indexed: Vec<&str> = courses.iter().map(String::as_str).collect();
    for source in &sources {
        let class = Path::new(&source.course);
        may_write(root, class.join("arbor-course.json"))?;
        worker_may_read(root, class.join(&source.digest))?;
        worker_may_read(root, &source.path)?;
        if let Some(folder) = Path::new(&source.path).parent() {
            worker_may_read(root, folder)?;
        }
        may_move(root, &source.path)?;
        indexed.push(&source.course);
    }
    indexed.sort_unstable();
    indexed.dedup();
    for course in indexed {
        reindexes(root, course)?;
    }
    Ok(())
}

/// What `rename-lecture` reads and writes for the lecture `key` (`digests/<file>.md`) of a class.
///
/// It first finishes the moves of the class in the journal ([`journal`]), then reads the class
/// manifest, the digest (which it rewrites with its new heading) and `.arbor/courses.json` (which
/// takes the title), lists the folder of the lecture's source for names, moves the source,
/// rewrites the manifest and the flags, commits, which may sync, and reindexes the class.
pub(crate) fn rename_lecture(
    root: &Path,
    area: &UserArea,
    course: &str,
    key: &str,
) -> Result<(), ApiError> {
    let class = Path::new(course);
    journal(root, area, course)?;
    reads_jobs_marker(root)?;
    let manifest = class.join("arbor-course.json");
    worker_may_read(root, &manifest)?;
    may_write(root, &manifest)?;
    worker_may_read(root, class.join(key))?;
    may_write(root, class.join(key))?;
    worker_may_read(root, ".arbor/courses.json")?;
    if let LectureSource::Path { path, .. } = source_of_lecture(root, course, key) {
        if is_inside_library(root, &path) {
            if let Some(file) = named_under(root, Path::new(""), &path)? {
                if let Some(folder) = file.parent() {
                    worker_may_read(root, folder)?;
                }
                may_move(root, &file)?;
            }
        }
    }
    flags_and_journal_files(root, area)?;
    course_meta(root)?;
    commits_and_syncs(root, area)?;
    reindexes(root, course)
}
