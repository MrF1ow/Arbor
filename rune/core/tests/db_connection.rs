//! A library's database is opened for one call and closed when it ends: every call's connection
//! is in WAL with a 5 s busy timeout, none of them lasts, and nothing is left open for a sync tool
//! or another process to trip on. Calls that end at the same moment leave no `-wal` or `-shm`
//! file, and a call made inside a call, or after a call that panicked, works.
//!
//! A connection's identity is shown by a temporary table it makes: temporary tables belong to one
//! connection, so a call that finds the marker of an earlier call would have its connection.
//! Every wait is bounded by [`LIMIT`] or by a deadline on the process waited for.

mod common;

use std::fs;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use arbor_core::db::{db_path, remove_stale_vector_index, with_connection, BUSY_TIMEOUT};
use arbor_core::process::{run, Command, RunOptions};
use arbor_core::search::search_documents;
use arbor_core::{ApiError, ErrorKind};
use common::fds::{identities_of, open_descriptors_of, still_open};
use common::second_process::Other;
use common::standin::{python, Fifo};
use common::{capture_log, library_in, spelled, Scratch};
use rusqlite::Connection;

const LIMIT: Duration = Duration::from_secs(20);

fn call<T>(root: &Path, f: impl FnOnce(&Connection) -> Result<T, ApiError>) -> Result<T, ApiError> {
    with_connection(root, &capture_log().0, f)
}

fn io(error: rusqlite::Error) -> ApiError {
    ApiError::io(error.to_string())
}

/// Makes the connection's marker, or says whether it was already there.
fn mark(conn: &Connection) -> bool {
    let exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_temp_master WHERE name = 'marker'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if exists == 0 {
        conn.execute_batch("CREATE TEMP TABLE marker (x)").unwrap();
    }
    exists != 0
}

fn insert(conn: &Connection, id: &str) -> Result<(), ApiError> {
    conn.execute(
        "INSERT INTO jobs (id, knowledge_root, status, trigger_kind, started_at)
         VALUES (?1, 'k', 'queued', 'manual', '1')",
        [id],
    )
    .map(|_| ())
    .map_err(io)
}

fn add_job(root: &Path, id: &str) {
    call(root, |c| insert(c, id)).unwrap();
}

fn jobs(root: &Path) -> Vec<String> {
    call(root, |c| {
        let mut stmt = c.prepare("SELECT id FROM jobs ORDER BY id").map_err(io)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(io)?;
        rows.collect::<Result<Vec<String>, _>>().map_err(io)
    })
    .unwrap()
}

fn pragma(root: &Path, name: &str) -> String {
    call(root, |c| {
        c.query_row(&format!("PRAGMA {name}"), [], |r| {
            r.get::<_, rusqlite::types::Value>(0)
        })
        .map(|v| match v {
            rusqlite::types::Value::Integer(i) => i.to_string(),
            rusqlite::types::Value::Text(t) => t,
            other => format!("{other:?}"),
        })
        .map_err(io)
    })
    .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// How many descriptors of this process are open on the library's database files.
fn open_on(root: &Path) -> usize {
    open_descriptors_of(&db_path(root))
}

#[test]
fn every_calls_connection_is_in_wal_with_a_five_second_busy_timeout_on_every_thread() {
    let scratch = Scratch::new();
    let a = library_in(&scratch, "a");
    let b = library_in(&scratch, "b");
    assert_eq!(BUSY_TIMEOUT, Duration::from_secs(5));
    let seen = |root: &Path| (pragma(root, "journal_mode"), pragma(root, "busy_timeout"));
    let expected = ("wal".to_string(), "5000".to_string());

    // The first call of a library and a second one, and another library.
    for root in [&a, &a, &b] {
        assert_eq!(seen(root), expected);
    }

    // Four threads that are all alive at once, each with two calls on each library.
    let barrier = Arc::new(Barrier::new(4));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let (barrier, a, b) = (barrier.clone(), a.clone(), b.clone());
            std::thread::spawn(move || {
                barrier.wait();
                [&a, &a, &b, &b]
                    .map(|root| (pragma(root, "journal_mode"), pragma(root, "busy_timeout")))
            })
        })
        .collect();
    for thread in threads {
        for found in thread.join().unwrap() {
            assert_eq!(found, expected);
        }
    }
}

