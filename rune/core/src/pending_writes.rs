//! `rune-pending-writes.json`: the grades and quiz answers that are not saved yet, kept in a file
//! that no failure loses.
//!
//! The file sits next to `settings.json` and holds the whole queue, as the study screens' grade
//! queue sends it:
//!
//! ```json
//! {"version": 1,
//!  "lanes": [{"root", "course", "writes": [{"write_id", "args", "attempts", "first_failed_at"}]}],
//!  "held":  [{"root", "course", "digest", "digest_sha256", "writes": [ … ]}]}
//! ```
//!
//! `write_id` is a UUID, given to the store as text; `args` is the write call's typed arguments as
//! the caller gave them (whatever their fields: a field a later version adds to a write is read
//! back as it was written); times are RFC 3339 in UTC. What the lanes do with the queue (when a
//! write is sent, delayed, held or dropped) is the grade queue's; this module keeps the file true.
//!
//! # Writing
//!
//! Every change is written at once: the new contents go into a file of their own in the same
//! folder, readable by the owner alone from its first byte, are flushed, and are renamed over the
//! old file ([`crate::atomic_file`]), so the file is always the old queue or the new one. Two
//! threads that change the queue at once leave the file with the later state: each change takes a
//! number under the state's lock, and a write of a lower number than the one already on disk is
//! skipped.
//!
//! A write that fails is logged, and the queue in memory is kept. The state stays unsaved, and
//! [`PendingWrites::save`] (the next change calls it too, and so do the quit and the shutdown)
//! writes it again. Once a write works the file holds everything, including what changed while it
//! was failing. A save of a queue the file holds already writes nothing and copies nothing: it
//! looks at the number of the state on disk first.
//!
//! # The quit
//!
//! [`PendingWrites::change`] runs its closure with the queue's lock held, and the file's lock is
//! held for a write, so a quit that must come back at a set time can't wait for either without
//! limit. [`PendingWrites::save_within`] waits for each at most the time it is given, and when a
//! lock is not free in that time it says so in the log and does not save: the file then holds the
//! queue as it was before the change that holds the lock (a change works on a copy), and the
//! write that was being made, if any, is the file's own. The quit's saves all go through it (or
//! through [`PendingWrites::save_by`], which is also over by a set time), and the lines they log
//! are dropped when the log is busy: a save that comes back at a set time does not wait for the
//! log.
//!
//! # Reading
//!
//! A missing file is an empty queue and nothing is renamed. A file that can't be read, isn't JSON,
//! isn't an object with `"version": 1`, or holds a `lanes` or `held` that isn't a list is renamed
//! to `<name>.bad` (replacing an older one), the queue starts empty, and the log says so. If that
//! rename fails the log says so and the store never writes the file in this run, or the owner's
//! queue would be lost to an empty one.
//!
//! One write that doesn't parse is dropped with a log line and the others are kept; a lane with no
//! usable `root` and `course` is dropped with its writes the same way, and so is one whose `writes`
//! is missing or is not a list, and a held group that lacks its `digest` or `digest_sha256`. A
//! write so dropped may still be one that could be sent (its `args` whole, its `attempts` damaged),
//! and the next write of the file would leave it out for good. So when anything was dropped, the
//! file as it was found is **copied** to `<name>.bad` (the owner's alone, replacing an older one,
//! as for an unusable file) before the queue can be written, and the log says where. The file
//! itself stays where it is until the next write. If the copy fails, the log says so and the store
//! never writes the file in this run, as when an unusable file can't be moved. A key the form does
//! not have makes no copy: it is named in the log when it is read, since the next write leaves it
//! out (in the file, a lane, a held group or a write; an `args` is kept whole and never looked
//! into). No log line holds an argument of a write.
//!
//! The path is the caller's. Core builds it from its folders ([`FILE`] in the settings folder);
//! a test builds it in its scratch folder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic_file::Staged;
use crate::guard;
use crate::log::{Level, LogWriter};

/// The file's name, in the settings folder.
pub const FILE: &str = "rune-pending-writes.json";

/// The version this module reads and writes.
pub const VERSION: u64 = 1;

/// The mode the file is made with.
pub const MODE: u32 = 0o600;

/// One write that is not saved yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingWrite {
    /// A UUID, as text.
    pub write_id: String,
    /// The write call's typed arguments, as given.
    pub args: Value,
    /// How many times it has failed.
    pub attempts: u32,
    /// When it first failed; `None` while it has not.
    pub first_failed_at: Option<DateTime<Utc>>,
}

