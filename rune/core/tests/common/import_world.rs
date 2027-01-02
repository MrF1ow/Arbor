//! A library with a class in it, for the tests of what an import copies and flags.
//!
//! The library is a git repository of the test's own scratch folder (`library_in`), its user is
//! the address of [`Lib`], and the import runs through the same functions the api calls, with the
//! lock waits a test can live with (two seconds for the repo lock, a fifth of one for the flags
//! lock).
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::import::picked::ReadHooks;
use arbor_core::import::{import_sources, ImportChoice, ImportEnv, ImportRequest};
use arbor_core::source_flags::{FlagsFile, SourceFlags};
use arbor_core::ApiError;
use serde_json::{json, Value};

use super::files::Lib;
use super::{library_in, Scratch};

/// SHA-256 of the bytes `%PDF-v1`, from `sha256sum`: not computed with the code under test.
pub const HASH_V1: &str = "b1b3d161cf83ac2e3293b05caf711698275abd07ee933e4e2a38be95e9e695bf";
/// SHA-256 of the bytes `%PDF-old`.
pub const HASH_OLD: &str = "16ff3831be647eb8252881b0d99702926a179a545de258ac803afe794c3196ac";
/// SHA-256 of the bytes `%PDF-v2`.
pub const HASH_V2: &str = "1dc4ae9d516c93b8b424f6dfa6c405c5027bf69fc04437beae0818b5541bbe54";

pub const JOB_RUNNING: &str = "A job is running in this class. Try again when it finishes.";
pub const LIBRARY_BUSY: &str = "The library is busy. Try again in a moment.";
pub const FLAGS_FAILED: &str = "Couldn't update the library's flags. Try again.";

pub const REPO_WAIT: Duration = Duration::from_secs(2);
pub const FLAGS_WAIT: Duration = Duration::from_millis(200);

/// A library and the way to import into it.
pub struct World {
    pub lib: Lib,
}

impl World {
    /// A library with no class.
    pub fn new(name: &str) -> World {
        let scratch = Scratch::new();
        let root = library_in(&scratch, name);
        World {
            lib: Lib::init(scratch, root),
        }
    }

    /// A library with an empty class `Biology`.
    pub fn with_class(name: &str) -> World {
        let world = World::new(name);
        fs::create_dir_all(world.course()).unwrap();
        world
    }

    /// A class with `lecture.pdf` (bytes `%PDF-v1`) digested into `digests/d.md`.
    pub fn digested(name: &str) -> World {
        let world = World::with_class(name);
        let course = world.course();
        fs::create_dir_all(course.join("digests")).unwrap();
        fs::write(course.join("lecture.pdf"), b"%PDF-v1").unwrap();
        fs::write(course.join("digests").join("d.md"), b"# Cells\n").unwrap();
        world.write_manifest("Biology", digested_manifest(HASH_V1));
        world
    }

    pub fn root(&self) -> &Path {
        &self.lib.root
    }

    pub fn course(&self) -> PathBuf {
        self.root().join("Biology")
    }

    /// A file to import: written under `<library>/inbox/<name>`, its path as text.
    pub fn inbox_file(&self, name: &str, bytes: &[u8]) -> String {
        self.file_in("inbox", name, bytes)
    }

    /// Where `inbox_file` puts `name`.
    pub fn inbox_path(&self, name: &str) -> PathBuf {
        self.root().join("inbox").join(name)
    }

