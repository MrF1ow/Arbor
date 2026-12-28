//! A library's SQLite file, `.arbor/arbor.db`.
//!
//! Job rows, job event lines and the full-text search index live in it, and the Python worker's
//! indexer writes the same file, so any number of connections, in this process and others, open
//! it at once. Every connection runs in WAL mode (readers and a writer overlap) with a busy
//! timeout of [`BUSY_TIMEOUT`].
//!
//! [`with_connection`] is the one way in: it opens a connection, runs the caller's closure on it
//! and closes it before it returns, so nothing keeps a connection between calls.
//!
//! SQLite writes `-wal` back into the database file and removes the side files only when the
//! connection that closes is the only one open on the file. It tries once and does not wait, so
//! connections that close at the same moment each find the others open and none tidies up: the
//! saved rows stay in `-wal`. Closes on one library therefore take turns, and the last of them is
//! always alone. Between calls nothing of ours then depends on a side file that a sync tool might
//! delete; one deleted during a call, or while another process has the file open, can still lose
//! rows. The turns are taken in this process only: another process that closes at the same moment
//! can still leave the files.
//!
//! A loop that writes many rows does it inside one closure, on that one connection. A call made
//! from inside a closure may take the caller's connection as an argument; a write on a second
//! connection opened while the caller holds a write transaction waits out the busy timeout and
//! fails as "database is locked".

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::Connection;

use crate::error::ApiError;
use crate::log::{Level, LogWriter};

/// How long a statement waits for a lock another connection holds before it fails as
/// "database is locked". Set on every connection here, never left to the library's default.
pub const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// The retired semantic index and its SQLite sidecar files, relative to `.arbor/`.
const STALE_VECTOR_FILES: [&str; 4] = [
    "vectors.sqlite",
    "vectors.sqlite-wal",
    "vectors.sqlite-shm",
    "vectors.sqlite-journal",
];

pub fn arbor_dir(knowledge_root: &Path) -> PathBuf {
    knowledge_root.join(".arbor")
}

pub fn db_path(knowledge_root: &Path) -> PathBuf {
    arbor_dir(knowledge_root).join("arbor.db")
}

/// The files SQLite keeps for the database, beside it: the log of a write-ahead database, its
/// shared memory and the rollback journal. A connection makes, opens and deletes them where they
/// stand, so a link at any of them leads its work out of the library as one at the database does.
const DATABASE_FILES: [&str; 4] = [
    "arbor.db",
    "arbor.db-wal",
    "arbor.db-shm",
    "arbor.db-journal",
];

/// Fails as "Invalid path" when `.arbor`, the database file in it or a file SQLite keeps beside it
/// (`-wal`, `-shm`, `-journal`) is a link that leads out of the library: they are made, opened and
/// removed where the link leads, and nothing may be made, opened or removed there. Nothing is made
/// here. One that cannot be looked at (no permission, a volume that fails) is `Io`, with the
/// system's reason. [`open_connection`] runs it before it makes, opens or removes anything, so
/// every way to a connection, Core's own and the api's, is checked. It is also run by what hands
/// the database to the Python worker without opening it here (the reindex).
pub(crate) fn stays_inside(knowledge_root: &Path) -> Result<(), ApiError> {
    for name in DATABASE_FILES {
        let relative = Path::new(".arbor").join(name);
        crate::library_paths::resolve_for_write(knowledge_root, &relative)
            .map_err(|refused| cannot_look_at(&knowledge_root.join(relative)).unwrap_or(refused))?;
    }
    Ok(())
}

/// Why `path` cannot be looked at, when that is the reason it was refused and not where it leads.
/// `None` when it or its folder is a link: where that leads is then not known to be the library.
fn cannot_look_at(path: &Path) -> Option<ApiError> {
    if path.is_symlink() || path.parent().is_some_and(Path::is_symlink) {
        return None;
    }
    let error = path.canonicalize().err()?;
    let leads_wrong =
        error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ELOOP);
    (!leads_wrong).then(|| {
        ApiError::io(format!(
            "unable to open database file: {}: {error}",
            path.display()
        ))
    })
}