/// The writes of one class, in the order they were made.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Lane {
    pub root: String,
    pub course: String,
    pub writes: Vec<PendingWrite>,
}

/// The writes of one class that wait because the digest they grade changed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Hold {
    pub root: String,
    pub course: String,
    pub digest: String,
    /// The digest file's hash when the hold began.
    pub digest_sha256: String,
    pub writes: Vec<PendingWrite>,
}

/// Everything the file holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Queue {
    pub lanes: Vec<Lane>,
    pub held: Vec<Hold>,
}

impl Queue {
    /// How many writes are queued, held ones included.
    pub fn len(&self) -> usize {
        let lanes: usize = self.lanes.iter().map(|lane| lane.writes.len()).sum();
        let held: usize = self.held.iter().map(|hold| hold.writes.len()).sum();
        lanes + held
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The file's text: the keys in the order the format lists them.
    fn to_bytes(&self) -> Vec<u8> {
        #[derive(Serialize)]
        struct File<'a> {
            version: u64,
            lanes: &'a [Lane],
            held: &'a [Hold],
        }
        let file = File {
            version: VERSION,
            lanes: &self.lanes,
            held: &self.held,
        };
        let mut bytes = serde_json::to_vec_pretty(&file).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }
}

struct State {
    queue: Queue,
    /// The number of the latest change; the file's starting contents are 0.
    changes: u64,
}

/// The store. Clones of the `Arc` share one queue.
pub struct PendingWrites {
    path: PathBuf,
    log: Arc<LogWriter>,
    state: Mutex<State>,
    /// Held for a write of the file, so two writes never run at once.
    disk: Mutex<()>,
    /// The number of the state the file holds. Set under `disk`, after a write has ended.
    saved: AtomicU64,
    /// False once the rename of an unusable file, or the copy of a file that lost entries, failed:
    /// nothing is written until a later start.
    writable: bool,
}

/// Why a file could not be used.
enum Unusable {
    Unreadable(io::Error),
    NotJson { line: usize, column: usize },
    NotAQueue(&'static str),
}

impl Unusable {
    fn describe(&self) -> String {
        match self {
            Unusable::Unreadable(error) => format!("it can't be read ({error})"),
            Unusable::NotJson { line, column } => {
                format!("it is not JSON (line {line}, column {column})")
            }
            Unusable::NotAQueue(why) => (*why).to_string(),
        }
    }
}

impl PendingWrites {
    /// Opens the store at `path`, reading what is there as the module's text says.
    pub fn open(path: PathBuf, log: Arc<LogWriter>) -> Arc<PendingWrites> {
        let (queue, writable) = load(&path, &log);
        Arc::new(PendingWrites {
            path,
            log,
            state: Mutex::new(State { queue, changes: 0 }),
            disk: Mutex::new(()),
            saved: AtomicU64::new(0),
            writable,
        })
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> MutexGuard<'_, State> {
        guard::lock(&self.state, &self.log, "the pending writes")
    }

    /// The queue as it is now.
    pub fn snapshot(&self) -> Queue {
        self.state().queue.clone()
    }

    /// Whether the store may write the file. False when an unusable file could not be moved
    /// aside, or the copy of a file that lost entries could not be made.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Changes the queue and writes it. The change is made whatever the write does: a failed
    /// write is logged, the queue stays, and the next change or [`PendingWrites::save`] tries again.
    ///
    /// `change` works on a copy, which becomes the queue when it returns. One that panics leaves
    /// the queue as it was, in memory and in every later write of the file.
    ///
    /// The closure runs with the queue's lock held, which every other change, snapshot and save
    /// waits for (the quit's saves wait for it a set time only, see [`PendingWrites::save_within`]).
    /// So it only changes the copy it is given: nothing slow (no file, no process, no wait for
    /// another thread), and no call back into the store or into Core, which would wait for the
    /// lock it holds.
    ///
    /// `change` itself writes the file, on the caller's thread: it writes a temporary copy, syncs
    /// it to the disk and renames it over the file, and waits for the file's lock with no limit
    /// while another write is in the middle of doing the same. That can take as long as the disk
    /// does, so it is not called on the UI thread, nor anywhere that must return at a set time (a
    /// quit saves with [`PendingWrites::save_within`] instead).
    pub fn change<R>(&self, change: impl FnOnce(&mut Queue) -> R) -> R {
        let (result, bytes, number) = {
            let mut state = self.state();
            let mut changed = state.queue.clone();
            let result = change(&mut changed);
            state.queue = changed;
            state.changes += 1;
            (result, state.queue.to_bytes(), state.changes)
        };
        self.write(&bytes, number, None);
        result
    }