    /// A file written under `<library>/<folder>/<name>`, its path as text.
    pub fn file_in(&self, folder: &str, name: &str, bytes: &[u8]) -> String {
        let dir = self.root().join(folder);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    pub fn write_manifest(&self, course: &str, manifest: Value) {
        write_course_manifest(self.root(), course, manifest);
    }

    pub fn read_manifest(&self, course: &str) -> Value {
        serde_json::from_slice(
            &fs::read(self.root().join(course).join("arbor-course.json")).unwrap(),
        )
        .unwrap()
    }

    /// The flags kept for `source` (its path relative to the library).
    pub fn flags_of(&self, source: &str) -> SourceFlags {
        FlagsFile::open(self.root(), &self.lib.git, &self.lib.git)
            .unwrap()
            .read(source)
    }

    /// The flags file of this library's user.
    pub fn flags_file(&self) -> PathBuf {
        self.lib.local_dir().join("source-flags.json")
    }

    /// Changes the flags of `source` the way an import does: in one locked read and write.
    pub fn set_flags(&self, source: &str, change: impl FnOnce(&mut SourceFlags)) {
        FlagsFile::open(self.root(), &self.lib.git, &self.lib.git)
            .unwrap()
            .update(source, change, Duration::from_secs(5))
            .unwrap();
    }

    /// The lock file beside it.
    pub fn flags_lock_file(&self) -> PathBuf {
        self.lib.local_dir().join("source-flags.lock")
    }

    /// An import of `picks` into `Biology`.
    pub fn import<'a>(&'a self, picks: &[&str]) -> Import<'a> {
        Import {
            world: self,
            course: "Biology".to_string(),
            picks: picks.iter().map(|p| p.to_string()).collect(),
            sub: None,
            choices: HashMap::new(),
            busy: false,
            repo_wait: REPO_WAIT,
            flags_wait: FLAGS_WAIT,
            race: None,
        }
    }

    /// The import of `pick` into `Biology` with one choice for it.
    pub fn choose(&self, pick: &str, choice: ImportChoice) -> Result<Vec<String>, ApiError> {
        self.import(&[pick]).choice(pick, choice).run()
    }

    /// Every file under the class, with the folders, as paths relative to it.
    pub fn class_tree(&self) -> Vec<String> {
        super::files::tree(&self.course())
    }
}

/// What to import, built up and then run.
pub struct Import<'a> {
    world: &'a World,
    course: String,
    picks: Vec<String>,
    sub: Option<String>,
    choices: HashMap<String, ImportChoice>,
    busy: bool,
    repo_wait: Duration,
    flags_wait: Duration,
    race: Option<&'a dyn Fn()>,
}

impl<'a> Import<'a> {
    pub fn course(mut self, course: &str) -> Self {
        self.course = course.to_string();
        self
    }

    pub fn sub(mut self, folder: &str) -> Self {
        self.sub = Some(folder.to_string());
        self
    }

    pub fn choice(mut self, pick: &str, choice: ImportChoice) -> Self {
        self.choices.insert(pick.to_string(), choice);
        self
    }

    /// A job is running in the class.
    pub fn busy(mut self) -> Self {
        self.busy = true;
        self
    }

    /// `race` runs once, after the plan and under the repo lock, before the first copy: the point
    /// where a writer's file can land in the class between the scan and the copy. It rides on the
    /// check for a running job, which an import makes only when a pick overwrites a stored file,
    /// so a racing test picks one file with `Update`.
    pub fn race(mut self, race: &'a dyn Fn()) -> Self {
        self.race = Some(race);
        self
    }

    pub fn waits(mut self, repo: Duration, flags: Duration) -> Self {
        self.repo_wait = repo;
        self.flags_wait = flags;
        self
    }

    pub fn run(self) -> Result<Vec<String>, ApiError> {
        self.run_with(&ReadHooks::none())
    }

    /// Runs with `hooks` stepping in while the picked files are read.
    pub fn run_with(self, hooks: &ReadHooks) -> Result<Vec<String>, ApiError> {
        let (busy, race) = (self.busy, self.race);
        let class_busy = move || {
            if let Some(race) = race {
                race();
            }
            busy
        };
        let setup = ImportEnv {
            git: &self.world.lib.git,
            names: &self.world.lib.git,
            class_busy: &class_busy,
            repo_lock_wait: self.repo_wait,
            flags_lock_wait: self.flags_wait,
            hooks,
        };
        import_sources(
            &ImportRequest {
                root: self.world.root(),
                course: &self.course,
                paths: &self.picks,
                subfolder: self.sub.as_deref(),
                choices: &self.choices,
            },
            &setup,
        )
    }
}

