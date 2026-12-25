//! Eight threads make calls on three libraries while a second process writes to the same files,
//! and in the pauses between rounds side files are deleted: no row that was reported saved is
//! lost, no deletion finds a file to delete, the databases stay whole, and nothing of ours is open
//! once the calls have ended.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use arbor_core::db::{db_path, with_connection};
use arbor_core::{ApiError, LogWriter};
use common::fds::open_descriptors_of;
use common::second_process::Other;
use common::{capture_log, library_in, spelled, Scratch};
use rusqlite::Connection;

fn io(error: rusqlite::Error) -> ApiError {
    ApiError::io(error.to_string())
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

fn count_jobs(root: &Path, log: &LogWriter) -> Result<(), ApiError> {
    with_connection(root, log, |c| {
        c.query_row("SELECT count(*) FROM jobs", [], |r| r.get::<_, i64>(0))
            .map(|_| ())
            .map_err(io)
    })
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const STORM_THREADS: usize = 8;
const STORM_LIBRARIES: usize = 3;
const STORM_ROUNDS: usize = 8;
/// Far more than a storm takes (a few seconds), and less than a hang.
const STORM_LIMIT: Duration = Duration::from_secs(120);

/// One call of the storm, on one of `roots`: a read, a write, a call inside a call, a panic, a call
/// that leaves a transaction open, a loop of writes on one connection or a pause. Every write that
/// was reported as done is added to `saved`; any error but a lock that stayed taken is added to
/// `unexpected`.
fn storm_call(
    log: &LogWriter,
    roots: &[PathBuf],
    rng: &mut Rng,
    id: &str,
    saved: &Mutex<Vec<BTreeSet<String>>>,
    unexpected: &Mutex<Vec<String>>,
) {
    let lib = rng.below(STORM_LIBRARIES as u64) as usize;
    let root = &roots[lib];
    let judge = |what: &str, result: Result<(), ApiError>| {
        if let Err(e) = result {
            if e.message != "database is locked" {
                unexpected.lock().unwrap().push(format!("{what}: {e}"));
            }
        }
    };
    // One row, on the connection it is given; it counts as saved once it was reported done.
    let row = |conn: &Connection, lib: usize, id: &str| {
        let result = insert(conn, id);
        if result.is_ok() {
            saved.lock().unwrap()[lib].insert(id.to_string());
        }
        result
    };
    let write = |lib: usize, id: &str| with_connection(&roots[lib], log, |c| row(c, lib, id));
    match rng.below(100) {
        0..=39 => judge("read", count_jobs(root, log)),
        40..=69 => judge("write", write(lib, id)),
        70..=79 => {
            let other_lib = rng.below(STORM_LIBRARIES as u64) as usize;
            judge(
                "nested",
                with_connection(root, log, |c| {
                    c.query_row("SELECT count(*) FROM jobs", [], |r| r.get::<_, i64>(0))
                        .map_err(io)?;
                    write(lib, &format!("{id}-in"))?;
                    write(other_lib, &format!("{id}-other"))
                }),
            );
        }
        80..=84 => {
            let panicked = catch_unwind(AssertUnwindSafe(|| {
                let _ = with_connection(root, log, |c| -> Result<(), ApiError> {
                    c.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
                    panic!("a bug in the middle of a transaction");
                });
            }));
            assert!(panicked.is_err());
        }
        85..=89 => {
            let err = with_connection(root, log, |c| -> Result<(), ApiError> {
                c.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
                Err(ApiError::io("left a transaction open"))
            })
            .unwrap_err();
            if err.message != "left a transaction open" && err.message != "database is locked" {
                unexpected.lock().unwrap().push(format!("left: {err}"));
            }
        }
        90..=94 => judge(
            "loop",
            with_connection(root, log, |c| {
                for n in 0..5 {
                    row(c, lib, &format!("{id}-loop-{n}"))?;
                }
                Ok(())
            }),
        ),
        _ => std::thread::sleep(Duration::from_millis(1 + rng.below(3))),
    }
}

/// Eight threads make random calls on three libraries for a few seconds, in rounds. In each round
/// a second process writes to the same files, which is safe at any moment. Between rounds no call
/// is running and the second process has ended its last write, and in that pause: no descriptor of
/// ours is open on a library's files (checked first); the `-shm` file, and for a library about
/// half the time the `-wal` file too, are deleted, before anything else opens the file; then every
/// row that was reported saved is read back, which is the first time the file is opened again.
/// Calls leave no side file behind, so no deletion may find one: the deletions that did are
/// printed, and any fails the test. After the last round each file passes SQLite's own check.
///
/// In each round the second process ends its last write before the threads stop, so the last
/// connections to close are ours. That leaves out one case: the second process closing at the
/// same moment as our last call. Closes take turns in this process only, so that case can leave
/// the side files, and then a deletion finds them. The code under test can't prevent it, and with
/// it this test would fail now and then for no fault of ours.
#[test]
fn a_storm_of_calls_and_a_second_process_loses_no_saved_row_and_leaves_nothing_open() {
    // The storm runs on a thread of its own, so that a broken guard (a lock nobody lets go of, a
    // thread that panicked at a barrier) ends the test as a failure instead of a hang.
    let (done_tx, done) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done_tx.send(catch_unwind(AssertUnwindSafe(storm)));
    });
    match done.recv_timeout(STORM_LIMIT) {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => resume_unwind(panic),
        Err(_) => panic!("the storm did not end within {STORM_LIMIT:?}"),
    }
}