/// The tables and indexes of a new library's database, as the released app and the Python indexer
/// make them: all three work on the same file, and `IF NOT EXISTS` hides a difference between them.
#[test]
fn a_new_library_has_the_tables_and_indexes_the_other_programs_expect() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "schema");
    let mut found: Vec<String> = call(&root, |c| {
        let mut stmt = c
            .prepare(
                "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL
                 AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'search_index_%'",
            )
            .map_err(io)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(io)?;
        rows.collect::<Result<_, _>>().map_err(io)
    })
    .unwrap();
    for sql in &mut found {
        *sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    found.sort();
    assert_eq!(
        found,
        [
            "CREATE INDEX idx_job_events_job_id ON job_events(job_id)",
            "CREATE INDEX idx_jobs_started_at ON jobs(started_at DESC)",
            "CREATE TABLE job_events ( id INTEGER PRIMARY KEY AUTOINCREMENT, \
             job_id TEXT NOT NULL REFERENCES jobs(id), line TEXT NOT NULL, created_at TEXT NOT NULL )",
            "CREATE TABLE jobs ( id TEXT PRIMARY KEY NOT NULL, knowledge_root TEXT NOT NULL, \
             status TEXT NOT NULL, trigger_kind TEXT NOT NULL, model_id TEXT, plan_json TEXT, \
             started_at TEXT NOT NULL, finished_at TEXT, error_summary TEXT, exit_code INTEGER )",
            "CREATE VIRTUAL TABLE search_index USING fts5( course, path, kind, title, body, \
             page_range, source_path, tokenize='porter unicode61' )",
        ]
    );
}

/// A file that something else took out of WAL (a sync tool that puts an old copy back) is in WAL
/// again on the next call: each call sets the mode, not only the first one on a library.
#[test]
fn a_call_puts_a_library_back_in_wal_after_something_else_took_it_out() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "taken-out-of-wal");
    for round in 0..2 {
        assert_eq!(pragma(&root, "journal_mode"), "wal", "round {round}");
        let other = Connection::open(db_path(&root)).unwrap();
        let mode: String = other
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        drop(other);
    }
    assert_eq!(pragma(&root, "journal_mode"), "wal");
}

/// Says whether a process of its own could lock the range of the database file that every open
/// connection holds a shared lock on: `held` when one does.
const ASKS_FOR_THE_LOCK: &str = r#"
import fcntl, sys
with open(sys.argv[1], "r+b") as file:
    try:
        fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB, 510, 0x40000002)
        print("free")
    except OSError:
        print("held")
"#;

/// SQLite's locks belong to the process: closing any other descriptor of the file, such as one of
/// `std::fs`, lets go of the locks of every connection it has open. Another process then takes
/// itself for the only one while a call is running.
#[test]
fn nothing_a_call_does_lets_go_of_the_lock_another_call_holds_on_the_file() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "keeps-its-lock");
    let script = python(
        &scratch.dir.path().join("bin"),
        "asks.py",
        ASKS_FOR_THE_LOCK,
    );
    let lock = || {
        let asked = Command::new(&script).arg(db_path(&root));
        let done = run(asked, RunOptions::new().deadline(LIMIT)).unwrap();
        text(&done.stdout).trim().to_string()
    };
    call(&root, |held| {
        insert(held, "before")?;
        assert_eq!(lock(), "held", "one call open");
        // While a second call is open: when it closes, SQLite takes a lost lock again.
        call(&root, |inner| {
            insert(inner, "during")?;
            assert_eq!(lock(), "held", "a second call open");
            Ok(())
        })?;
        assert_eq!(lock(), "held", "the second call closed");
        search_documents(&root, &capture_log().0, "x", 5)?;
        remove_stale_vector_index(&root, &capture_log().0);
        assert_eq!(lock(), "held", "after a search and the clean-up");
        insert(held, "after")
    })
    .unwrap();
    assert_eq!(lock(), "free", "no call is open");
    assert_everything_is_in_the_database_file(&scratch, &root, 3, "after the call");
}

#[test]
fn a_calls_connection_is_new_so_what_one_call_did_to_it_is_not_there_in_the_next() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "fresh");
    let first = call(&root, |c| {
        let was_there = mark(c);
        c.execute_batch("PRAGMA busy_timeout = 1").map_err(io)?;
        let now: i64 = c
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .map_err(io)?;
        Ok((was_there, now))
    })
    .unwrap();
    assert_eq!(first, (false, 1));
    for _ in 0..2 {
        let (was_there, timeout) = call(&root, |c| {
            let was_there = mark(c);
            let timeout: i64 = c
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .map_err(io)?;
            Ok((was_there, timeout))
        })
        .unwrap();
        assert!(!was_there, "a temporary table of an earlier call is there");
        assert_eq!(timeout, 5000, "a changed busy timeout lasted");
    }
}

#[test]
fn no_descriptor_is_open_on_the_database_or_its_side_files_once_calls_have_ended() {
    within_limit(
        "the calls",
        no_descriptor_is_open_on_the_database_or_its_side_files_once_calls_have_ended_in_time,
    );
}