pub fn write_course_manifest(root: &Path, course: &str, manifest: Value) {
    fs::write(
        root.join(course).join("arbor-course.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

/// Writes `bytes` to the file and gives it a modification time ten seconds on, so a file read
/// before is seen to differ whatever the clock's grain.
pub fn rewrite_later(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(10))
        .unwrap();
}

/// The manifest of a class whose `lecture.pdf` was digested into `digests/d.md` from the bytes with
/// this hash: the source with its hash and a record, as the worker writes them.
pub fn digested_manifest(hash: &str) -> Value {
    json!({
        "version": 2,
        "records": [{
            "source_path": "Biology/lecture.pdf",
            "source_hash": hash,
            "digest_file": "digests/d.md",
        }],
        "sources": {
            "Biology/lecture.pdf": {
                "source_hash": hash,
                "page_count": 3,
                "fingerprint_kind": "pdf_image",
                "page_fingerprints": ["a", "b", "c"],
                "updated_at": "2026-01-01T00:00:00Z",
            }
        },
        "lectures": {
            "digests/d.md": {
                "digest_sha": "x",
                "parts": [{"start": 1, "end": 3, "file": "parts/d/p1-3.md", "kind": "digest"}],
            }
        },
    })
}

/// Flags with only the one `change` sets.
pub fn only(change: impl FnOnce(&mut SourceFlags)) -> SourceFlags {
    let mut flags = SourceFlags::default();
    change(&mut flags);
    flags
}

pub fn no_flags() -> SourceFlags {
    SourceFlags::default()
}

/// The temp files an overwrite left in `dir`: the hidden names it writes before the rename.
pub fn temp_leftovers(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".arbor-tmp-"))
        .collect();
    found.sort();
    found
}

/// The exclusive lock the app and the worker share on the library's git folder, held by the test:
/// what a sync or a commit holds while it runs. Let go by dropping it.
pub struct HeldRepoLock(pub fs::File);

impl World {
    /// Takes the repo lock as a sync does.
    pub fn hold_repo_lock(&self) -> HeldRepoLock {
        let path = arbor_core::repo_locks::repo_lock_path(self.root()).expect("a git folder");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .unwrap();
        file.lock().unwrap();
        HeldRepoLock(file)
    }

    /// Whether the repo lock is held by someone right now: asked with a lock of its own, which
    /// can't be had while another handle holds it, this process's included.
    pub fn repo_lock_is_held(&self) -> bool {
        let path = arbor_core::repo_locks::repo_lock_path(self.root()).expect("a git folder");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .unwrap();
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }

    /// Whether the repo lock is free within ten seconds. One look is not enough: a process that
    /// another test's thread is starting has a copy of every open descriptor between its fork and
    /// its exec, so a lock that was let go can look held for a moment.
    pub fn repo_lock_comes_free(&self) -> bool {
        arbor_core::repo_locks::hold_repo_lock_within(self.root(), Duration::from_secs(10)).is_ok()
    }