/// Delete the old semantic index when a library opens. Errors are logged and ignored; nothing
/// but those exact files is touched, and nothing at all when `.arbor` is a link that leads out of
/// the library (see [`stays_inside`]): the files in it are not the library's.
pub fn remove_stale_vector_index(knowledge_root: &Path, log: &LogWriter) {
    if let Err(error) = stays_inside(knowledge_root) {
        log.log(
            Level::Warn,
            "db",
            &format!(
                "did not remove the retired index of {}: {error}",
                knowledge_root.display()
            ),
        );
        return;
    }
    let dir = arbor_dir(knowledge_root);
    for name in STALE_VECTOR_FILES {
        let path = dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log.log(
                Level::Warn,
                "db",
                &format!("could not remove {}: {error}", path.display()),
            ),
        }
    }
}

/// Runs `f` on a new connection to the library's database, creating `.arbor/` and the file as
/// needed, and closes the connection when `f` is done, whether it returned, failed or panicked
/// (a transaction `f` left open is rolled back).
///
/// The library root is the user's folder and is never recreated: a deleted library is a
/// `NotFound` error, not an empty folder that comes back. Two threads or processes may open a
/// new library at the same moment; both succeed.
///
/// Errors: `Invalid` "Invalid path" when `.arbor`, the database or a file SQLite keeps beside it is
/// a link that leads out of the library (see [`stays_inside`]); nothing is made, opened or removed
/// then.
pub fn with_connection<T>(
    knowledge_root: &Path,
    log: &LogWriter,
    f: impl FnOnce(&Connection) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let open = open_connection(knowledge_root, log)?;
    f(&open)
}

/// A connection that closes under its library's closing lock, so that closes on one library take
/// turns: SQLite tidies up only when the last connection closes alone. It owns the connection from
/// the moment it is opened, so the lock covers every way the connection ends: the call returning,
/// failing or panicking, and an open that fails half way. The lock is held for the close and for
/// nothing else, so a call made inside another never waits for it.
#[derive(Debug)]
struct Open {
    conn: Option<Connection>,
    closing: Arc<Mutex<()>>,
}

impl Deref for Open {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("a connection until it is dropped")
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // A panic that poisoned the lock left nothing wrong behind it: the lock guards no data.
        let _turn = self.closing.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.conn.take());
    }
}

/// The closing locks, one per library, by the resolved path of its `.arbor` folder. The table has
/// a lock of its own, held only to look a lock up.
static CLOSING_LOCKS: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// The closing lock of the library whose `.arbor` folder is `dir`. The key is the folder's
/// resolved path, so a link or a trailing slash gets the same lock. It is looked up when the
/// connection opens, since the folder may be gone by the time the connection closes.
fn closing_lock(dir: &Path) -> Arc<Mutex<()>> {
    let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut locks = CLOSING_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks.entry(key).or_default().clone()
}

fn open_connection(knowledge_root: &Path, log: &LogWriter) -> Result<Open, ApiError> {
    if !knowledge_root.is_dir() {
        return Err(ApiError::not_found(format!(
            "Library folder not found: {}",
            knowledge_root.display()
        )));
    }
    stays_inside(knowledge_root)?;
    let dir = arbor_dir(knowledge_root);
    if !dir.is_dir() {
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            // Another thread or process made it between the check and the call.
            Err(_) if dir.is_dir() => {}
            Err(error) => return Err(ApiError::io(error.to_string())),
        }
    }
    let closing = closing_lock(&dir);
    let conn = Connection::open(db_path(knowledge_root)).map_err(io_error)?;
    let open = Open {
        conn: Some(conn),
        closing,
    };
    open.busy_timeout(BUSY_TIMEOUT).map_err(io_error)?;
    enable_wal(&open, log);
    open.execute_batch(SCHEMA).map_err(io_error)?;
    Ok(open)
}

fn io_error(error: rusqlite::Error) -> ApiError {
    ApiError::io(error.to_string())
}