    /// Writes the queue if the file does not hold it: after a write that failed, or a change
    /// whose write has not ended. True when the file holds the queue as it is now (or the store
    /// may not write, which is logged once, at start). The file is looked at first, so a queue it
    /// holds already is neither copied nor written out as text.
    pub fn save(&self) -> bool {
        let (bytes, number) = {
            let state = self.state();
            if !self.writable {
                return false;
            }
            if self.saved.load(Ordering::SeqCst) >= state.changes {
                return true;
            }
            (state.queue.to_bytes(), state.changes)
        };
        self.write(&bytes, number, None)
    }

    /// [`PendingWrites::save`] for a quit: the queue's lock and the file's are each waited for at
    /// most `limit`. A lock that is not free in that time is logged, and nothing is saved. True
    /// when the file holds the queue as it is now.
    ///
    /// A line this logs is dropped when another thread is inside the log (see
    /// [`LogWriter::log_if_free`]): a save that must come back at a set time does not wait for the
    /// log either.
    pub fn save_within(&self, limit: Duration) -> bool {
        self.save_bounded(limit, None)
    }

    /// [`PendingWrites::save_within`] that is also over by `end`: each lock is waited for at most
    /// `limit` and at most what is left until `end`, which is nothing once it has passed. The save
    /// is still tried then: a lock that is free is taken, and the file is written.
    pub fn save_by(&self, limit: Duration, end: Instant) -> bool {
        self.save_bounded(limit, Some(end))
    }

    fn save_bounded(&self, each: Duration, end: Option<Instant>) -> bool {
        // What is left for the next wait, counted when it begins.
        let wait = || match end {
            Some(end) => each.min(end.saturating_duration_since(Instant::now())),
            None => each,
        };
        let (bytes, number) = {
            let Some(state) = self.lock_within(&self.state, "the pending writes", wait()) else {
                return false;
            };
            if !self.writable {
                return false;
            }
            if self.saved.load(Ordering::SeqCst) >= state.changes {
                return true;
            }
            (state.queue.to_bytes(), state.changes)
        };
        self.write(&bytes, number, Some(wait()))
    }

    /// Runs `f` with the file's lock held, as a write that does not end holds it. For a test that
    /// makes a quit's save find the lock taken.
    #[doc(hidden)]
    pub fn holding_the_file_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _disk = guard::lock(&self.disk, &self.log, "the pending writes file");
        f()
    }

    /// Takes `mutex`, waiting at most `limit` for it. A poisoned one is taken back, as
    /// [`guard::lock`] does. `None`, with a line in the log, when it was not free in time; the
    /// line is not written when the log is busy itself.
    fn lock_within<'a, T>(
        &self,
        mutex: &'a Mutex<T>,
        what: &str,
        limit: Duration,
    ) -> Option<MutexGuard<'a, T>> {
        let end = Instant::now() + limit;
        loop {
            match mutex.try_lock() {
                Ok(held) => return Some(held),
                Err(TryLockError::Poisoned(poisoned)) => {
                    mutex.clear_poison();
                    self.log.log_if_free(
                        Level::Warn,
                        "panic",
                        &format!("took back the lock of {what}, which a panic left poisoned"),
                    );
                    return Some(poisoned.into_inner());
                }
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= end {
                        self.log.log_if_free(
                            Level::Warn,
                            "pending",
                            &format!(
                                "the lock of {what} was not free within {limit:?}: the queue is not saved here"
                            ),
                        );
                        return None;
                    }
                    std::thread::sleep(LOCK_STEP);
                }
            }
        }
    }

    /// Writes state `number`, unless a later one is on disk already or the file holds this one (state
    /// 0 is what was read at the start, which is on disk already). With a `limit`, the file's lock is
    /// waited for at most that long. True when the file holds `number` or later afterwards.
    fn write(&self, bytes: &[u8], number: u64, limit: Option<Duration>) -> bool {
        if !self.writable {
            return false;
        }
        let _disk = match limit {
            None => guard::lock(&self.disk, &self.log, "the pending writes file"),
            Some(limit) => match self.lock_within(&self.disk, "the pending writes file", limit) {
                Some(held) => held,
                None => return false,
            },
        };
        if self.saved.load(Ordering::SeqCst) >= number {
            return true;
        }
        let written = Staged::new(&self.path, bytes, MODE).and_then(Staged::commit);
        match written {
            Ok(()) => {
                self.saved.store(number, Ordering::SeqCst);
                true
            }
            Err(error) => {
                let line = format!(
                    "could not write {}: {error}; the queue is kept and the write is tried again",
                    self.path.display()
                );
                match limit {
                    None => self.log.log(Level::Warn, "pending", &line),
                    // A quit's save is over at a set time, whatever the log is waiting for.
                    Some(_) => {
                        self.log.log_if_free(Level::Warn, "pending", &line);
                    }
                }
                false
            }
        }
    }
}