    /// Holds the flags lock, as the worker's `source_flags.py` does while it writes.
    pub fn hold_flags_lock(&self) -> HeldRepoLock {
        fs::create_dir_all(self.lib.local_dir()).unwrap();
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.flags_lock_file())
            .unwrap();
        file.lock().unwrap();
        HeldRepoLock(file)
    }

    /// The names in `dir`, sorted: what a failed import must leave as it found it.
    pub fn names_in(&self, dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

/// Runs `run` (an import of one picked file) while a sync holds the repo lock. The sync lets go
/// only after it has run `pull`, and it does that once the import has planned: the import has
/// read its pick to the end by then (to hash it for the clash), and it goes on to wait for the
/// lock. So the import planned from the library as it was before the pull and finds
/// the pulled one once it has the lock. Gives what `run` gave and how many times the picked
/// files were opened.
pub fn while_a_sync_pulls<T>(
    world: &World,
    pull: impl FnOnce() + Send + 'static,
    run: impl FnOnce(&ReadHooks) -> T,
) -> (T, usize) {
    let sync = world.hold_repo_lock();
    let (planned_tx, planned_rx) = std::sync::mpsc::channel::<()>();
    let pulling = std::thread::spawn(move || {
        // The import ends before it plans only when it fails, and then there is nothing to wait
        // for: the limit ends the wait.
        let _ = planned_rx.recv_timeout(Duration::from_secs(60));
        pull();
        drop(sync);
    });
    let opens = std::cell::Cell::new(0usize);
    let count = |_: &Path| opens.set(opens.get() + 1);
    let hashed = |_: &Path| {
        // Only the first end of a read is waited for.
        let _ = planned_tx.send(());
    };
    let result = run(&ReadHooks {
        before_open: &count,
        after_read: &hashed,
        ..ReadHooks::none()
    });
    drop(planned_tx);
    pulling.join().unwrap();
    (result, opens.get())
}

/// How many times each path was opened for reading, counted by the hook. For a test that reads
/// how often a picked file is read.
pub struct OpenCount(pub std::cell::Cell<usize>);

impl OpenCount {
    pub fn new() -> OpenCount {
        OpenCount(std::cell::Cell::new(0))
    }

    pub fn count(&self) -> usize {
        self.0.get()
    }

    /// Runs `run` with hooks that count the opens.
    pub fn with<T>(&self, run: impl FnOnce(&ReadHooks) -> T) -> T {
        let before = |_: &Path| self.0.set(self.0.get() + 1);
        run(&ReadHooks {
            before_open: &before,
            ..ReadHooks::none()
        })
    }
}

/// How long a test waits for an import that may block, before it fails.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Runs `work` on a thread of its own and gives what it answered. Fails the test when it does not
/// answer within [`LIMIT`], after `unblock` has been tried: a pipe that nothing writes to holds
/// whoever opened it, and the test ends instead of waiting for it.
pub fn within_limit<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    unblock: impl FnOnce(),
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    match rx.recv_timeout(LIMIT) {
        Ok(answer) => answer,
        Err(_) => {
            unblock();
            panic!("the import did not answer within {LIMIT:?}");
        }
    }
}

/// Opens the write end of the pipe at `path` without waiting for a reader, which lets a reader
/// that is stuck opening it go.
pub fn open_pipe_for_writing(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
}

impl World {
    /// The import of `picks` into `Biology` with no choices, on a thread of its own and with a time
    /// limit; `before_open` stands in the reader as it opens each pick.
    pub fn import_limited(
        &self,
        picks: &[&str],
        before_open: fn(&Path),
        pipe: Option<PathBuf>,
    ) -> Result<Vec<String>, ApiError> {
        let git = self.lib.git.clone();
        let root = self.root().to_path_buf();
        let paths: Vec<String> = picks.iter().map(|p| p.to_string()).collect();
        within_limit(
            move || {
                let hooks = ReadHooks {
                    before_open: &before_open,
                    ..ReadHooks::none()
                };
                let busy = || false;
                let setup = ImportEnv {
                    git: &git,
                    names: &git,
                    class_busy: &busy,
                    repo_lock_wait: REPO_WAIT,
                    flags_lock_wait: FLAGS_WAIT,
                    hooks: &hooks,
                };
                import_sources(
                    &ImportRequest {
                        root: &root,
                        course: "Biology",
                        paths: &paths,
                        subfolder: None,
                        choices: &HashMap::new(),
                    },
                    &setup,
                )
            },
            move || {
                if let Some(pipe) = pipe {
                    open_pipe_for_writing(&pipe);
                }
            },
        )
    }
}
