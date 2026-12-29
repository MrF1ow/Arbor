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
//!
//! Every one but `status` commits, under `.git/arbor-locks/git.lock`, and reads the user's role
//! from `.arbor/library.json` for it. After the commit, all but
//! `course-meta set` read `.arbor/settings.json` and, where it asks for that, sync the library:
//! that reads `.arbor/sync.json` and `jobs-running` and writes `.arbor/sync-conflict.json`, the
//! user's `local/sync.json`, `.gitignore` and `sync-owed`.
//!
//! The worker keeps its locks, and adds to `.git/info/exclude`, only when `<library>/.git` is a
//! folder (a link to one counts). Where `.git` is a file (a linked worktree or a submodule) or is
//! not there, its locks are in `.arbor/locks/` and it adds `.arbor/locks` to the library's
//! `.gitignore`; the exclude file, and `git.lock` where `.git` is a file, are then in the folder git
//! names, which is not the library's. So the
//! `.git/...` files are checked in the first case and the other two places in the second.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::api::paths::worker_may_read;
use crate::casefold::casefold;
use crate::error::ApiError;
use crate::library_paths::{resolve_for_write, UserArea};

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
fn machine_id(root: &Path, area: &UserArea) -> Option<String> {
    let path = root.join(area.relative("local").join("machine.json"));
    let text = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let id = value.get("machine_id")?.as_str()?;
    is_canonical_uuid(id).then(|| id.to_string())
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

/// What the worker reads and writes for a commit that a sync may follow: the lock, the settings
/// that ask for the sync and, where they do, the sync's own state, its markers for running jobs and
/// the `.gitignore` it adds to. What git itself brings in is git's to place.
fn commits_and_syncs(root: &Path, area: &UserArea) -> Result<(), ApiError> {
    commits(root)?;
    worker_may_read(root, ".arbor/settings.json")?;
    if !syncs_after_commit(root) {
        return Ok(());
    }
    worker_may_read(root, ".arbor/sync.json")?;
    may_write(root, ".arbor/sync-conflict.json")?;
    may_write(root, area.relative("local").join("sync.json"))?;
    may_write(root, ".gitignore")?;
    if git_is_a_folder(root) {
        may_write(root, ".git/info/exclude")?;
        worker_may_read(root, ".git/arbor-locks/jobs-running")?;
        may_write(root, ".git/arbor-locks/sync-owed")?;
    }
    Ok(())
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
    let file = match machine_id(root, area) {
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
        let class = Path::new(&name);
        worker_may_read(root, class.join("digests"))?;
        reads_plan(root, me, &name)?;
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
        commit_files(root, me, &name)?;
        may_write(root, me.relative(class.join("progress.json")))?;
        // `lecture_reset` rows of every user's history decide which items a replace removed.
        for user in &users {
            read_all_ending(root, &user.join(&name).join("history"), ".jsonl")?;
        }
        if let Some(id) = machine_id(root, me) {
            may_write(
                root,
                me.relative(class.join("history").join(format!("{id}.jsonl"))),
            )?;
        }
    }
    Ok(())
}