/// How often a wait for a lock looks again.
const LOCK_STEP: Duration = Duration::from_millis(1);

/// Reads the queue at `path`. The second answer is whether the file may be written.
fn load(path: &Path, log: &LogWriter) -> (Queue, bool) {
    match read(path, log) {
        Ok(None) => (Queue::default(), true),
        Ok(Some(found)) => {
            let writable = found.dropped == 0 || keep_as_found(path, &found, log);
            (found.queue, writable)
        }
        Err(unusable) => {
            let bad = bad_path(path);
            match fs::rename(path, &bad) {
                Ok(()) => {
                    log.log(
                        Level::Warn,
                        "pending",
                        &format!(
                            "{} can't be used ({}); it was moved to {} and the queue starts empty",
                            path.display(),
                            unusable.describe(),
                            bad.display()
                        ),
                    );
                    (Queue::default(), true)
                }
                Err(error) => {
                    log.log(
                        Level::Error,
                        "pending",
                        &format!(
                            "{} can't be used ({}) and could not be moved to {} ({error}); \
                             the queue starts empty and the file is not written in this run",
                            path.display(),
                            unusable.describe(),
                            bad.display()
                        ),
                    );
                    (Queue::default(), false)
                }
            }
        }
    }
}

/// Copies the file as it was found to `<name>.bad`, because entries of it were dropped. True when
/// the copy is made, and the store may write the file.
fn keep_as_found(path: &Path, found: &Found, log: &LogWriter) -> bool {
    let bad = bad_path(path);
    match Staged::new(&bad, &found.bytes, MODE).and_then(Staged::commit) {
        Ok(()) => {
            log.log(
                Level::Warn,
                "pending",
                &format!(
                    "{} entries of {} could not be read, so the next write leaves them out; \
                     the file as it was found is copied to {}",
                    found.dropped,
                    path.display(),
                    bad.display()
                ),
            );
            true
        }
        Err(error) => {
            log.log(
                Level::Error,
                "pending",
                &format!(
                    "{} entries of {} could not be read and the file could not be copied to {} \
                     ({error}); the queue is used as it was read and the file is not written in \
                     this run",
                    found.dropped,
                    path.display(),
                    bad.display()
                ),
            );
            false
        }
    }
}

/// `<path>.bad`.
fn bad_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bad");
    PathBuf::from(name)
}

/// What a read of the file found.
struct Found {
    queue: Queue,
    /// The file's bytes, as they were read.
    bytes: Vec<u8>,
    /// How many entries (a lane, a held group or a write) did not parse and were dropped.
    dropped: usize,
}

/// `Ok(None)` for a file that is not there.
fn read(path: &Path, log: &LogWriter) -> Result<Option<Found>, Unusable> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Unusable::Unreadable(error)),
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| Unusable::NotJson {
        line: error.line(),
        column: error.column(),
    })?;
    let Some(file) = value.as_object() else {
        return Err(Unusable::NotAQueue("it is not a JSON object"));
    };
    match file.get("version").and_then(Value::as_u64) {
        Some(VERSION) => {}
        Some(_) => return Err(Unusable::NotAQueue("it is from another version")),
        None => return Err(Unusable::NotAQueue("it has no version")),
    }
    let list = |key: &'static str| match file.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(_) => Err(Unusable::NotAQueue("a list in it is not a list")),
    };
    note_unknown_keys(&value, &FILE_KEYS, "the queue file", log);
    let mut queue = Queue::default();
    let mut dropped = 0;
    for entry in list("lanes")? {
        if let Some(lane) = lane_of(&entry, &mut dropped, log) {
            queue.lanes.push(lane);
        }
    }
    for entry in list("held")? {
        if let Some(hold) = hold_of(&entry, &mut dropped, log) {
            queue.held.push(hold);
        }
    }
    Ok(Some(Found {
        queue,
        bytes,
        dropped,
    }))
}