fn no_descriptor_is_open_on_the_database_or_its_side_files_once_calls_have_ended_in_time() {
    let scratch = Scratch::new();
    let a = library_in(&scratch, "a");
    let b = library_in(&scratch, "b");

    // A normal call. The check can fail: the files are open while a call runs.
    assert!(call(&a, |_| Ok(open_on(&a))).unwrap() > 0);
    assert_eq!(open_on(&a), 0, "after a normal call");

    // A call that fails.
    let err = call(&a, |_| -> Result<(), ApiError> {
        Err(ApiError::io("stopped half way"))
    })
    .unwrap_err();
    assert_eq!(err.message, "stopped half way");
    assert_eq!(open_on(&a), 0, "after an error");

    // A call that panics.
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = call(&a, |_| -> Result<(), ApiError> {
            panic!("a bug in the call")
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(open_on(&a), 0, "after a panic");

    // A call that leaves a write transaction open: rolled back, and nobody is locked out.
    call(&a, |c| {
        c.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
        insert(c, "never-committed")
    })
    .unwrap();
    assert_eq!(open_on(&a), 0, "after a transaction left open");
    assert_eq!(
        jobs(&a),
        Vec::<String>::new(),
        "the open transaction was kept"
    );
    add_job(&a, "after-the-open-transaction");

    // A call inside a call, for the same library and for another one.
    call(&a, |_| {
        call(&a, |_| Ok(()))?;
        call(&b, |_| Ok(()))
    })
    .unwrap();
    assert_eq!(
        open_on(&a),
        0,
        "after a call inside a call, the same library"
    );
    assert_eq!(
        open_on(&b),
        0,
        "after a call inside a call, the other library"
    );

    // Threads that are still alive when the check is made.
    let (done_tx, done) = mpsc::channel::<()>();
    let mut release = Vec::new();
    let threads: Vec<_> = (0..4)
        .map(|n| {
            let (a, done_tx) = (a.clone(), done_tx.clone());
            let (tx, rx) = mpsc::channel::<()>();
            release.push(tx);
            std::thread::spawn(move || {
                add_job(&a, &format!("thread-{n}"));
                done_tx.send(()).unwrap();
                rx.recv_timeout(LIMIT).unwrap();
            })
        })
        .collect();
    for _ in 0..4 {
        done.recv_timeout(LIMIT)
            .expect("a thread finished its call");
    }
    assert_eq!(
        open_on(&a),
        0,
        "with the threads that made calls still alive"
    );
    for tx in release {
        tx.send(()).unwrap();
    }
    for thread in threads {
        thread.join().unwrap();
    }

    // The library is removed from Settings, its folder still there: nothing of it is open, and
    // nothing in core holds it, so another call for another library changes nothing for it.
    add_job(&b, "b-1");
    assert_eq!(
        open_on(&a),
        0,
        "after the library was removed, its folder there"
    );
    assert_eq!(open_on(&b), 0);

    // The library's folder is deleted in the middle of a call: the connection was open on files
    // that no longer have a name, and is closed all the same when the call ends.
    let files = call(&a, |_| {
        let files = identities_of(&db_path(&a));
        assert!(!files.is_empty(), "the check sees the open files");
        fs::remove_dir_all(&a).unwrap();
        assert_eq!(
            still_open(&files),
            files.len(),
            "still open inside the call"
        );
        Ok(files)
    })
    .unwrap();
    assert_eq!(
        still_open(&files),
        0,
        "after the folder was deleted under a call"
    );
    let err = call(&a, |_| Ok(())).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert_eq!(
        open_on(&a),
        0,
        "after the library was removed, its folder gone"
    );
    assert!(!a.exists(), "the folder came back");
}

#[test]
fn the_log_and_shm_files_exist_during_a_call_that_writes_and_are_gone_once_calls_have_ended() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "side-files");
    let db = db_path(&root);
    let (wal, shm) = (spelled(&db, "-wal"), spelled(&db, "-shm"));

    call(&root, |c| {
        insert(c, "written")?;
        assert!(
            wal.exists() && shm.exists(),
            "the files of a call that writes"
        );
        Ok(())
    })
    .unwrap();
    assert!(
        !wal.exists() && !shm.exists(),
        "a side file is left for a sync tool to delete"
    );
    // The rows are in the database file itself: a copy of it alone has them.
    let copy = scratch.dir.path().join("copy.db");
    fs::copy(&db, &copy).unwrap();
    let rows: i64 = Connection::open(&copy)
        .unwrap()
        .query_row("SELECT count(*) FROM jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

/// A second process that has the library's database open (a read, then no transaction) until it
/// is told to go on, then prints the jobs it sees.
const HOLDS_THE_FILE_OPEN: &str = r#"
import os, sqlite3, sys
db, ready, go = sys.argv[1:4]
conn = sqlite3.connect(db, isolation_level=None)
conn.execute("SELECT count(*) FROM jobs").fetchall()
fd = os.open(ready, os.O_WRONLY)
os.write(fd, b"x")
os.close(fd)
open(go, "rb").read(1)
print(",".join(r[0] for r in conn.execute("SELECT id FROM jobs ORDER BY id")))
conn.close()
"#;

#[test]
fn while_another_process_holds_the_file_the_side_files_may_stay_and_none_of_our_descriptors_do() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "held-elsewhere");
    let db = db_path(&root);
    add_job(&root, "before");
    let script = python(
        &scratch.dir.path().join("bin"),
        "holder.py",
        HOLDS_THE_FILE_OPEN,
    );
    let ready = Fifo::new(scratch.dir.path(), "ready");
    let go = Fifo::new(scratch.dir.path(), "go");
    let holder = {
        let (db, ready, go) = (
            db.clone(),
            ready.path().to_path_buf(),
            go.path().to_path_buf(),
        );
        std::thread::spawn(move || {
            run(
                Command::new(&script).arg(&db).arg(&ready).arg(&go),
                RunOptions::new().deadline(Duration::from_secs(60)),
            )
        })
    };
    ready.wait(LIMIT);

    add_job(&root, "during");
    assert_eq!(
        open_on(&root),
        0,
        "a descriptor of ours is open after the call"
    );
    assert!(
        spelled(&db, "-shm").exists(),
        "the other process still uses the file, so its side files stay"
    );

    go.signal(LIMIT);
    let finished = holder.join().unwrap().expect("the second process runs");
    assert_eq!(
        text(&finished.stdout).trim(),
        "before,during",
        "{}",
        text(&finished.stderr)
    );
    assert!(
        !spelled(&db, "-shm").exists(),
        "the last connection to close takes the side files with it"
    );
    assert_eq!(open_on(&root), 0);
}