/// Several jobs write rows and Python indexes into this file at the same time: WAL lets readers
/// and a writer overlap instead of failing with "database is locked". The mode is stored in the
/// file, so every later connection (Python's too) opens in WAL. A file system that cannot do WAL
/// keeps the old mode; that is logged, not an error. A connection that finds the file locked by
/// another waits for [`BUSY_TIMEOUT`], which is also how two that open a new library at the same
/// moment both succeed.
fn enable_wal(conn: &Connection, log: &LogWriter) {
    match conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0)) {
        Ok(mode) if mode.eq_ignore_ascii_case("wal") => {}
        Ok(mode) => log.log(
            Level::Warn,
            "db",
            &format!("could not enable WAL for the job database (journal mode {mode})"),
        ),
        Err(error) => log.log(
            Level::Warn,
            "db",
            &format!("could not enable WAL for the job database: {error}"),
        ),
    }
}

const SCHEMA: &str = r"
    CREATE TABLE IF NOT EXISTS jobs (
        id TEXT PRIMARY KEY NOT NULL,
        knowledge_root TEXT NOT NULL,
        status TEXT NOT NULL,
        trigger_kind TEXT NOT NULL,
        model_id TEXT,
        plan_json TEXT,
        started_at TEXT NOT NULL,
        finished_at TEXT,
        error_summary TEXT,
        exit_code INTEGER
    );
    CREATE TABLE IF NOT EXISTS job_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        job_id TEXT NOT NULL REFERENCES jobs(id),
        line TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_job_events_job_id ON job_events(job_id);
    CREATE INDEX IF NOT EXISTS idx_jobs_started_at ON jobs(started_at DESC);

    CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(
        course,
        path,
        kind,
        title,
        body,
        page_range,
        source_path,
        tokenize='porter unicode61'
    );
    ";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::mpsc;

    fn quiet() -> Arc<LogWriter> {
        let clock = Arc::new(FixedClock(chrono::DateTime::UNIX_EPOCH));
        LogWriter::with_output(
            Err(std::io::Error::other("no log in these tests")),
            "the test log",
            Level::Debug,
            clock,
            Box::new(|_| {}),
        )
    }

    fn open(root: &Path) -> Result<Open, ApiError> {
        open_connection(root, &quiet())
    }

    /// A folder to use as a library, inside a scratch folder that goes when it drops.
    fn library(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(name);
        (dir, root)
    }

    #[test]
    fn remove_stale_vector_index_deletes_only_the_vector_files() {
        let (_dir, root) = library("vectors");
        let arbor = arbor_dir(&root);
        std::fs::create_dir_all(&arbor).unwrap();
        for name in STALE_VECTOR_FILES {
            std::fs::write(arbor.join(name), b"old").unwrap();
        }
        std::fs::write(arbor.join("vectors.sqlite.bak"), b"keep").unwrap();
        std::fs::write(arbor.join("settings.json"), b"{}").unwrap();
        open(&root).unwrap();

        remove_stale_vector_index(&root, &quiet());

        for name in STALE_VECTOR_FILES {
            assert!(!arbor.join(name).exists(), "{name} should be gone");
        }
        assert!(arbor.join("vectors.sqlite.bak").is_file());
        assert!(arbor.join("settings.json").is_file());
        assert!(db_path(&root).is_file());
        // A second call with nothing left is harmless.
        remove_stale_vector_index(&root, &quiet());
    }

    #[test]
    fn open_creates_db_under_arbor_dir() {
        let (_dir, root) = library("created");
        std::fs::create_dir_all(&root).unwrap();
        open(&root).unwrap();
        assert!(db_path(&root).is_file());
    }

    #[test]
    fn open_refuses_a_missing_root_and_does_not_create_it() {
        let (_dir, root) = library("missing");
        let err = open(&root).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::NotFound);
        assert!(
            err.message.starts_with("Library folder not found:")
                && err.message.contains(root.to_string_lossy().as_ref()),
            "unexpected error: {err}"
        );
        assert!(!root.exists(), "open must not recreate the library root");
    }

    #[test]
    fn open_refuses_a_root_that_is_a_file() {
        let (_dir, root) = library("a-file");
        std::fs::write(&root, b"not a folder").unwrap();
        let err = open(&root).unwrap_err();
        assert!(
            err.message.starts_with("Library folder not found:"),
            "unexpected error: {err}"
        );
        assert!(root.is_file());
        assert_eq!(std::fs::read(&root).unwrap(), b"not a folder");
    }

    #[test]
    fn open_puts_the_database_in_wal_mode_and_keeps_it_for_later_connections() {
        let (_dir, root) = library("wal");
        std::fs::create_dir_all(&root).unwrap();
        let conn = open(&root).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        // WAL is a property of the file, so a plain connection (like Python's) sees it too.
        let plain = Connection::open(db_path(&root)).unwrap();
        let mode: String = plain
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn two_connections_write_while_one_holds_a_read_open() {
        let (_dir, root) = library("readwrite");
        std::fs::create_dir_all(&root).unwrap();
        let reader = open(&root).unwrap();
        let writer = open(&root).unwrap();
        let insert = |id: &str| {
            writer
                .execute(
                    "INSERT INTO jobs (id, knowledge_root, status, trigger_kind, started_at)
                     VALUES (?1, '/k', 'queued', 'manual', '1')",
                    [id],
                )
                .map(|_| ())
        };
        insert("j0").unwrap();
        // A read that has started holds a shared lock, which would make a
        // rollback-journal writer wait out the busy timeout and fail to commit.
        let mut stmt = reader.prepare("SELECT id FROM jobs").unwrap();
        let mut rows = stmt.query([]).unwrap();
        assert!(rows.next().unwrap().is_some());
        let started = std::time::Instant::now();
        insert("j1").unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn open_twice_on_an_existing_root_works() {
        let (_dir, root) = library("twice");
        std::fs::create_dir_all(&root).unwrap();
        open(&root).unwrap();
        open(&root).unwrap();
        assert!(db_path(&root).is_file());
    }

    /// How long a call that must still be waiting for its turn is given to prove it is not.
    const STILL_WAITING: Duration = Duration::from_millis(300);

    /// Runs `call` on a thread with `held`'s closing lock taken by the test, and fails unless the
    /// call is stuck until the lock is let go and ends once it is. `call` says `entered` when it
    /// has done everything but close its connection (or at once, when it has none).
    fn must_wait_for_the_turn(
        what: &str,
        held: &Path,
        call: impl FnOnce(&mpsc::Sender<()>) + Send + 'static,
    ) {
        let lock = closing_lock(&arbor_dir(held));
        let turn = lock.lock().unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        std::thread::spawn(move || {
            call(&entered_tx);
            let _ = ended_tx.send(());
        });
        entered
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{what}: the call never got as far as its close"));
        assert!(
            ended.recv_timeout(STILL_WAITING).is_err(),
            "{what}: the connection closed without waiting for its turn"
        );
        drop(turn);
        ended
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{what}: the connection never closed once its turn came"));
    }

    #[test]
    fn a_connection_closes_under_the_closing_lock_however_its_call_ends() {
        let quiet = quiet();
        for how in ["returns", "fails", "panics", "fails to open"] {
            let (_dir, root) = library(how);
            std::fs::create_dir_all(arbor_dir(&root)).unwrap();
            if how == "fails to open" {
                // A file that is not a database: the connection opens, the schema then fails.
                std::fs::write(db_path(&root), "x".repeat(200)).unwrap();
            } else {
                with_connection(&root, &quiet, |_| Ok(())).unwrap();
            }
            let (caller, log) = (root.clone(), quiet.clone());
            must_wait_for_the_turn(how, &root, move |entered| match how {
                "returns" => {
                    with_connection(&caller, &log, |_| {
                        entered.send(()).unwrap();
                        Ok(())
                    })
                    .unwrap();
                }
                "fails" => {
                    with_connection(&caller, &log, |_| {
                        entered.send(()).unwrap();
                        Err::<(), _>(ApiError::io("stopped half way"))
                    })
                    .unwrap_err();
                }
                "panics" => {
                    let panicked = catch_unwind(AssertUnwindSafe(|| {
                        let _ = with_connection(&caller, &log, |_| -> Result<(), ApiError> {
                            entered.send(()).unwrap();
                            panic!("a bug in the call")
                        });
                    }));
                    assert!(panicked.is_err());
                }
                _ => {
                    entered.send(()).unwrap();
                    let err = with_connection(&caller, &log, |_| Ok(())).unwrap_err();
                    assert_eq!(err.message, "file is not a database");
                }
            });
        }
    }

    #[test]
    fn every_spelling_of_a_library_closes_under_the_same_lock() {
        let quiet = quiet();
        let (dir, root) = library("spelled");
        std::fs::create_dir_all(&root).unwrap();
        with_connection(&root, &quiet, |_| Ok(())).unwrap();
        let link = dir.path().join("link-to-spelled");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let slash = PathBuf::from(format!("{}/", root.display()));
        let resolved = std::fs::canonicalize(&root).unwrap();
        for (what, spelling) in [
            ("a link", link),
            ("a trailing slash", slash),
            ("the resolved path", resolved),
        ] {
            let log = quiet.clone();
            must_wait_for_the_turn(what, &root, move |entered| {
                with_connection(&spelling, &log, |_| {
                    entered.send(()).unwrap();
                    Ok(())
                })
                .unwrap();
            });
        }
    }

    #[test]
    fn a_library_whose_close_is_waiting_does_not_make_another_library_wait() {
        let quiet = quiet();
        let (_dir, first) = library("first");
        let (_other_dir, second) = library("second");
        for root in [&first, &second] {
            std::fs::create_dir_all(root).unwrap();
            with_connection(root, &quiet, |_| Ok(())).unwrap();
        }
        let lock = closing_lock(&arbor_dir(&first));
        let held = lock.lock().unwrap();
        // A call on the first library ends, and its connection waits for the turn the test holds.
        let (entered_tx, entered) = mpsc::channel();
        let (log, root) = (quiet.clone(), first.clone());
        let waiting = std::thread::spawn(move || {
            with_connection(&root, &log, |_| {
                entered_tx.send(()).unwrap();
                Ok(())
            })
            .unwrap();
        });
        entered.recv_timeout(Duration::from_secs(20)).unwrap();
        std::thread::sleep(STILL_WAITING);
        assert!(!waiting.is_finished(), "the first library did not wait");

        // A call on the second library opens, runs and closes meanwhile.
        let (ended_tx, ended) = mpsc::channel();
        std::thread::spawn(move || {
            with_connection(&second, &quiet, |_| Ok(())).unwrap();
            let _ = ended_tx.send(());
        });
        let other_ended = ended.recv_timeout(Duration::from_secs(20));
        drop(held);
        waiting.join().unwrap();
        other_ended.expect("a call waited for another library's close");
    }

    #[test]
    fn a_panic_that_poisoned_a_lock_does_not_block_or_fail_later_closes() {
        let quiet = quiet();
        let (_dir, root) = library("poisoned");
        std::fs::create_dir_all(&root).unwrap();
        with_connection(&root, &quiet, |_| Ok(())).unwrap();
        let library_lock = closing_lock(&arbor_dir(&root));
        let held = library_lock.clone();
        let panicked = std::thread::spawn(move || {
            let _held = held.lock().unwrap();
            panic!("a panic that takes the library's lock with it");
        })
        .join();
        assert!(panicked.is_err() && library_lock.is_poisoned());
        let panicked = std::thread::spawn(|| {
            let _held = CLOSING_LOCKS.lock().unwrap();
            panic!("a panic that takes the table of locks with it");
        })
        .join();
        assert!(panicked.is_err() && CLOSING_LOCKS.is_poisoned());

        // Both locks are poisoned now, and calls on the library, from here and from another
        // thread, still end, save their rows and leave no side file.
        let write = |id: &'static str| {
            with_connection(&root, &quiet, |conn| {
                conn.execute(
                    "INSERT INTO jobs (id, knowledge_root, status, trigger_kind, started_at)
                     VALUES (?1, '/k', 'queued', 'manual', '1')",
                    [id],
                )
                .map(|_| ())
                .map_err(io_error)
            })
        };
        let (here, there) = std::thread::scope(|scope| {
            let there = scope.spawn(|| write("there")).join().unwrap();
            (write("here"), there)
        });
        CLOSING_LOCKS.clear_poison();
        here.unwrap();
        there.unwrap();
        let db = db_path(&root);
        for suffix in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{suffix}", db.display()));
            assert!(!side.exists(), "{} was left behind", side.display());
        }
        let rows: i64 = Connection::open(&db)
            .unwrap()
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn open_sets_the_busy_timeout_itself() {
        let (_dir, root) = library("busy");
        std::fs::create_dir_all(&root).unwrap();
        let conn = open(&root).unwrap();
        let ms: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ms, 5000);
        assert_eq!(BUSY_TIMEOUT, Duration::from_secs(5));
    }
}