fn text_of(entry: &Value, key: &str) -> Option<String> {
    entry.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The keys of the file, of a lane, of a held group and of a write, in the form this module
/// reads and writes. A key that is not one of them is not kept.
const FILE_KEYS: [&str; 3] = ["version", "lanes", "held"];
const LANE_KEYS: [&str; 3] = ["root", "course", "writes"];
const HOLD_KEYS: [&str; 5] = ["root", "course", "digest", "digest_sha256", "writes"];
const WRITE_KEYS: [&str; 4] = ["write_id", "args", "attempts", "first_failed_at"];

/// Says, by name, each key of `entry` that is not in `known`: the next write leaves it out. A
/// write's `args` are kept whole, whatever they hold, and are never looked into.
fn note_unknown_keys(entry: &Value, known: &[&str], whose: &str, log: &LogWriter) {
    let Some(entry) = entry.as_object() else {
        return;
    };
    for key in entry.keys().filter(|key| !known.contains(&key.as_str())) {
        log.log(
            Level::Warn,
            "pending",
            &format!(
                "{whose} has the key {key:?}, which the queue's form does not have: it is left out when the file is written next"
            ),
        );
    }
}

/// The writes of a lane or hold: each that doesn't parse is dropped with a line, and counted in
/// `dropped`. `None`, with a line, when the entry has no `writes` list at all: the entry is dropped
/// then, as one with no `root` is, since its writes can't be told from nothing.
fn writes_of(
    entry: &Value,
    whose: &str,
    dropped: &mut usize,
    log: &LogWriter,
) -> Option<Vec<PendingWrite>> {
    let Some(items) = entry.get("writes").and_then(Value::as_array) else {
        *dropped += 1;
        log.log(
            Level::Warn,
            "pending",
            &format!("dropped an entry of {whose} whose writes are missing or not a list"),
        );
        return None;
    };
    let mut writes = Vec::new();
    for item in items {
        match serde_json::from_value::<PendingWrite>(item.clone()) {
            Ok(write) => {
                note_unknown_keys(
                    item,
                    &WRITE_KEYS,
                    &format!("a queued write of {whose}"),
                    log,
                );
                writes.push(write);
            }
            Err(_) => {
                *dropped += 1;
                log.log(
                    Level::Warn,
                    "pending",
                    &format!("dropped a queued write of {whose} that is not in the queue's form"),
                );
            }
        }
    }
    Some(writes)
}

fn lane_of(entry: &Value, dropped: &mut usize, log: &LogWriter) -> Option<Lane> {
    let (Some(root), Some(course)) = (text_of(entry, "root"), text_of(entry, "course")) else {
        *dropped += 1;
        log.log(
            Level::Warn,
            "pending",
            "dropped a lane of the queue that has no root or course, and its writes",
        );
        return None;
    };
    let whose = format!("{root} {course}");
    let writes = writes_of(entry, &whose, dropped, log)?;
    note_unknown_keys(entry, &LANE_KEYS, &format!("the lane of {whose}"), log);
    Some(Lane {
        root,
        course,
        writes,
    })
}

fn hold_of(entry: &Value, dropped: &mut usize, log: &LogWriter) -> Option<Hold> {
    let (Some(root), Some(course), Some(digest), Some(digest_sha256)) = (
        text_of(entry, "root"),
        text_of(entry, "course"),
        text_of(entry, "digest"),
        text_of(entry, "digest_sha256"),
    ) else {
        *dropped += 1;
        log.log(
            Level::Warn,
            "pending",
            "dropped a held group of the queue that is not in the queue's form, and its writes",
        );
        return None;
    };
    let whose = format!("{root} {course}");
    let writes = writes_of(entry, &whose, dropped, log)?;
    note_unknown_keys(
        entry,
        &HOLD_KEYS,
        &format!("the held group of {whose}"),
        log,
    );
    Some(Hold {
        root,
        course,
        digest,
        digest_sha256,
        writes,
    })
}