#[test]
fn a_library_whose_files_changed_between_calls_is_met_as_it_is_now() {
    // Each case starts with a library holding the job "old", changes the file system after the
    // call that wrote it, and says which jobs the next call sees (`None`: the library is not
    // found).
    type Change = fn(&Path, &Scratch);
    let cases: Vec<(&str, Change, Option<Vec<&str>>)> = vec![
        (
            "the folder deleted",
            |root, _| fs::remove_dir_all(root).unwrap(),
            None,
        ),
        (
            "the folder deleted and made again",
            |root, _| {
                fs::remove_dir_all(root).unwrap();
                fs::create_dir(root).unwrap();
            },
            Some(vec![]),
        ),
        (
            "arbor.db deleted",
            |root, _| {
                for name in ["arbor.db", "arbor.db-wal", "arbor.db-shm"] {
                    let _ = fs::remove_file(root.join(".arbor").join(name));
                }
            },
            Some(vec![]),
        ),
        (
            "arbor.db replaced by another one by a rename",
            |root, scratch| {
                let other = library_in(scratch, "replacement");
                add_job(&other, "other");
                fs::rename(db_path(&other), db_path(root)).unwrap();
            },
            Some(vec!["other"]),
        ),
        (
            "the folder renamed away and another put in its place",
            |root, scratch| {
                let away = scratch.dir.path().join("libraries").join("moved-away");
                fs::rename(root, &away).unwrap();
                fs::create_dir(root).unwrap();
            },
            Some(vec![]),
        ),
        (
            ".arbor deleted",
            |root, _| fs::remove_dir_all(root.join(".arbor")).unwrap(),
            Some(vec![]),
        ),
    ];
    for (name, change, expected) in cases {
        let scratch = Scratch::new();
        let root = library_in(&scratch, "changed");
        add_job(&root, "old");
        assert_eq!(jobs(&root), ["old"], "{name}");

        change(&root, &scratch);

        match expected {
            None => {
                let err = call(&root, |_| Ok(())).unwrap_err();
                assert_eq!(err.kind, ErrorKind::NotFound, "{name}");
                assert_eq!(
                    err.message,
                    format!("Library folder not found: {}", root.display()),
                    "{name}"
                );
                assert!(!root.exists(), "{name}: the folder must not come back");
            }
            Some(expected) => assert_eq!(jobs(&root), expected, "{name}"),
        }
        assert_eq!(open_on(&root), 0, "{name}");
    }
}