fn storm() {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    println!("storm seed {seed}");
    let scratch = Scratch::new();
    let roots: Vec<PathBuf> = (0..STORM_LIBRARIES)
        .map(|n| library_in(&scratch, &format!("storm-{n}")))
        .collect();
    let other = Arc::new(Other::new(&scratch));
    let log = capture_log().0;
    for root in &roots {
        with_connection(root, &log, |_| Ok(())).unwrap();
    }

    let saved: Arc<Mutex<Vec<BTreeSet<String>>>> =
        Arc::new(Mutex::new(vec![BTreeSet::new(); STORM_LIBRARIES]));
    let unexpected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let second_failed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let second_over = Arc::new(AtomicBool::new(false));
    let round_over = Arc::new(AtomicBool::new(false));
    let all_over = Arc::new(AtomicBool::new(false));
    let starting = Arc::new(Barrier::new(STORM_THREADS + 1));
    let stopping = Arc::new(Barrier::new(STORM_THREADS + 1));
    let workers: Vec<_> = (0..STORM_THREADS as u64)
        .map(|t| {
            let (log, roots, saved, unexpected, calls) = (
                log.clone(),
                roots.clone(),
                saved.clone(),
                unexpected.clone(),
                calls.clone(),
            );
            let (round_over, all_over, starting, stopping) = (
                round_over.clone(),
                all_over.clone(),
                starting.clone(),
                stopping.clone(),
            );
            std::thread::spawn(move || {
                let mut rng = Rng(seed ^ (t + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
                let mut n = 0u64;
                loop {
                    starting.wait();
                    if all_over.load(Ordering::SeqCst) {
                        return;
                    }
                    while !round_over.load(Ordering::SeqCst) {
                        n += 1;
                        calls.fetch_add(1, Ordering::Relaxed);
                        storm_call(
                            &log,
                            &roots,
                            &mut rng,
                            &format!("t{t}-{n}"),
                            &saved,
                            &unexpected,
                        );
                    }
                    // The second process has ended: one more call on each library, so that the
                    // last connections to close are ours, eight at a time.
                    for root in &roots {
                        if let Err(e) = count_jobs(root, &log) {
                            unexpected.lock().unwrap().push(format!("last call: {e}"));
                        }
                    }
                    stopping.wait();
                }
            })
        })
        .collect();

    let mut rng = Rng(seed.rotate_left(17) | 1);
    let (mut rows, mut alongside, mut deleted, mut hit) = (0, 0, 0, 0);
    let mut second_rounds = 0u64;
    let mut problems: Vec<String> = Vec::new();
    let note = |lib: usize, id: &str, told: String, rows: &mut u32| {
        if told == "ok" {
            *rows += 1;
            saved.lock().unwrap()[lib].insert(id.to_string());
        } else if !told.ends_with("database is locked") {
            second_failed.lock().unwrap().push(format!("{id}: {told}"));
        }
    };
    // Every row reported saved, and the ones of `lib` it lacks.
    let missing_rows = |lib: usize, root: &PathBuf| -> Vec<String> {
        let found = other.ids(&db_path(root));
        saved.lock().unwrap()[lib]
            .difference(&found)
            .cloned()
            .collect()
    };
    for round in 0..STORM_ROUNDS {
        second_over.store(false, Ordering::SeqCst);
        round_over.store(false, Ordering::SeqCst);
        starting.wait();
        // The second process writes while the threads run: no file is deleted now.
        let writer = {
            let (other, roots, second_over, calls) = (
                other.clone(),
                roots.clone(),
                second_over.clone(),
                calls.clone(),
            );
            std::thread::spawn(move || {
                let mut told = Vec::new();
                let mut n = 0;
                while !second_over.load(Ordering::SeqCst) {
                    n += 1;
                    let lib = n % STORM_LIBRARIES;
                    let id = format!("py-{round}-{n}");
                    let before = calls.load(Ordering::SeqCst);
                    let answer = other.insert(&db_path(&roots[lib]), &id);
                    let ours_ran = calls.load(Ordering::SeqCst) > before;
                    told.push((lib, id, answer, ours_ran));
                }
                told
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        // First the second process ends its last write, then the threads stop.
        second_over.store(true, Ordering::SeqCst);
        for (lib, id, told, ours_ran) in writer.join().unwrap() {
            alongside += u32::from(told == "ok" && ours_ran);
            note(lib, &id, told, &mut rows);
        }
        round_over.store(true, Ordering::SeqCst);
        stopping.wait();
        second_rounds += 1;

        // No call is running, and nothing has opened a file since the last one ended.
        for (lib, root) in roots.iter().enumerate() {
            let open = open_descriptors_of(&db_path(root));
            if open != 0 {
                problems.push(format!(
                    "round {round}: library {lib} has {open} descriptors of ours open"
                ));
            }
        }
        for (lib, root) in roots.iter().enumerate() {
            let db = db_path(root);
            let mut gone = Vec::new();
            if rng.below(100) < 50 {
                gone.extend(["-shm", "-wal"]);
            } else if rng.below(100) < 60 {
                gone.push("-shm");
            }
            for suffix in gone {
                deleted += 1;
                if fs::remove_file(spelled(&db, suffix)).is_ok() {
                    hit += 1;
                    problems.push(format!(
                        "round {round}: library {lib}: a deletion found {suffix} with no call running"
                    ));
                }
            }
        }
        for (lib, root) in roots.iter().enumerate() {
            let missing = missing_rows(lib, root);
            if !missing.is_empty() {
                problems.push(format!(
                    "round {round}: library {lib} lost rows that were saved: {missing:?}"
                ));
            }
        }
        // The second process writes before any call of ours notices.
        for (lib, root) in roots.iter().enumerate() {
            if rng.below(100) < 60 {
                let id = format!("py-after-{round}-{lib}");
                let told = other.insert(&db_path(root), &id);
                note(lib, &id, told, &mut rows);
            }
        }
    }
    all_over.store(true, Ordering::SeqCst);
    starting.wait();
    for worker in workers {
        worker
            .join()
            .unwrap_or_else(|_| panic!("seed {seed}: a worker panicked"));
    }
    println!(
        "storm seed {seed}: {} calls, {rows} rows of the second process in {second_rounds} rounds",
        calls.load(Ordering::Relaxed),
    );
    println!("rows of the second process saved while our calls were running: {alongside}");
    println!("deletions while no call was running that hit a file: {hit} of {deleted}");
    for (lib, root) in roots.iter().enumerate() {
        let open = open_descriptors_of(&db_path(root));
        if open != 0 {
            problems.push(format!(
                "the end: library {lib} has {open} descriptors of ours open"
            ));
        }
        let missing = missing_rows(lib, root);
        if !missing.is_empty() {
            problems.push(format!(
                "the end: library {lib} lost rows that were saved: {missing:?}"
            ));
        }
        let verdict = other.check(&db_path(root));
        if verdict != "ok" {
            problems.push(format!(
                "the end: library {lib} fails its own check: {verdict}"
            ));
        }
        if saved.lock().unwrap()[lib].is_empty() {
            problems.push(format!("the end: library {lib}: no row was saved"));
        }
    }
    assert!(
        alongside > 0 && deleted > 0,
        "seed {seed}: no row of the second process was saved while our calls were running, or no deletion was tried"
    );
    assert!(
        unexpected.lock().unwrap().is_empty(),
        "seed {seed}: {:?}",
        unexpected.lock().unwrap()
    );
    assert!(
        second_failed.lock().unwrap().is_empty(),
        "seed {seed}: the second process failed: {:?}",
        second_failed.lock().unwrap()
    );
    assert!(problems.is_empty(), "seed {seed}: {problems:#?}");
}