#[test]
fn a_new_library_opened_by_many_threads_at_the_same_moment_works_every_time() {
    const THREADS: usize = 6;
    for round in 0..25 {
        let scratch = Scratch::new();
        let root = library_in(&scratch, &format!("race-{round}"));
        let barrier = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|n| {
                let (barrier, root) = (barrier.clone(), root.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    call(&root, |c| insert(c, &format!("t{n}")))
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .unwrap()
                .unwrap_or_else(|e| panic!("round {round}: {e}"));
        }
        assert_eq!(jobs(&root).len(), THREADS, "round {round}");
    }
}

/// A Python 3 stand-in that makes the library's schema the way the indexer does, when told to.
const OTHER_PROCESS_OPENS: &str = r#"
import sqlite3, sys
root = sys.argv[1]
go = open(sys.argv[2], "rb")
go.read(1)
conn = sqlite3.connect(root + "/.arbor/arbor.db", timeout=5)
conn.execute("PRAGMA journal_mode=WAL")
conn.executescript("""
CREATE TABLE IF NOT EXISTS jobs (id TEXT PRIMARY KEY NOT NULL, knowledge_root TEXT NOT NULL,
  status TEXT NOT NULL, trigger_kind TEXT NOT NULL, model_id TEXT, plan_json TEXT,
  started_at TEXT NOT NULL, finished_at TEXT, error_summary TEXT, exit_code INTEGER);
CREATE TABLE IF NOT EXISTS job_events (id INTEGER PRIMARY KEY AUTOINCREMENT,
  job_id TEXT NOT NULL REFERENCES jobs(id), line TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_job_events_job_id ON job_events(job_id);
CREATE INDEX IF NOT EXISTS idx_jobs_started_at ON jobs(started_at DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(course, path, kind, title, body,
  page_range, source_path, tokenize='porter unicode61');
""")
conn.close()
print("done")
"#;

#[test]
fn a_new_library_opened_by_this_app_and_another_process_at_the_same_moment_works_every_time() {
    let scratch = Scratch::new();
    let script = python(
        &scratch.dir.path().join("bin"),
        "other.py",
        OTHER_PROCESS_OPENS,
    );
    for round in 0..8 {
        let root = library_in(&scratch, &format!("two-processes-{round}"));
        fs::create_dir(root.join(".arbor")).unwrap();
        let fifo = Fifo::new(scratch.dir.path(), &format!("go-{round}"));
        let child = {
            let (script, root, fifo) = (script.clone(), root.clone(), fifo.path().to_path_buf());
            std::thread::spawn(move || {
                run(
                    Command::new(&script).arg(&root).arg(&fifo),
                    RunOptions::new().deadline(Duration::from_secs(30)),
                )
            })
        };
        let ours = {
            let root = root.clone();
            std::thread::spawn(move || call(&root, |_| Ok(())))
        };
        fifo.signal(LIMIT);
        ours.join()
            .unwrap()
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        let finished = child.join().unwrap().expect("the stand-in runs");
        assert_eq!(
            text(&finished.stdout).trim(),
            "done",
            "round {round}: {}",
            text(&finished.stderr)
        );
    }
}

/// A stand-in that takes the write lock of a new library and keeps it for a second, which is its
/// own timing and not a wait of the test's. It writes to `locked` when it holds the lock and to
/// `committing` just before it commits.
const OTHER_PROCESS_HOLDS_THE_WRITE_LOCK: &str = r#"
import os, sqlite3, sys, time
root, locked, committing = sys.argv[1:4]
conn = sqlite3.connect(root + "/.arbor/arbor.db", isolation_level=None)
conn.execute("PRAGMA journal_mode=WAL")
conn.execute("BEGIN IMMEDIATE")
fd = os.open(locked, os.O_WRONLY)
os.write(fd, b"x")
os.close(fd)
time.sleep(1.0)
open(committing, "w").close()
conn.execute("COMMIT")
conn.close()
print("released")
"#;

#[test]
fn opening_a_new_library_waits_for_a_write_lock_another_process_holds() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "locked-by-another");
    fs::create_dir(root.join(".arbor")).unwrap();
    let script = python(
        &scratch.dir.path().join("bin"),
        "holder.py",
        OTHER_PROCESS_HOLDS_THE_WRITE_LOCK,
    );
    let locked = Fifo::new(scratch.dir.path(), "locked");
    let committing = scratch.dir.path().join("committing");
    let holder = {
        let (root, locked, committing) = (
            root.clone(),
            locked.path().to_path_buf(),
            committing.clone(),
        );
        std::thread::spawn(move || {
            run(
                Command::new(&script)
                    .arg(&root)
                    .arg(&locked)
                    .arg(&committing),
                RunOptions::new().deadline(Duration::from_secs(60)),
            )
        })
    };
    locked.wait(LIMIT);

    // The schema needs the write lock, which the other process holds for a second: opening waits
    // for it, where a connection with no wait fails at once with "database is locked".
    let opened = call(&root, |_| Ok(()));
    let other_was_committing = committing.exists();
    opened.expect("opening failed instead of waiting for the lock");
    assert!(
        other_was_committing,
        "the open finished while the other process still held the write lock"
    );
    let finished = holder.join().unwrap().expect("the stand-in runs");
    assert_eq!(
        text(&finished.stdout).trim(),
        "released",
        "{}",
        text(&finished.stderr)
    );
}

#[test]
fn a_file_that_is_not_a_database_is_an_io_error_with_sqlites_text_and_nothing_stays_open() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "corrupt");
    fs::create_dir(root.join(".arbor")).unwrap();
    fs::write(db_path(&root), "this is not a database, it is only a long enough line of text to look like one at a glance....").unwrap();
    let err = call(&root, |_| Ok(())).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Io);
    assert_eq!(err.message, "file is not a database");
    assert_eq!(open_on(&root), 0);
}

#[test]
fn a_loop_that_writes_many_rows_on_one_connection_saves_every_row() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "loop");
    let other = Other::new(&scratch);
    call(&root, |c| {
        // Each row on its own, and then a batch in one transaction, on the same connection.
        for n in 0..200 {
            insert(c, &format!("row-{n:03}"))?;
        }
        c.execute_batch("BEGIN").map_err(io)?;
        for n in 200..400 {
            insert(c, &format!("row-{n:03}"))?;
        }
        c.execute_batch("COMMIT").map_err(io)
    })
    .unwrap();
    assert_eq!(open_on(&root), 0);
    let expected: Vec<String> = (0..400).map(|n| format!("row-{n:03}")).collect();
    assert_eq!(jobs(&root), expected);
    // What a second process reads from the file is the same.
    assert_eq!(
        other.ids(&db_path(&root)).into_iter().collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn a_call_that_is_passed_its_callers_connection_inside_a_transaction_saves_everything() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "passed-down");
    let other = Other::new(&scratch);
    fn nested(conn: &Connection, id: &str) -> Result<(), ApiError> {
        insert(conn, &format!("{id}-first"))?;
        insert(conn, &format!("{id}-second"))
    }
    call(&root, |c| {
        c.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
        nested(c, "a")?;
        nested(c, "b")?;
        c.execute_batch("COMMIT").map_err(io)
    })
    .unwrap();
    assert_eq!(open_on(&root), 0);
    let expected = ["a-first", "a-second", "b-first", "b-second"];
    assert_eq!(jobs(&root), expected);
    assert_eq!(
        other.ids(&db_path(&root)).into_iter().collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn a_second_connection_inside_a_write_transaction_waits_out_the_busy_timeout_and_fails_as_locked() {
    within_limit(
        "the call inside a call",
        a_second_connection_inside_a_write_transaction_waits_out_the_busy_timeout_and_fails_as_locked_in_time,
    );
}

fn a_second_connection_inside_a_write_transaction_waits_out_the_busy_timeout_and_fails_as_locked_in_time(
) {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "waits");
    let (opened, read, write, waited, err) = call(&root, |outer| {
        outer.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
        // The second connection: its open, its read and its write are timed one by one.
        let mut steps = None;
        let started = Instant::now();
        let err = call(&root, |inner| {
            let opened = started.elapsed();
            let rows: i64 = inner
                .query_row("SELECT count(*) FROM jobs", [], |r| r.get(0))
                .map_err(io)?;
            let read = (started.elapsed(), rows);
            let write_started = Instant::now();
            let result = insert(inner, "inner");
            steps = Some((opened, read, write_started.elapsed()));
            result
        })
        .unwrap_err();
        let (opened, read, write) = steps.unwrap_or_else(|| {
            panic!(
                "the open of the second connection failed after {:?}: {err}",
                started.elapsed()
            )
        });
        Ok((opened, read, write, started.elapsed(), err))
    })
    .unwrap();
    assert!(
        opened < Duration::from_secs(1),
        "the open waited {opened:?}"
    );
    assert!(
        read.0 < Duration::from_secs(1) && read.1 == 0,
        "the read waited {:?} and saw {} rows",
        read.0,
        read.1
    );
    assert_eq!(err.kind, ErrorKind::Io);
    assert_eq!(err.message, "database is locked");
    assert!(
        write >= BUSY_TIMEOUT - Duration::from_millis(500) && write < LIMIT,
        "the write waited {write:?}"
    );
    assert!(waited < LIMIT, "the whole call took {waited:?}");
    assert_eq!(open_on(&root), 0);
    assert_eq!(jobs(&root), Vec::<String>::new());
}

/// Runs `f` on a thread of its own and fails, instead of hanging, when it has not ended within
/// [`LIMIT`]: a lock nobody lets go of, or a thread waiting at a barrier that never fills.
fn within_limit<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (done_tx, done) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done_tx.send(catch_unwind(AssertUnwindSafe(f)));
    });
    match done.recv_timeout(LIMIT) {
        Ok(Ok(value)) => value,
        Ok(Err(panic)) => resume_unwind(panic),
        Err(_) => panic!("{what} did not end within {LIMIT:?}"),
    }
}

/// Fails unless no `-wal` or `-shm` file is left beside the library's database and a copy of the
/// database file alone holds `rows` jobs. It makes no call on the library first: a call that
/// closes alone would tidy up what was left.
fn assert_everything_is_in_the_database_file(
    scratch: &Scratch,
    root: &Path,
    rows: usize,
    when: &str,
) {
    let db = db_path(root);
    let left: Vec<_> = ["-wal", "-shm"]
        .into_iter()
        .filter(|suffix| spelled(&db, suffix).exists())
        .collect();
    assert!(left.is_empty(), "{when}: side files left: {left:?}");
    assert_eq!(open_on(root), 0, "{when}: a descriptor of ours is open");
    let copy = scratch.dir.path().join("copy-of-the-database-file.db");
    fs::copy(&db, &copy).unwrap();
    let found: i64 = Connection::open(&copy)
        .unwrap()
        .query_row("SELECT count(*) FROM jobs", [], |r| r.get(0))
        .unwrap();
    fs::remove_file(&copy).unwrap();
    assert_eq!(
        found, rows as i64,
        "{when}: rows in the database file alone"
    );
}

/// How the calls of [`calls_ending_together`] end after their row is saved.
#[derive(Clone, Copy, Debug)]
enum End {
    Returns,
    Fails,
    Panics,
    /// Without an error, but with a transaction still open: closing the connection rolls it back.
    LeavesATransactionOpen,
}

/// How the threads of [`calls_ending_together`] reach the library.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// By its path.
    Plain,
    /// In turn by its path and by three links to it: four spellings that a comparison of the
    /// paths as written takes for four libraries.
    Spellings,
    /// Every second thread from inside a call of its own on another library.
    InsideACall,
}

const TOGETHER_THREADS: usize = 8;
const TOGETHER_ROUNDS: usize = 40;

/// In each of [`TOGETHER_ROUNDS`] rounds, on a new library, [`TOGETHER_THREADS`] threads each save
/// a row and then end their calls at the same moment: every connection is still open when the
/// last thread reaches the barrier inside the calls, and all of them close at once. The threads
/// reach the library as `reach` says. Once every call has ended, no side file is left and the rows
/// are in the database file alone.
fn calls_ending_together(end: End, reach: Way) {
    within_limit("the calls", move || {
        let scratch = Scratch::new();
        let log = capture_log().0;
        for round in 0..TOGETHER_ROUNDS {
            let root = library_in(&scratch, &format!("together-{round}"));
            call(&root, |_| Ok(())).unwrap();
            let mut ways = vec![root.clone()];
            if reach == Way::Spellings {
                for k in 0..3 {
                    let link = root.with_file_name(format!("together-{round}-link-{k}"));
                    std::os::unix::fs::symlink(&root, &link).unwrap();
                    ways.push(link);
                }
            }
            let outside = library_in(&scratch, &format!("outside-{round}"));
            let barrier = Arc::new(Barrier::new(TOGETHER_THREADS));
            let threads: Vec<_> = (0..TOGETHER_THREADS)
                .map(|n| {
                    let (barrier, log, way) =
                        (barrier.clone(), log.clone(), ways[n % ways.len()].clone());
                    let outside =
                        (reach == Way::InsideACall && n % 2 == 1).then(|| outside.clone());
                    std::thread::spawn(move || {
                        let id = format!("round-{round}-thread-{n}");
                        let one_call = || {
                            with_connection(&way, &log, |c| {
                                insert(c, &id)?;
                                if let End::LeavesATransactionOpen = end {
                                    // A read, since only one of them could write.
                                    c.execute_batch("BEGIN; SELECT count(*) FROM jobs;")
                                        .map_err(io)?;
                                    assert!(!c.is_autocommit());
                                }
                                barrier.wait();
                                match end {
                                    End::Returns | End::LeavesATransactionOpen => Ok(()),
                                    End::Fails => Err(ApiError::io("stopped after the barrier")),
                                    End::Panics => panic!("a bug after the barrier"),
                                }
                            })
                        };
                        let ended = catch_unwind(AssertUnwindSafe(|| match &outside {
                            Some(outside) => with_connection(outside, &log, |_| one_call()),
                            None => one_call(),
                        }));
                        match (end, ended) {
                            (End::Returns | End::LeavesATransactionOpen, Ok(Ok(())))
                            | (End::Panics, Err(_)) => {}
                            (End::Fails, Ok(Err(e)))
                                if e.message == "stopped after the barrier" => {}
                            (_, other) => panic!("a call that should {end:?} did {other:?}"),
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            assert_everything_is_in_the_database_file(
                &scratch,
                &root,
                TOGETHER_THREADS,
                &format!("round {round}, calls that end by {end:?}"),
            );
        }
    });
}

#[test]
fn calls_that_end_together_leave_no_side_file_and_every_row_is_in_the_database_file() {
    calls_ending_together(End::Returns, Way::Plain);
}

#[test]
fn calls_that_end_together_some_inside_a_call_on_another_library_leave_no_side_file() {
    calls_ending_together(End::Returns, Way::InsideACall);
}

#[test]
fn calls_that_end_together_through_different_spellings_of_one_library_leave_no_side_file() {
    calls_ending_together(End::Returns, Way::Spellings);
}

#[test]
fn calls_that_end_together_by_an_error_leave_no_side_file() {
    calls_ending_together(End::Fails, Way::Plain);
}

#[test]
fn calls_that_end_together_by_a_panic_leave_no_side_file() {
    calls_ending_together(End::Panics, Way::Plain);
}

#[test]
fn calls_that_end_together_with_a_transaction_open_leave_no_side_file() {
    calls_ending_together(End::LeavesATransactionOpen, Way::Plain);
}

#[test]
fn a_call_inside_a_call_on_the_same_library_ends_and_so_do_threads_doing_it_at_once() {
    const THREADS: usize = 8;
    const CALLS: usize = 25;
    within_limit("the calls inside calls", || {
        let scratch = Scratch::new();
        let root = library_in(&scratch, "nested");
        let elsewhere = library_in(&scratch, "nested-elsewhere");

        // Three deep on one library, a write at each level, and a call on another library inside.
        call(&root, |outer| {
            insert(outer, "outer")?;
            call(&root, |middle| {
                insert(middle, "middle")?;
                call(&root, |inner| insert(inner, "inner"))?;
                call(&elsewhere, |_| Ok(()))
            })
        })
        .unwrap();
        assert_everything_is_in_the_database_file(&scratch, &root, 3, "three calls deep");

        // Threads that all do it at once, each two deep.
        let barrier = Arc::new(Barrier::new(THREADS));
        let threads: Vec<_> = (0..THREADS)
            .map(|n| {
                let (barrier, root) = (barrier.clone(), root.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    for k in 0..CALLS {
                        call(&root, |outer| {
                            insert(outer, &format!("thread-{n}-{k}-outer"))?;
                            call(&root, |inner| {
                                insert(inner, &format!("thread-{n}-{k}-inner"))?;
                                call(&root, |_| Ok(()))
                            })
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_everything_is_in_the_database_file(
            &scratch,
            &root,
            3 + THREADS * CALLS * 2,
            "threads doing it at once",
        );
    });
}

#[test]
fn after_a_panic_in_one_call_later_calls_from_every_thread_work_and_leave_nothing_behind() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 10;
    within_limit("the calls after a panic", || {
        let scratch = Scratch::new();
        let root = library_in(&scratch, "after-a-panic");
        let panics = |root: &Path, id: &str| {
            let ended = catch_unwind(AssertUnwindSafe(|| {
                let _ = call(root, |c| -> Result<(), ApiError> {
                    insert(c, id)?;
                    panic!("a bug in the call")
                });
            }));
            assert!(ended.is_err(), "{id} did not panic");
        };

        panics(&root, "before");
        add_job(&root, "same-thread-after");

        let threads: Vec<_> = (0..THREADS)
            .map(|n| {
                let root = root.clone();
                std::thread::spawn(move || {
                    for k in 0..ROUNDS {
                        panics(&root, &format!("thread-{n}-{k}-panics"));
                        add_job(&root, &format!("thread-{n}-{k}-after"));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_everything_is_in_the_database_file(
            &scratch,
            &root,
            2 + THREADS * ROUNDS * 2,
            "after the panics",
        );
    });
}

#[test]
fn a_database_folder_that_cannot_be_looked_into_is_an_io_error_that_says_why() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let root = library_in(&scratch, "locked");
    let (log, _) = capture_log();
    with_connection(&root, &log, |_| Ok(())).unwrap();
    let dir = root.join(".arbor");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let answer = with_connection(&root, &log, |_| Ok(()));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let error = answer.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io, "{error}");
    assert!(
        error.message.starts_with("unable to open database file: ")
            && error.message.contains("Permission denied"),
        "{error}"
    );
    with_connection(&root, &log, |_| Ok(())).unwrap();

    // Nor can a plain file where the folder should be: it leads nowhere else.
    let plain = library_in(&scratch, "plain");
    fs::write(plain.join(".arbor"), "x").unwrap();
    let error = with_connection(&plain, &log, |_| Ok(())).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io, "{error}");
    assert!(error.message.contains("Not a directory"), "{error}");

    // A link into a folder that cannot be looked into is refused as a link: nothing says that it
    // stays in the library.
    let closed = scratch.dir.path().join("closed");
    fs::create_dir_all(closed.join("inner")).unwrap();
    let linked = library_in(&scratch, "linked");
    std::os::unix::fs::symlink(closed.join("inner"), linked.join(".arbor")).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let answer = with_connection(&linked, &log, |_| Ok(()));
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    let error = answer.unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
}

#[test]
fn a_database_that_is_a_link_out_of_the_library_is_refused_before_anything_is_made_opened_or_removed(
) {
    for at in [
        ".arbor",
        ".arbor/arbor.db",
        ".arbor/arbor.db-wal",
        ".arbor/arbor.db-shm",
        ".arbor/arbor.db-journal",
    ] {
        let scratch = Scratch::new();
        let root = library_in(&scratch, "linked");
        let outside = common::link_out(&scratch, &root, at);
        // The retired index sits out there too, for the clean-up to find through a link.
        for name in ["vectors.sqlite", "vectors.sqlite-wal"] {
            fs::write(outside.join(name), "old").unwrap();
        }
        let before = common::tree_of(&outside);
        let (log, lines) = capture_log();

        let error = with_connection(&root, &log, |_| Ok(())).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{at}: {error}");
        assert_eq!(error.message, "Invalid path", "{at}");
        remove_stale_vector_index(&root, &log);

        assert_eq!(
            common::tree_of(&outside),
            before,
            "{at}: something was made, changed or removed outside the library"
        );
        assert!(
            lines
                .lines()
                .iter()
                .any(|line| line.contains("did not remove the retired index")),
            "{at}: the clean-up did not say it stood down: {:?}",
            lines.lines()
        );
    }
}
