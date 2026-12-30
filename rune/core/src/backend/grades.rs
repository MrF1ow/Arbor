//! The grade queue's lanes: where a grade or quiz answer waits until the worker has saved it, and
//! the threads that send them.
//!
//! A write is put in the queue ([`PendingWrites`]) first, with its own id, and is sent from there.
//! The queue's file is the one place a write lives: it leaves only after the worker said it landed,
//! or when it is dropped, so a crash in between repeats at most one line of the history, and the
//! write's id (given to the worker every time) lets the worker see that it has it already.
//!
//! # Lanes
//!
//! There is one lane for each class of each library, in the order the writes were made, with one
//! write on its way at a time; lanes go beside each other. A lane has a thread only while it has
//! something to do, and ends when the lane is empty. Putting a write in the queue puts it in the
//! file and makes sure its lane has a thread; it asks the disk nothing and waits for nothing.
//! Deciding to end and giving up the claim on the lane are one step, under the lanes' lock: a write
//! queued or put back after it finds a lane with no thread and starts one, and one made before it
//! is seen by the thread that is ending. So a lane never has two threads, and a lane that is open
//! and has writes has a thread (a thread that panics or can't be started leaves its lane to the
//! next write or flush). No lock of this module is held while a write is on its way, while the disk
//! is asked or while an event is sent.
//!
//! A lane is found, or made, by the names its caller gave, in one place. The disk says which class
//! those names are of (two names of one folder are one class, as [`Class`] reads them, the rule a
//! chat answer uses), and it is the lane's own thread that asks, as the first thing it does when it
//! has not been told: until it has, the lane sends nothing. The lane then goes on as the lane of
//! that class; or, when the class has a lane already, gives its writes to that lane and ends. An
//! event names the class as the write's own caller did.
//!
//! # The disk
//!
//! A look at the disk (which folder a name is, whether a class is there, a digest's hash) is made
//! on a thread of its own that Core does not wait for and that holds nothing of Core: the names, the
//! look hook and the place for the answer ([`ask_apart`]). The thread that wants the answer, a
//! lane's, a Replace's or the start's, waits for it until the quit begins or Arbor is closed (a
//! Replace's also until its own end). So a disk that never answers keeps one look thread and
//! nothing else: it never keeps Arbor from closing, and an answer that comes afterwards is left
//! where nobody looks. A panic in a look is logged as any thread's is and fails what waited for it
//! (a lane's thread ends and its writes wait for the next write or flush).
//!
//! # Order
//!
//! Inside a class no grade passes an earlier one, in whichever spelling it was made. The file keeps
//! the order inside a lane; the order across lanes is `Grades::order`, the ids of the queued writes
//! in the order they were made: what the last run left first (its held writes, which go to the front
//! of their lane, then its lanes' writes, in the file's order), then each write in the change of the
//! queue that puts it in the file. Two lanes that become one lane (one that is told its class is
//! another's, and the start's merge of the lanes a past run left) put their writes in that order, in
//! the change of the queue that moves them. The start's merge goes into the lane the table has for
//! the class, and tells the table of that lane, class and all, before it moves anything: a lane of
//! another spelling that learns its class later finds it, and nothing is sent past the merged
//! writes. A write waits for a lane of its library whose class is not known when that lane holds a
//! write made before it.
//!
//! The start checks what the last run left on a thread for each library, and a lane sends nothing
//! while its library is being checked. A library is its name in the settings: one whose disk does
//! not answer holds back its own lanes and no others. What the file has under a name that is not in
//! the settings may be any of them in an older spelling, so every lane waits for the check of that,
//! and a lane of such a name waits for the checks of all.
//!
//! # Retries
//!
//! A write that fails stays at the head of its lane. It is tried again after
//! [`Timings::grade_retry`]'s first delay (1 s) after its first failure, the second (5 s) after
//! its second, the third (30 s) after every later one; the delay is counted from the write's
//! `attempts`, which the file keeps. A failure whose message holds one of v0.6.3's words
//! ([`is_transient`]) is tried again without limit; any other drops the grade on its fifth failure
//! with [`CoreEvent::GradeDropped`]. A restart sends every lane's head at once and takes the delay
//! after that from `attempts`. [`Core::flush_grades`] gives every lane that has writes a thread,
//! wakes the lanes that wait and sends the heads at once too; it is back by its timeout whatever
//! the disk does.
//!
//! "The library is busy" (a long job holds the library) is not a transient message, so a grade
//! that meets it five times is dropped: about a minute, with the default delays (1, 5, 30 and 30
//! seconds between the five tries).
//!
//! # The hold of a Replace
//!
//! A Replace resets a lecture, so a grade of that lecture sent after the reset would land on the
//! rebuilt one. The worker does not refuse a grade of a card that is gone (it records it under the
//! id it was given), so nothing but the hold keeps such a grade from being saved.
//! [`Core::hold_grades`] takes the lecture's grades out of its lane, into an entry of the queue's
//! file with the hash of the digest at that moment, in one change of the file, before the Replace
//! asks for anything. Of the lecture are the writes whose digest the worker reads as
//! the same one, in whichever spelling ([`same_lecture`]) and of whichever spelling of the class.
//!
//! * The Replace may wait for two things before it asks the worker: the look at the disk that says
//!   which lane is the class (none when the names are those of a lane that knows its class), and
//!   the write on its way, which is moved with the rest and waited for:
//!   it lands (it leaves the entry) or fails (it stays in the entry, is not tried again and is not
//!   announced as dropped). Both are waited for until one end, the `import_repo_lock` wait the
//!   Replace gives the library's lock, counted from the start of the hold, and the Replace then
//!   answers `Busy` "The library is busy. Try again in a moment." with the queue as it was. They
//!   end at once when Arbor quits (`Busy`, "Arbor is quitting.") and, the write on its way, when
//!   the library leaves the settings. The Replace reads the disk anyway (the hash of the digest is
//!   taken on its caller's thread, before the wait), so this is a wait it already has.
//! * An entry a past run left for the lecture (a Replace that was cut off, or a library that was
//!   away at the start) that no Replace of this run has open is judged when the first Replace
//!   opens it, as the start judges it: its grades join the hold when the hash it kept is the
//!   digest's now, and are dropped, with the start's line in the log, when it is not or the digest
//!   is not there. The entry is found in whichever spelling of the class (and of a library whose
//!   name is not in the settings) it was left; what is asked of the disk for that is waited for
//!   until the same end as the rest. It is done in the change of the file that opens the hold, so nothing a Replace
//!   puts back was left unjudged; when the file can't be written the entry is as it was found.
//! * Only the lane of the class is taken from when the hold opens. A lane of another spelling of
//!   the class that has not asked the disk yet is woken, and the writes of the lecture it has
//!   join the entry when it has asked and gives its writes to the lane of the class.
//! * A grade of the lecture that is made while the hold is open joins the entry.
//! * [`GradeHold::discard`] (the lecture was reset) drops the entry's writes, with a line in the
//!   log and nothing announced as dropped. [`GradeHold::release`] puts them back at the front of
//!   their lane, in order. A hold that is dropped without either, also by a panic, is released.
//! * If the file can't be written, no hold is opened, and the Replace says so before anything is
//!   reset.
//!
//! The wait for the write on its way holds no lock of this module or of the library: the Replace
//! takes the library's lock only after it, and the write's own call has the worker's deadline. A
//! grade on its way and a Replace therefore never wait for each other for good.
//!
//! # The quit
//!
//! Once the quit has begun no write is sent. The one on its way gets the grace (the quit waits for
//! it with the api calls that are at work) and is in the file unless it landed. `study-progress`
//! is not one of the commands the quit spares: the worker writes the grade before it commits, so
//! a kill during the commit leaves a grade the next send, with the same id, only commits. A
//! failure that comes while the quit is on is not counted against the write: the quit's own kill
//! must not use up a grade's tries.
//!
//! # What the user sees
//!
//! A [`CoreEvent::GradesChanged`] for each change of a class's lane: queued, landed, failed,
//! dropped, held and put back. When the file can't be written the grade is kept in memory and sent
//! all the same: the user sees nothing, and the log says the file could not be written; a crash
//! before it lands loses it.

use std::any::Any;
use std::collections::HashSet;
use std::io;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::api::study::{send_write, StudyProgressArgs};
use crate::calls::QUITTING;
use crate::error::ApiError;
use crate::events::CoreEvent;
use crate::grade_queue::{
    dropped_message, is_transient, lecture_keys, new_write_id, retry_delay, same_lecture,
    sha256_hex, MAX_OTHER_FAILURES,
};
use crate::guard;
use crate::library_paths::resolve_in_root;
use crate::log::Level;
use crate::names::lecture_digest_key;
use crate::pending_writes::{Hold, Lane, PendingWrite, Queue};
use crate::repo_locks::LIBRARY_BUSY;

use super::chat::{library_key, Class};
use super::{Core, Inner};

/// How long a lane that waits looks again whatever it was told: a thread that missed the quit's
/// call (the quit does not wait for a lock to make it) still ends within it.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// How often the wait for a write on its way looks again whatever it was told.
const HOLD_LOOK_AGAIN: Duration = Duration::from_millis(100);

/// What a lane's queued writes come to: how many, and when the oldest first failed.
type Summary = (usize, Option<DateTime<Utc>>);

/// What is called before every look at the disk a lane makes.
type LookHook = Arc<dyn Fn() + Send + Sync>;

/// What is called as a lane's thread goes from one step to the next, with the name of the step
/// and the class the lane was made for.
type StepHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// A class as a lane knows it: the library and the class, each by the folder the disk says it is
/// (see [`Class`]).
#[derive(Clone, Debug)]
struct LaneKey {
    library: PathBuf,
    class: Class,
}

impl LaneKey {
    /// Looks at the disk. Asked before any lock is taken.
    fn look(root: &str, course: &str) -> LaneKey {
        let root = Path::new(root);
        LaneKey {
            library: library_key(root),
            class: Class::at(&root.join(course), course),
        }
    }

    fn is(&self, other: &LaneKey) -> bool {
        self.library == other.library && self.class.is(&other.class)
    }
}

/// One lane as the threads know it. What it holds is in the queue ([`PendingWrites`]); this is
/// what the queue's file does not say.
struct LaneRt {
    id: u64,
    /// The names the queue's lane has: the first caller's.
    root: String,
    course: String,
    /// What the disk said of the names; `None` until the lane's own thread has asked. A lane with
    /// none sends nothing.
    key: Option<LaneKey>,
    /// The number of the thread that is on this lane. Only that thread ends its claim on the
    /// lane, and it does so in the same step in which it decides to end ([`Inner::lane_ends`]).
    thread: Option<u64>,
    /// The id of the write that is on its way.
    on_its_way: Option<String>,
    /// Holds that are open on this lane. A lane that has any keeps its names (and so its place in
    /// the table) when it is empty: a grade of the held lecture, in any spelling of the class,
    /// must find the hold.
    pinned: usize,
    /// The library left the settings: nothing is sent from this lane any more.
    dropped: bool,
}

impl LaneRt {
    /// A lane for these names that has not been asked what class it is, and has no thread.
    fn new(id: u64, root: &str, course: &str) -> LaneRt {
        LaneRt {
            id,
            root: root.to_string(),
            course: course.to_string(),
            key: None,
            thread: None,
            on_its_way: None,
            pinned: 0,
            dropped: false,
        }
    }
}

#[derive(Default)]
struct Runtime {
    lanes: Vec<LaneRt>,
    next_id: u64,
    next_thread: u64,
    /// The start knows which libraries have something the last run left: no lane sends before.
    open: bool,
    /// The libraries (as the queue's file names them) whose part of what the last run left the
    /// start is still checking: no lane of theirs sends before it is done.
    checking: HashSet<String>,
    /// The libraries the last run left something of whose names are not in the settings. Each may
    /// be a library that is, under an older spelling, which only the disk can say: every lane
    /// waits for the start's check of them, their own lanes wait for every check, and a Replace
    /// asks the disk about their entries. A name that left the settings while its folder stayed
    /// listed under another joins them.
    unlisted: HashSet<String>,
    /// Counted up by a flush: a lane that waits out a delay and sees a new number tries at once.
    wake: u64,
}

impl Runtime {
    /// The lane with exactly these names, made when there is none. The one way a lane is found or
    /// made by its names. A lane marked as dropped is found too: its library may turn out to be
    /// listed under another name, and a second lane beside it would send what is on its way in it.
    fn lane_for(&mut self, root: &str, course: &str) -> &mut LaneRt {
        let at = match self
            .lanes
            .iter()
            .position(|lane| lane.root == root && lane.course == course)
        {
            Some(at) => at,
            None => {
                let id = self.next_id;
                self.next_id += 1;
                self.lanes.push(LaneRt::new(id, root, course));
                self.lanes.len() - 1
            }
        };
        &mut self.lanes[at]
    }

    /// Whether the lanes of the library `root` wait for the start's checks: of that library, or of
    /// one that may be it under another spelling.
    fn waits_for_the_start(&self, root: &str) -> bool {
        !self.open
            || self.checking.contains(root)
            || !self.checking.is_disjoint(&self.unlisted)
            || (self.unlisted.contains(root) && !self.checking.is_empty())
    }

    /// The lane that has this class (other than lane `except`), whatever its names, one that is
    /// marked as dropped too.
    fn class_lane(&mut self, key: &LaneKey, except: Option<u64>) -> Option<&mut LaneRt> {
        self.lanes.iter_mut().find(|lane| {
            Some(lane.id) != except && lane.key.as_ref().is_some_and(|other| other.is(key))
        })
    }
}

/// A hold that is open in this run: the names of the lane it is on, the lecture's digest as its
/// entry in the file has it, and how many Replaces hold it.
struct OpenHold {
    root: String,
    course: String,
    digest: String,
    openers: usize,
}

pub(super) struct Grades {
    state: Mutex<Runtime>,
    changed: Condvar,
    delays: [Duration; 3],
    /// The ids of the writes the queue's file held when Core started, held ones included: what the
    /// last run left. The start's checks and its first send are for these and no others.
    left: HashSet<String>,
    /// The ids of the writes that are queued, in the order they were made: what the last run left
    /// first (its held writes, then its lanes', in the file's order), then each write in the change
    /// of the queue that put it in the file. The file keeps a lane's order only; this is what puts
    /// the writes of two lanes that are one class in order, and what says whether a lane whose class
    /// is not known holds a write made before another. Taken inside a change of the queue (the
    /// queue's lock first), as `holds` is, and with the lanes' lock held when the lanes ask which
    /// write is earlier: so a change of the queue never takes the lanes' lock, and this lock is
    /// never held while the queue or the lanes are asked for anything.
    order: Mutex<Vec<String>>,
    /// The holds that are open. Taken inside a change of the queue (the queue's lock first) and
    /// never held while the queue is asked for anything.
    holds: Mutex<Vec<OpenHold>>,
    look_hook: Mutex<Option<LookHook>>,
    step_hook: Mutex<Option<StepHook>>,
}

impl Grades {
    pub(super) fn new(delays: [Duration; 3], left: &Queue) -> Grades {
        let held = left.held.iter().flat_map(|hold| hold.writes.iter());
        let lanes = left.lanes.iter().flat_map(|lane| lane.writes.iter());
        // Held writes go back to the front of their lane, so they come first.
        let order: Vec<String> = held
            .chain(lanes)
            .map(|write| write.write_id.clone())
            .collect();
        Grades {
            state: Mutex::new(Runtime::default()),
            changed: Condvar::new(),
            delays,
            left: order.iter().cloned().collect(),
            order: Mutex::new(order),
            holds: Mutex::new(Vec::new()),
            look_hook: Mutex::new(None),
            step_hook: Mutex::new(None),
        }
    }

    /// Tells every lane that waits that the quit has begun. It takes no lock it would have to wait
    /// for: a lane that is between its look at the flag and its wait looks again within
    /// [`LOOK_AGAIN`].
    pub(super) fn quit_began(&self) {
        self.changed.notify_all();
    }

    /// Marks the lanes of a library that left the settings: nothing is sent from them any more, and
    /// whatever waits for a write on one of them stops waiting. It asks the disk nothing and takes
    /// only this module's lock for a moment, as the settings lock is held.
    pub(super) fn library_removed(&self, root: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for lane in state.lanes.iter_mut() {
            let named = Path::new(&lane.root) == Path::new(root)
                || lane
                    .key
                    .as_ref()
                    .is_some_and(|key| key.library == Path::new(root));
            if named {
                lane.dropped = true;
            }
        }
        self.changed.notify_all();
    }

    /// Waits until no write is on its way, or `until`. True when none is. The state's lock is
    /// waited for no longer than `until` either.
    pub(super) fn wait_idle(&self, until: Instant) -> bool {
        loop {
            match self.state.try_lock() {
                Ok(state) => {
                    if state.lanes.iter().all(|lane| lane.on_its_way.is_none()) {
                        return true;
                    }
                    let Some(left) = until.checked_duration_since(Instant::now()) else {
                        return false;
                    };
                    let step = left.min(Duration::from_millis(50));
                    drop(
                        self.changed
                            .wait_timeout(state, step)
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    drop(poisoned);
                    self.state.clear_poison();
                }
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= until {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}

impl Core {
    /// Puts a grade or quiz answer in the queue and returns at once: the lane of its class sends
    /// it. The write is in the file, and has its place in the order the writes were made, before
    /// this returns; the disk is not asked: the lane's own thread asks, for names no lane knows,
    /// and nothing is refused for what it says. Queued while Arbor quits too.
    pub(crate) fn queue_grade(&self, args: StudyProgressArgs) -> Result<(), ApiError> {
        self.inner.queue_grade(args)
    }

    /// See [`crate::api::study::flush_grades`].
    pub(crate) fn flush_grades(&self, timeout: Duration) -> usize {
        self.inner.flush_grades(timeout)
    }

    /// How many writes are queued (held ones are not).
    pub(crate) fn queued_grades(&self) -> usize {
        self.inner.queued_grades()
    }

    /// Holds the grades of one lecture, in any spelling of its digest and of its class, for a
    /// Replace: they leave their lane for an entry of the queue's file before this returns, and a
    /// grade of the lecture made while the hold is open joins them. An entry a past run left for the
    /// lecture, which no Replace of this run has open, is judged first, as the start judges it: its
    /// grades join the hold when the hash it kept is the digest's now, else they are dropped. Waits
    /// for the look at the disk that names the class's lane (when the names are not those of a lane
    /// that knows its class) and for the write that is on its way, for both at most as long as a
    /// Replace waits for the library's lock, counted once. It reads the lecture's digest from the
    /// disk too, on the caller's thread, as the Replace does anyway, once the library's folder is
    /// known to be there.
    ///
    /// Errors: `Invalid` for a digest that is not a lecture's; `Io` "... the Replace was not
    /// started" when the queue's file can't be written, and nothing is held or judged; `Busy` when
    /// the look or a write on its way does not end in time, or Arbor is quitting, with the grades
    /// back where they were; `Io` "Internal error" when the look panicked.
    #[doc(hidden)]
    pub fn hold_grades(
        &self,
        root: &str,
        course: &str,
        digest: &str,
    ) -> Result<GradeHold, ApiError> {
        self.inner.open_hold(root, course, digest)
    }

    /// How many lanes the table holds, and how many of them have a thread.
    #[doc(hidden)]
    pub fn grade_lanes(&self) -> (usize, usize) {
        let state = self.inner.grades_state();
        (
            state.lanes.len(),
            state
                .lanes
                .iter()
                .filter(|lane| lane.thread.is_some())
                .count(),
        )
    }

    /// Puts `hook` in place: it is called as a lane's thread goes from one step to the next, with
    /// no lock held, and is given the step's name and the class the lane was made for: "idle"
    /// before the thread looks for something to send, "empty" when it has found nothing and is about
    /// to decide whether it ends, "ended" once it has ended its claim on the lane, "merging" (with
    /// the names of the lane that gives its writes away) just before it moves them to the lane of
    /// its class. "opening" (with no class) is the start's, just before it lets the lanes of a
    /// library it has checked go, "dropping" (with no class) a save's, before it drops the grades of
    /// the libraries it took out of the settings. `None` takes it away.
    #[doc(hidden)]
    pub fn set_lane_step_hook(&self, hook: Option<StepHook>) {
        *guard::lock(
            &self.inner.grades.step_hook,
            &self.inner.log,
            "the step hook",
        ) = hook;
    }

    /// Puts `hook` in place: it is called before every look at the disk a lane makes, with no lock
    /// held. `None` takes it away.
    #[doc(hidden)]
    pub fn set_lane_look_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *guard::lock(
            &self.inner.grades.look_hook,
            &self.inner.log,
            "the look hook",
        ) = hook;
    }
}

/// What a Replace holds the lecture's grades with. It settles when [`GradeHold::discard`] or
/// [`GradeHold::release`] is called, and releases when it is dropped without either.
#[doc(hidden)]
pub struct GradeHold {
    inner: Arc<Inner>,
    held: Option<Held>,
}

/// What a hold needs to be settled.
struct Held {
    lane: u64,
    root: String,
    course: String,
    digest: String,
    /// The entries a past run left for this lecture, as they were found, when this hold was the
    /// first of the run to meet them (they were judged then, see [`Inner::open_hold`]).
    inherited: Vec<Hold>,
}

impl GradeHold {
    /// The lecture was reset: its held grades are dropped.
    pub fn discard(mut self) {
        self.settle(false);
    }

    /// The lecture was not reset: its held grades go back to the front of their lane.
    pub fn release(mut self) {
        self.settle(true);
    }

    fn settle(&mut self, release: bool) {
        if let Some(held) = self.held.take() {
            let inner = self.inner.clone();
            guard::catch_event(&inner.log, "settling the hold of a Replace", || {
                inner.settle_hold(&held, release)
            });
        }
    }
}

impl Drop for GradeHold {
    fn drop(&mut self) {
        self.settle(true);
    }
}

/// `queue`'s lane for these names, if it has one.
fn lane_of<'a>(queue: &'a Queue, root: &str, course: &str) -> Option<&'a Lane> {
    queue
        .lanes
        .iter()
        .find(|lane| lane.root == root && lane.course == course)
}

fn summary_of(lane: Option<&Lane>) -> Summary {
    match lane {
        None => (0, None),
        Some(lane) => (
            lane.writes.len(),
            lane.writes.iter().filter_map(|w| w.first_failed_at).min(),
        ),
    }
}

/// The names a write's own caller gave, which an event for it carries; the lane's when the
/// arguments don't have them.
fn names_of(write: &PendingWrite, lane_root: &str, lane_course: &str) -> (String, String) {
    let text = |key: &str, fallback: &str| {
        write
            .args
            .get(key)
            .and_then(|value| value.as_str())
            .unwrap_or(fallback)
            .to_string()
    };
    (text("root", lane_root), text("course", lane_course))
}

/// Whether `write` grades the lecture `digest` names, in any spelling.
fn is_of_lecture(write: &PendingWrite, digest: &str) -> bool {
    write
        .args
        .get("digest")
        .and_then(Value::as_str)
        .is_some_and(|written| same_lecture(written, digest))
}

/// Puts `writes` in the lane with these names, at its front or its end; the lane is made when it
/// is not there.
fn put_in_lane(
    queue: &mut Queue,
    root: &str,
    course: &str,
    writes: Vec<PendingWrite>,
    front: bool,
) {
    if writes.is_empty() {
        return;
    }
    match queue
        .lanes
        .iter_mut()
        .find(|lane| lane.root == root && lane.course == course)
    {
        Some(lane) if front => {
            let after = std::mem::replace(&mut lane.writes, writes);
            lane.writes.extend(after);
        }
        Some(lane) => lane.writes.extend(writes),
        None => queue.lanes.push(Lane {
            root: root.to_string(),
            course: course.to_string(),
            writes,
        }),
    }
}

/// The hash of the digest file `digest` names in the class, `None` when it is not there or can't
/// be read. A file that never answers is waited for: ask from a thread that may wait.
fn digest_sha(root: &str, course: &str, digest: &str) -> Option<String> {
    let key = lecture_keys(digest)
        .into_iter()
        .find(|key| key.starts_with("digests/"))?;
    let path = resolve_in_root(Path::new(root), format!("{course}/{key}")).ok()?;
    std::fs::read(path).ok().map(|bytes| sha256_hex(&bytes))
}

/// Looks at the disk for the names of a lane, after the look hook. Holds nothing of Core.
fn look_with(hook: Option<LookHook>, root: &str, course: &str) -> LaneKey {
    if let Some(hook) = hook {
        hook();
    }
    LaneKey::look(root, course)
}

/// Where a thread that asks the disk leaves its answer for the thread that waits for it: the
/// answer, or the panic that took its place.
struct Asked<T> {
    answer: Mutex<Option<Result<T, Box<dyn Any + Send>>>>,
    ready: Condvar,
}

/// Runs `work` on a thread of its own and returns the place of its answer. The thread is not one
/// Core waits for, and holds nothing of Core (what `work` holds and the place of the answer): a
/// disk that does not answer keeps this thread and nothing else, so it never keeps Arbor from
/// closing, and an answer that comes after the waiting is over is left where nobody looks.
fn ask_apart<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<Arc<Asked<T>>> {
    let asked = Arc::new(Asked {
        answer: Mutex::new(None),
        ready: Condvar::new(),
    });
    let place = asked.clone();
    std::thread::Builder::new()
        .name("arbor-grades-look".to_string())
        .spawn(move || {
            let answer = catch_unwind(AssertUnwindSafe(work));
            *place.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer);
            place.ready.notify_all();
        })?;
    Ok(asked)
}

/// Why held grades that kept the hash `kept` of their digest must not be sent when the digest file
/// has the hash `now` (`None`: it is not there or can't be read); `None` when it is as it was.
fn digest_verdict(now: Option<&str>, kept: &str) -> Option<&'static str> {
    match now {
        None => Some("the digest is not there"),
        Some(sha) if sha != kept => Some("the digest has changed"),
        Some(_) => None,
    }
}

/// What the start finds of a hold a past run left.
enum Verdict {
    /// The library is not there at all (a drive that is away): the hold is kept for a later start.
    Away,
    /// The hold is judged: sent when `None`, else dropped for the reason.
    Is(Option<&'static str>),
}

/// Whether `library` is `root`, or the same folder under another name.
fn is_listed(listed: &[PathBuf], root: &Path) -> bool {
    // By name first: the disk of another library is not asked for one that is listed as it is.
    listed.iter().any(|library| library == root)
        || listed
            .iter()
            .any(|library| library_key(library) == library_key(root))
}

/// The start's verdict on a held entry. Asks the disk, so it is asked from a thread that may wait.
fn held_verdict(listed: &[PathBuf], hold: &Hold) -> Verdict {
    let root = Path::new(&hold.root);
    if !is_listed(listed, root) {
        Verdict::Is(Some("the library is not in the settings"))
    } else if !root.is_dir() {
        // A library that is not there at all (a drive that is away) can't be told from one whose
        // digest is gone: its held grades stay in the file for a later start, as its queued
        // grades do.
        Verdict::Away
    } else if !root.join(&hold.course).is_dir() {
        Verdict::Is(Some("the class folder is gone"))
    } else {
        let now = digest_sha(&hold.root, &hold.course, &hold.digest);
        Verdict::Is(digest_verdict(now.as_deref(), &hold.digest_sha256))
    }
}

/// The start's verdict on a lane of queued grades a past run left: the class the disk says it is,
/// or why the lane is dropped. Asks the disk, so it is asked from a thread that may wait.
fn queued_verdict(
    listed: &[PathBuf],
    hook: Option<LookHook>,
    root_text: &str,
    course: &str,
) -> Result<LaneKey, &'static str> {
    let root = Path::new(root_text);
    if !is_listed(listed, root) {
        Err("the library is not in the settings")
    } else if root.is_dir() && !root.join(course).is_dir() {
        // A library that is not there at all (a drive that is away) can't be told from one that
        // lost the class: its writes are kept and the sends find out. They fail as any other
        // failure does, so a drive that stays away drops them on their fifth.
        Err("the class folder is gone")
    } else {
        Ok(look_with(hook, root_text, course))
    }
}

impl Inner {
    fn grades_state(&self) -> MutexGuard<'_, Runtime> {
        guard::lock(&self.grades.state, &self.log, "the grade lanes")
    }

    fn open_holds(&self) -> MutexGuard<'_, Vec<OpenHold>> {
        guard::lock(&self.grades.holds, &self.log, "the open holds")
    }

    fn order(&self) -> MutexGuard<'_, Vec<String>> {
        guard::lock(&self.grades.order, &self.log, "the order of the writes")
    }

    fn quitting_or_closed(&self) -> bool {
        self.quit.refusing() || self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many writes are queued.
    pub(super) fn queued_grades(&self) -> usize {
        self.pending
            .snapshot()
            .lanes
            .iter()
            .map(|lane| lane.writes.len())
            .sum()
    }

    fn announce_grades(&self, root: &str, course: &str, (unsaved, oldest): Summary) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.sink.send(CoreEvent::GradesChanged {
            root: PathBuf::from(root),
            course: course.to_string(),
            unsaved,
            oldest_failed_at: oldest,
        });
    }

    /// Calls the step hook, if there is one. Nothing is held.
    fn lane_step(&self, at: &str, course: &str) {
        let hook = guard::lock(&self.grades.step_hook, &self.log, "the step hook").clone();
        if let Some(hook) = hook {
            hook(at, course);
        }
    }

    /// The look hook, if there is one, for a thread that looks to hold.
    fn look_hook(&self) -> Option<LookHook> {
        guard::lock(&self.grades.look_hook, &self.log, "the look hook").clone()
    }

    /// Puts the write `id` last in the order the writes were made. Called inside the change of the
    /// queue that puts the write in the file, so the order and the file never disagree; what is no
    /// longer queued leaves the order here.
    fn note_made(&self, queue: &Queue, id: &str) {
        let queued: HashSet<&str> = queue
            .lanes
            .iter()
            .flat_map(|lane| lane.writes.iter())
            .chain(queue.held.iter().flat_map(|hold| hold.writes.iter()))
            .map(|write| write.write_id.as_str())
            .collect();
        let mut order = self.order();
        order.retain(|kept| queued.contains(kept.as_str()));
        order.push(id.to_string());
    }

    /// Puts `writes` in the order they were made. A write the order does not have (put in the file
    /// by hand) is taken to be the oldest. Called inside a change of the queue.
    fn in_order_made(&self, writes: &mut [PendingWrite]) {
        let order = self.order();
        writes.sort_by_key(|write| {
            order
                .iter()
                .position(|kept| *kept == write.write_id)
                .map_or(0, |at| at + 1)
        });
    }

    /// Whether `write`, the head of a lane of the library `root`, waits for a lane of that library
    /// whose class is not known and which holds a write made before it. `lanes` is the lanes'
    /// lock's content; the queue and the order are asked for with that lock held, and neither of
    /// them ever asks for it.
    fn behind_a_look(&self, lanes: &Runtime, root: &str, write: &str) -> bool {
        let mut unknown = lanes
            .lanes
            .iter()
            .filter(|lane| lane.key.is_none() && !lane.dropped && lane.root == root)
            .peekable();
        if unknown.peek().is_none() {
            return false;
        }
        let queue = self.pending.snapshot();
        let order = self.order();
        let made = |id: &str| order.iter().position(|kept| kept == id);
        let Some(mine) = made(write) else {
            return false;
        };
        unknown.any(|lane| {
            lane_of(&queue, &lane.root, &lane.course).is_some_and(|queued| {
                queued
                    .writes
                    .iter()
                    .filter_map(|queued| made(&queued.write_id))
                    .any(|earlier| earlier < mine)
            })
        })
    }

    // --- putting a write in -------------------------------------------------------------------

    fn queue_grade(self: &Arc<Self>, mut args: StudyProgressArgs) -> Result<(), ApiError> {
        // The id is Core's: the caller's is not kept.
        args.write_id = None;
        let kept = serde_json::to_value(&args)
            .map_err(|e| ApiError::io(format!("could not keep the grade: {e}")))?;
        let write = PendingWrite {
            write_id: new_write_id(),
            args: kept,
            attempts: 0,
            first_failed_at: None,
        };
        // The lane is in the table before the write is in the file: a lane whose class is not
        // known yet is one that others wait for.
        self.grades_state().lane_for(&args.root, &args.course);
        // In the file before this returns, and the disk is not asked: the lane's own thread does
        // that. The write takes its place in the order the writes were made in the same change.
        let id = write.write_id.clone();
        let summary = self.pending.change(|queue| {
            self.note_made(queue, &id);
            self.route_write(queue, &args.root, &args.course, write);
            summary_of(lane_of(queue, &args.root, &args.course))
        });
        self.announce_grades(&args.root, &args.course, summary);
        self.wake_lane(&args.root, &args.course);
        Ok(())
    }

    /// Where `write` goes for the lane with these names: into the entry of an open hold of its
    /// lecture when the lane has one, else the end of the lane. Called inside a change of the
    /// queue.
    fn route_write(&self, queue: &mut Queue, root: &str, course: &str, write: PendingWrite) {
        let open = write
            .args
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|digest| {
                self.open_holds()
                    .iter()
                    .find(|hold| {
                        hold.root == root
                            && hold.course == course
                            && same_lecture(&hold.digest, digest)
                    })
                    .map(|hold| hold.digest.clone())
            });
        if let Some(open) = open {
            if let Some(entry) = queue.held.iter_mut().find(|entry| {
                entry.root == root && entry.course == course && same_lecture(&entry.digest, &open)
            }) {
                entry.writes.push(write);
                return;
            }
        }
        put_in_lane(queue, root, course, vec![write], false);
    }

    /// Makes sure the lane with these names has a thread (the lane is made when there is none),
    /// unless Arbor is quitting. It asks the disk nothing: a lane that does not know its class asks
    /// on its own thread. Called after the write is in the file, so that a thread that is about to
    /// end looks at the file after it, and a lane that has no thread gets one here.
    fn wake_lane(self: &Arc<Self>, root: &str, course: &str) {
        if self.quitting_or_closed() {
            return;
        }
        let (id, me) = {
            let mut state = self.grades_state();
            state.next_thread += 1;
            let me = state.next_thread;
            let lane = state.lane_for(root, course);
            // A dropped lane sends nothing: it goes, or is given back and woken then.
            if lane.thread.is_some() || lane.dropped {
                return;
            }
            lane.thread = Some(me);
            (lane.id, me)
        };
        let thread = self.clone();
        if let Err(error) = self.try_spawn("arbor-grades", move || thread.run_lane(id, me)) {
            self.log.log(
                Level::Error,
                "grades",
                &format!("could not start the thread of a grade lane: {error}"),
            );
            // The lane has no thread; the next write or flush tries again.
            self.lane_ends(id, me, false);
        }
    }

    // --- one lane's thread --------------------------------------------------------------------

    fn run_lane(self: &Arc<Self>, id: u64, me: u64) {
        let class = self
            .lane_names(id)
            .map(|(_, course)| course)
            .unwrap_or_default();
        let ended = guard::catch(&self.log, "sending queued grades", || {
            self.lane_loop(id, me, &class)
        });
        if ended.is_err() {
            // A panic: the lane has no thread now, and the next write or flush starts another. A
            // thread that has ended its claim already is not the lane's any more, and this does
            // nothing for it.
            self.lane_ends(id, me, false);
        }
    }

    fn lane_loop(self: &Arc<Self>, id: u64, me: u64, class: &str) {
        let mut seen_wake = self.grades_state().wake;
        // The write that failed and the time its next try is due.
        let mut retry: Option<(String, Instant)> = None;
        loop {
            self.lane_step("idle", class);
            let Some(head) = self.lane_head(id) else {
                self.lane_step("empty", class);
                if self.end_lane(id, me, class, true) {
                    return;
                }
                continue;
            };
            // A lane that has not been told its class sends nothing: it asks the disk first.
            if self.lane_is_unresolved(id) {
                if !self.settle_lane(id) {
                    // The quit has begun, Arbor is closed, or the look could not be made: the
                    // lane's writes wait in the queue for the next write or flush.
                    self.end_lane(id, me, class, false);
                    return;
                }
                continue;
            }
            let due = match &retry {
                Some((write, at)) if *write == head.write_id => Some(*at),
                _ => None,
            };
            if !self.lane_may_try(id, &head.write_id, due, &mut seen_wake) {
                self.end_lane(id, me, class, false);
                self.wake_if_given_back(id);
                return;
            }
            // What was waited for may have been taken out meanwhile.
            if self.lane_head(id).map(|now| now.write_id) != Some(head.write_id.clone()) {
                retry = None;
                continue;
            }
            // On its way before the quit's flag is looked at, so a quit that has begun either
            // is seen here or finds the write on its way and gives it the grace. A lane whose
            // library left the settings sends nothing more.
            if !self.set_on_its_way(id, Some(&head.write_id)) {
                self.end_lane(id, me, class, false);
                self.wake_if_given_back(id);
                return;
            }
            if self.quit.refusing() {
                self.set_on_its_way(id, None);
                self.end_lane(id, me, class, false);
                return;
            }
            // A hold may have taken the write out between the look and the mark; a hold that comes
            // after the mark waits for the write.
            if self.lane_head(id).map(|now| now.write_id) != Some(head.write_id.clone()) {
                self.set_on_its_way(id, None);
                retry = None;
                continue;
            }
            let outcome = self.send_grade(&head);
            let quitting = self.quit.refusing();
            match outcome {
                Ok(()) => self.grade_landed(id, &head),
                // The quit's own kill is not the write's failure, and it is not tried again here.
                Err(_) if quitting => {}
                Err(error) => {
                    retry = self
                        .grade_failed(id, &head, &error)
                        .map(|wait| (head.write_id.clone(), Instant::now() + wait));
                }
            }
            self.set_on_its_way(id, None);
            if quitting {
                self.end_lane(id, me, class, false);
                return;
            }
        }
    }

    /// Whether lane `id` has not been told its class.
    fn lane_is_unresolved(&self, id: u64) -> bool {
        self.grades_state()
            .lanes
            .iter()
            .any(|lane| lane.id == id && lane.key.is_none())
    }

    /// Asks the disk what class lane `id` is, as the first thing its thread does when it has not
    /// been told. The lane then goes on as the lane of that class; or, when the class has a lane
    /// already, gives its writes to that lane, in the order they were made, and has nothing left to
    /// send. Nothing is held while the disk is asked, and the thread waits for the answer only
    /// until the quit begins or Arbor is closed. False when it did not get one: the lane's thread
    /// ends then.
    fn settle_lane(self: &Arc<Self>, id: u64) -> bool {
        let Some((root, course)) = self.lane_names(id) else {
            return true;
        };
        let Ok(key) = self.look_until(&root, &course, None) else {
            return false;
        };
        let into = {
            let mut state = self.grades_state();
            let Some(at) = state.lanes.iter().position(|lane| lane.id == id) else {
                return true;
            };
            // A Replace that asked for the same class meanwhile has told the lane already.
            if state.lanes[at].key.is_some() {
                return true;
            }
            let other = state
                .class_lane(&key, Some(id))
                .map(|lane| (lane.root.clone(), lane.course.clone()));
            if other.is_none() {
                state.lanes[at].key = Some(key);
                self.grades.changed.notify_all();
            }
            other
        };
        if let Some(into) = into {
            self.merge_into(&(root, course), &into);
        }
        true
    }

    /// Moves the writes of the lane with the names `from` to the lane with the names `to` (a write
    /// of a lecture an open hold keeps goes to the hold), in the order they were made, and sees
    /// that `to` has a thread.
    fn merge_into(self: &Arc<Self>, from: &(String, String), to: &(String, String)) {
        self.lane_step("merging", &from.1);
        let (was, now) = self.pending.change(|queue| {
            let moved = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == from.0 && lane.course == from.1)
                .map(|lane| std::mem::take(&mut lane.writes))
                .unwrap_or_default();
            for write in moved {
                self.route_write(queue, &to.0, &to.1, write);
            }
            if let Some(lane) = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == to.0 && lane.course == to.1)
            {
                self.in_order_made(&mut lane.writes);
            }
            queue.lanes.retain(|lane| !lane.writes.is_empty());
            (
                summary_of(lane_of(queue, &from.0, &from.1)),
                summary_of(lane_of(queue, &to.0, &to.1)),
            )
        });
        self.announce_grades(&from.0, &from.1, was);
        self.announce_grades(&to.0, &to.1, now);
        self.wake_lane(&to.0, &to.1);
    }

    /// The write at the head of lane `id`.
    fn lane_head(&self, id: u64) -> Option<PendingWrite> {
        let (root, course) = self.lane_names(id)?;
        let queue = self.pending.snapshot();
        lane_of(&queue, &root, &course)?.writes.first().cloned()
    }

    /// Thread `me` ends its claim on lane `id` (see [`Inner::lane_ends`]) and, when it did, tells
    /// the step hook.
    fn end_lane(&self, id: u64, me: u64, class: &str, only_if_idle: bool) -> bool {
        let ended = self.lane_ends(id, me, only_if_idle);
        if ended {
            self.lane_step("ended", class);
        }
        ended
    }

    /// Thread `me` ends its claim on lane `id`. The lane has no thread from that step on, and the
    /// look at the queue that decides it, under the lanes' lock, is the same step: a write that is
    /// queued or put back after it finds a lane that has no thread and starts one, and one made
    /// before it is seen here. With `only_if_idle` the thread ends only when nothing is queued for
    /// the lane (false means look again); otherwise it ends whatever is queued (the quit, a library
    /// that left, a thread that could not go on), and the writes wait for the next write or flush.
    /// The lane leaves the table when nothing is queued for it and no hold keeps its names. One
    /// that is marked as dropped stays, with the class it knows and the holds that keep it, for
    /// [`Inner::drop_grades_of`] to take out or give back. A thread that is no longer the lane's (it
    /// ended its claim already) changes nothing.
    fn lane_ends(&self, id: u64, me: u64, only_if_idle: bool) -> bool {
        let mut state = self.grades_state();
        let Some(at) = state.lanes.iter().position(|lane| lane.id == id) else {
            return true;
        };
        let lane = &state.lanes[at];
        if lane.thread != Some(me) {
            return true;
        }
        let (dropped, pinned) = (lane.dropped, lane.pinned);
        let queued = !dropped
            && lane_of(&self.pending.snapshot(), &lane.root, &lane.course)
                .is_some_and(|lane| !lane.writes.is_empty());
        if only_if_idle && queued {
            return false;
        }
        let lane = &mut state.lanes[at];
        lane.thread = None;
        lane.on_its_way = None;
        if !dropped && pinned == 0 && !queued {
            state.lanes.remove(at);
        }
        self.grades.changed.notify_all();
        true
    }

    /// Waits until lane `id` may try the write `write` at its head: its library is checked, no
    /// lane of its library that does not know its class holds an earlier write of another spelling
    /// (see [`Inner::behind_a_look`]), and `due` (the time of the retry) has come or a flush has
    /// asked for it at once. False when the quit has begun or the lane has left.
    fn lane_may_try(
        &self,
        id: u64,
        write: &str,
        due: Option<Instant>,
        seen_wake: &mut u64,
    ) -> bool {
        let mut state = self.grades_state();
        loop {
            if self.quitting_or_closed() {
                return false;
            }
            let ready = match state.lanes.iter().find(|lane| lane.id == id) {
                Some(lane) if !lane.dropped => {
                    !state.waits_for_the_start(&lane.root)
                        && !self.behind_a_look(&state, &lane.root, write)
                }
                _ => return false,
            };
            if ready {
                let woken = state.wake != *seen_wake;
                *seen_wake = state.wake;
                if woken {
                    return true;
                }
                let Some(due) = due else { return true };
                let Some(left) = due.checked_duration_since(Instant::now()) else {
                    return true;
                };
                state = self
                    .grades
                    .changed
                    .wait_timeout(state, left.min(LOOK_AGAIN))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            } else {
                state = self
                    .grades
                    .changed
                    .wait_timeout(state, LOOK_AGAIN)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }

    /// Marks the write that is on its way (or none) on lane `id`. False when a write was to be
    /// marked and the lane is gone or its library left the settings.
    fn set_on_its_way(&self, id: u64, write: Option<&str>) -> bool {
        let mut state = self.grades_state();
        let marked = match state.lanes.iter_mut().find(|lane| lane.id == id) {
            Some(lane) if write.is_some() && lane.dropped => false,
            Some(lane) => {
                lane.on_its_way = write.map(str::to_string);
                true
            }
            None => false,
        };
        self.grades.changed.notify_all();
        marked || write.is_none()
    }

    /// Sends the write to the worker. A panic fails only this try.
    fn send_grade(self: &Arc<Self>, write: &PendingWrite) -> Result<(), ApiError> {
        guard::catch_call(&self.log, "sending a queued grade", || {
            let args: StudyProgressArgs =
                serde_json::from_value(write.args.clone()).map_err(|_| {
                    ApiError::invalid("The queued grade is not in a form this version reads.")
                })?;
            let core = Core {
                inner: self.clone(),
                owner: false,
            };
            send_write(&core, &args, &write.write_id)
        })
    }

    /// The names of lane `id`'s queue lane; none for a lane that is gone or whose library left the
    /// settings.
    fn lane_names(&self, id: u64) -> Option<(String, String)> {
        let state = self.grades_state();
        let lane = state
            .lanes
            .iter()
            .find(|lane| lane.id == id && !lane.dropped)?;
        Some((lane.root.clone(), lane.course.clone()))
    }

    /// The write landed: it leaves the queue (a write that a hold took while it was on its way
    /// leaves the hold), and the class is told.
    fn grade_landed(&self, id: u64, write: &PendingWrite) {
        // A dropped lane's too: the lane may be given back, and what has landed is not sent again.
        let names = (self.grades_state().lanes.iter())
            .find(|lane| lane.id == id)
            .map(|lane| (lane.root.clone(), lane.course.clone()));
        let Some((root, course)) = names else {
            return;
        };
        let summary = self.pending.change(|queue| {
            if let Some(lane) = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == root && lane.course == course)
            {
                lane.writes
                    .retain(|queued| queued.write_id != write.write_id);
            }
            for hold in queue.held.iter_mut() {
                hold.writes.retain(|held| held.write_id != write.write_id);
            }
            let summary = summary_of(lane_of(queue, &root, &course));
            queue.lanes.retain(|lane| !lane.writes.is_empty());
            summary
        });
        let (told_root, told_course) = names_of(write, &root, &course);
        self.announce_grades(&told_root, &told_course, summary);
    }

    /// The write failed: it is counted, kept or dropped, and the class is told. Returns how long
    /// to wait for the next try when the write is kept. A write that a hold took while it was on
    /// its way stays in the hold, uncounted and unannounced.
    fn grade_failed(&self, id: u64, write: &PendingWrite, error: &ApiError) -> Option<Duration> {
        let (root, course) = self.lane_names(id)?;
        let transient = is_transient(&error.message);
        let now = self.clock.now();
        let counted = self.pending.change(|queue| {
            let lane = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == root && lane.course == course)?;
            let at = lane
                .writes
                .iter()
                .position(|queued| queued.write_id == write.write_id)?;
            let queued = &mut lane.writes[at];
            queued.attempts += 1;
            queued.first_failed_at.get_or_insert(now);
            let attempts = queued.attempts;
            let dropped = !transient && attempts >= MAX_OTHER_FAILURES;
            if dropped {
                lane.writes.remove(at);
            }
            let summary = summary_of(Some(lane));
            queue.lanes.retain(|lane| !lane.writes.is_empty());
            Some((attempts, dropped, summary))
        });
        let (attempts, dropped, summary) = counted?;
        let (told_root, told_course) = names_of(write, &root, &course);
        // The log has the class and the kind of error, never the card, its id or the error's own
        // words, which may quote them.
        if dropped {
            self.log.log(
                Level::Warn,
                "grades",
                &format!(
                    "dropped a queued grade of {course} in {root} after {attempts} failed tries ({:?} error)",
                    error.kind
                ),
            );
        } else {
            self.log.log(
                Level::Info,
                "grades",
                &format!(
                    "a queued grade of {course} in {root} failed (try {attempts}, {:?} error); it is kept",
                    error.kind
                ),
            );
        }
        self.announce_grades(&told_root, &told_course, summary);
        if dropped {
            if !self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                self.sink.send(CoreEvent::GradeDropped {
                    message: dropped_message(&error.message),
                });
            }
            return None;
        }
        Some(retry_delay(&self.grades.delays, attempts))
    }

    /// Lane `id`'s thread ended because the lane was dropped. When its library turned out to be
    /// listed under another name meanwhile (see [`Inner::drop_grades_of`]), the lane was given back
    /// while this thread still had it, so it is this thread that sees to the next one.
    fn wake_if_given_back(self: &Arc<Self>, id: u64) {
        let Some((root, course)) = self.lane_names(id) else {
            return;
        };
        if lane_of(&self.pending.snapshot(), &root, &course).is_some() {
            self.wake_lane(&root, &course);
        }
    }

    // --- flush ----------------------------------------------------------------------------------

    fn flush_grades(self: &Arc<Self>, timeout: Duration) -> usize {
        // A timeout past what the clock can count to is a year.
        let now = Instant::now();
        let end = (now.checked_add(timeout))
            .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60));
        {
            let mut state = self.grades_state();
            state.wake += 1;
            self.grades.changed.notify_all();
        }
        self.wake_lanes();
        let mut state = self.grades_state();
        loop {
            let queued = self.queued_grades();
            let on_its_way = state.lanes.iter().any(|lane| lane.on_its_way.is_some());
            if queued == 0 && !on_its_way {
                return 0;
            }
            // Once the quit has begun nothing more is sent: what waits is not waited for.
            if self.quitting_or_closed() && !on_its_way {
                return queued;
            }
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return queued;
            };
            state = self
                .grades
                .changed
                .wait_timeout(state, left.min(Duration::from_millis(100)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Makes sure every lane that has writes in the queue has a thread. It asks the disk nothing: a
    /// lane that does not know its class asks on its own thread.
    fn wake_lanes(self: &Arc<Self>) {
        for lane in self.pending.snapshot().lanes {
            if !lane.writes.is_empty() {
                self.wake_lane(&lane.root, &lane.course);
            }
        }
    }

    // --- the hold of a Replace ------------------------------------------------------------------

    /// Waits for what `asked` is looking for at the disk until its thread answers, `end` passes
    /// (`None` is never), or the quit has begun or Arbor is closed: `Busy` when `end` comes first,
    /// and "Arbor is quitting." at the quit. A panic of the thread is logged as `what`, as any
    /// thread's is, and answered as `Io` "Internal error".
    fn wait_for<T>(
        &self,
        asked: &Asked<T>,
        end: Option<Instant>,
        what: &str,
    ) -> Result<T, ApiError> {
        let mut found = asked.answer.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(answer) = found.take() {
                drop(found);
                return match answer {
                    Ok(value) => Ok(value),
                    Err(payload) => {
                        guard::catch(&self.log, what, || -> T { resume_unwind(payload) })
                            .map_err(guard::Panicked::into_error)
                    }
                };
            }
            if self.quitting_or_closed() {
                return Err(ApiError::busy(QUITTING));
            }
            let step = match end {
                None => HOLD_LOOK_AGAIN,
                Some(end) => match end.checked_duration_since(Instant::now()) {
                    Some(left) => left.min(HOLD_LOOK_AGAIN),
                    None => return Err(ApiError::busy(LIBRARY_BUSY)),
                },
            };
            found = asked
                .ready
                .wait_timeout(found, step)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Asks the disk with `work` on a thread of its own that Core does not wait for (see
    /// [`ask_apart`]), and waits for the answer until `end` (see [`Inner::wait_for`]). A thread
    /// that can't be made is said in the log.
    fn ask_disk<T: Send + 'static>(
        &self,
        what: &str,
        end: Option<Instant>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ApiError> {
        let asked = ask_apart(work).map_err(|error| {
            let message = format!("could not start a thread for {what}: {error}");
            self.log.log(Level::Error, "grades", &message);
            ApiError::io(message)
        })?;
        self.wait_for(&asked, end, what)
    }

    /// The look at the disk for these names, waited for until `end`.
    fn look_until(
        &self,
        root: &str,
        course: &str,
        end: Option<Instant>,
    ) -> Result<LaneKey, ApiError> {
        let hook = self.look_hook();
        let (root, course) = (root.to_string(), course.to_string());
        self.ask_disk("looking at the disk for a grade lane", end, move || {
            look_with(hook, &root, &course)
        })
    }

    /// Pins the lane of the class these names are of, so that it keeps its names while a hold is
    /// open: the lane that has exactly these names and knows its class, or the one the disk says is
    /// the class, or a new one made for these names. Returns its id, its names and its class. The
    /// look at the disk, when there is one, is waited for until `end`.
    fn pin_lane_for(
        self: &Arc<Self>,
        root: &str,
        course: &str,
        end: Instant,
    ) -> Result<(u64, String, String, LaneKey), ApiError> {
        {
            let mut state = self.grades_state();
            let named = state
                .lanes
                .iter_mut()
                .filter(|lane| !lane.dropped && lane.root == root && lane.course == course)
                .find_map(|lane| lane.key.clone().map(|key| (lane, key)));
            if let Some((lane, key)) = named {
                lane.pinned += 1;
                return Ok((lane.id, root.to_string(), course.to_string(), key));
            }
        }
        let key = self.look_until(root, course, Some(end))?;
        let mut state = self.grades_state();
        if let Some(lane) = state.class_lane(&key, None) {
            lane.pinned += 1;
            return Ok((lane.id, lane.root.clone(), lane.course.clone(), key));
        }
        // No lane has the class yet: the lane of these names is it. One that is still asking the
        // disk is told the answer, and goes on as the lane of the class.
        let lane = state.lane_for(root, course);
        lane.key = Some(key.clone());
        lane.pinned += 1;
        Ok((lane.id, lane.root.clone(), lane.course.clone(), key))
    }

    /// The names under which the queue's file has held entries of `lecture` for the class `key`,
    /// other than those of its lane, `own`: another spelling of the class, in the library as the
    /// Replace (`root`) or the lane names it or under a name the settings do not have. An entry of
    /// another library in the settings is not asked for. Each name is a look at the disk, waited
    /// for until `end`.
    fn held_in_other_spellings(
        &self,
        root: &str,
        own: (&str, &str),
        lecture: &str,
        key: &LaneKey,
        end: Instant,
    ) -> Result<Vec<(String, String)>, ApiError> {
        let maybe = {
            let state = self.grades_state();
            // Before the start has looked at the settings every name may be another spelling.
            (state.open).then(|| state.unlisted.clone())
        };
        let mut others = Vec::new();
        for entry in self.pending.snapshot().held {
            let names = (entry.root, entry.course);
            let in_library = names.0 == root
                || names.0 == own.0
                || maybe
                    .as_ref()
                    .is_none_or(|unlisted| unlisted.contains(&names.0));
            if in_library
                && (names.0.as_str(), names.1.as_str()) != own
                && same_lecture(&entry.digest, lecture)
                && !others.contains(&names)
                && self.look_until(&names.0, &names.1, Some(end))?.is(key)
            {
                others.push(names);
            }
        }
        Ok(others)
    }

    /// Opens a hold on the lecture's grades (see [`Core::hold_grades`]). An entry a past run left
    /// for the lecture, in whichever spelling of the class, which no Replace of this run has open,
    /// is judged here as the start would judge it, in the change of the file that opens the hold:
    /// when its hash is the digest's now its grades join the hold, else they are dropped, with the
    /// start's line in the log. Nothing else would judge it before the Replace is over, and a grade
    /// the Replace, or the start after it, puts back unjudged would be sent for a digest that has
    /// changed.
    fn open_hold(
        self: &Arc<Self>,
        root: &str,
        course: &str,
        digest: &str,
    ) -> Result<GradeHold, ApiError> {
        if self.quitting_or_closed() {
            return Err(ApiError::busy(QUITTING));
        }
        let lecture = lecture_digest_key(course, digest)?;
        // The Replace reads this disk anyway, so the hash of the digest is taken here, on its own
        // thread.
        let sha = digest_sha(root, course, &lecture);
        // One end for what the Replace waits for before it asks the worker: the look at the disk
        // for its class and the write that is on its way.
        let end = Instant::now() + self.lock_waits.import_repo_lock;
        let (lane, lane_root, lane_course, key) = self.pin_lane_for(root, course, end)?;
        let others = match self.held_in_other_spellings(
            root,
            (&lane_root, &lane_course),
            &lecture,
            &key,
            end,
        ) {
            Ok(others) => others,
            Err(error) => {
                self.unpin_lane(lane, true);
                return Err(error);
            }
        };
        // A lane that has writes and no thread (a start that is not through, a thread that could
        // not go on) is told its class now: its writes of this class come to the lane that is
        // pinned, and to the hold with it.
        self.wake_lanes();
        // One change of the file: the hold is registered, its entry is judged or made, and the
        // lecture's writes leave their lane for it, the one on its way too.
        let (moved, summary, before, inherited, judged) = self.pending.change(|queue| {
            let first = {
                let mut holds = self.open_holds();
                match holds.iter_mut().find(|hold| {
                    hold.root == lane_root
                        && hold.course == lane_course
                        && same_lecture(&hold.digest, &lecture)
                }) {
                    Some(hold) => {
                        hold.openers += 1;
                        false
                    }
                    None => {
                        holds.push(OpenHold {
                            root: lane_root.clone(),
                            course: lane_course.clone(),
                            digest: lecture.clone(),
                            openers: 1,
                        });
                        true
                    }
                }
            };
            let mut inherited = Vec::new();
            let mut judged = Vec::new();
            let mut writes = Vec::new();
            if first {
                let own = (lane_root.clone(), lane_course.clone());
                for (root, course) in std::iter::once(&own).chain(&others) {
                    let Some(at) = queue.held.iter().position(|entry| {
                        entry.root == *root
                            && entry.course == *course
                            && same_lecture(&entry.digest, &lecture)
                    }) else {
                        continue;
                    };
                    let entry = queue.held.remove(at);
                    match digest_verdict(sha.as_deref(), &entry.digest_sha256) {
                        Some(why) => {
                            judged.push((root.clone(), course.clone(), entry.writes.len(), why))
                        }
                        None => writes.extend(entry.writes.clone()),
                    }
                    inherited.push(entry);
                }
                self.in_order_made(&mut writes);
            }
            let entry = match queue.held.iter().position(|entry| {
                entry.root == lane_root
                    && entry.course == lane_course
                    && same_lecture(&entry.digest, &lecture)
            }) {
                Some(at) => at,
                None => {
                    // The hash the hold begins with is the digest's now.
                    queue.held.push(Hold {
                        root: lane_root.clone(),
                        course: lane_course.clone(),
                        digest: lecture.clone(),
                        digest_sha256: sha.clone().unwrap_or_default(),
                        writes,
                    });
                    queue.held.len() - 1
                }
            };
            let mut taken = Vec::new();
            let mut before = Vec::new();
            if let Some(lane) = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == lane_root && lane.course == lane_course)
            {
                before = lane.writes.iter().map(|w| w.write_id.clone()).collect();
                let (of, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut lane.writes)
                    .into_iter()
                    .partition(|write| is_of_lecture(write, &lecture));
                lane.writes = rest;
                taken = of;
            }
            queue.lanes.retain(|lane| !lane.writes.is_empty());
            let moved: HashSet<String> = taken.iter().map(|write| write.write_id.clone()).collect();
            queue.held[entry].writes.extend(taken);
            let summary = summary_of(lane_of(queue, &lane_root, &lane_course));
            (moved, summary, before, inherited, judged)
        });
        let held = Held {
            lane,
            root: lane_root.clone(),
            course: lane_course.clone(),
            digest: lecture.clone(),
            inherited,
        };
        if !self.pending.save() {
            // The entry is as it was, and unjudged; a judgement that stands (another Replace has
            // the entry) is said.
            if !self.undo_hold(&held, &before) {
                self.log_judged(judged);
            }
            return Err(ApiError::io(
                "The queue of unsaved grades could not be written, so the lecture's grades could not \
                 be set aside and the Replace was not started.",
            ));
        }
        self.log_judged(judged);
        self.announce_grades(&lane_root, &lane_course, summary);
        // The write that is on its way is waited for, with no lock held: it lands, or it fails and
        // stays with the hold.
        if let Err(error) = self.wait_for_the_way_to_clear(&moved, end) {
            self.settle_hold(&held, true);
            return Err(error);
        }
        Ok(GradeHold {
            inner: self.clone(),
            held: Some(held),
        })
    }

    /// Says in the log of each entry in `judged` (its names, how many grades, why) that its grades
    /// were dropped, as the start says it.
    fn log_judged(&self, judged: Vec<(String, String, usize, &'static str)>) {
        for (root, course, count, why) in judged {
            if count > 0 {
                self.log_dropped_at_start(&root, &course, count, why);
            }
        }
    }

    fn log_dropped_at_start(&self, root: &str, course: &str, count: usize, why: &str) {
        self.log.log(
            Level::Warn,
            "grades",
            &format!("dropped {count} held grades of {course} in {root} at start: {why}"),
        );
    }

    /// Waits until none of `moved` is on its way, at most until `end`. `Busy` when the time is out
    /// or Arbor is quitting. A lane whose library left the settings is not waited for.
    fn wait_for_the_way_to_clear(
        &self,
        moved: &HashSet<String>,
        end: Instant,
    ) -> Result<(), ApiError> {
        let mut state = self.grades_state();
        loop {
            // A lane that is only marked as dropped counts: its library may be listed under another
            // name. One whose library has left is taken out of the table, which ends the wait.
            let on_its_way = state.lanes.iter().any(|lane| {
                lane.on_its_way
                    .as_ref()
                    .is_some_and(|write| moved.contains(write))
            });
            if !on_its_way {
                return Ok(());
            }
            if self.quitting_or_closed() {
                return Err(ApiError::busy(QUITTING));
            }
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return Err(ApiError::busy(LIBRARY_BUSY));
            };
            state = self
                .grades
                .changed
                .wait_timeout(state, left.min(HOLD_LOOK_AGAIN))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Ends one opener's hold: the entry's writes are dropped (`release` false) or, when this is
    /// the last opener of the lecture, put back at the front of the lane they came from.
    fn settle_hold(self: &Arc<Self>, held: &Held, release: bool) {
        let settled = self.pending.change(|queue| {
            let last = {
                let mut holds = self.open_holds();
                match holds.iter().position(|hold| {
                    hold.root == held.root
                        && hold.course == held.course
                        && same_lecture(&hold.digest, &held.digest)
                }) {
                    Some(at) => {
                        holds[at].openers = holds[at].openers.saturating_sub(1);
                        if holds[at].openers == 0 {
                            holds.remove(at);
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                }
            };
            let at = queue.held.iter().position(|entry| {
                entry.root == held.root
                    && entry.course == held.course
                    && same_lecture(&entry.digest, &held.digest)
            })?;
            let count = queue.held[at].writes.len();
            if !release {
                queue.held[at].writes.clear();
            }
            let mut back = 0;
            if last {
                let entry = queue.held.remove(at);
                if release {
                    back = entry.writes.len();
                    put_in_lane(queue, &held.root, &held.course, entry.writes, true);
                }
            }
            Some((
                count,
                back,
                summary_of(lane_of(queue, &held.root, &held.course)),
            ))
        });
        let mut writes_back = false;
        if let Some((count, back, summary)) = settled {
            if !release && count > 0 {
                self.log.log(
                    Level::Info,
                    "grades",
                    &format!(
                        "dropped {count} held grades of {} in {}: the lecture was reset",
                        held.course, held.root
                    ),
                );
            }
            if back > 0 {
                writes_back = true;
                self.log.log(
                    Level::Info,
                    "grades",
                    &format!(
                        "put back {back} held grades of {} in {}: the lecture was not reset",
                        held.course, held.root
                    ),
                );
                self.announce_grades(&held.root, &held.course, summary);
            }
        }
        self.unpin_lane(held.lane, writes_back);
        if writes_back {
            // Also when the lane this hold had pinned is gone with its library's name.
            self.wake_lane(&held.root, &held.course);
        }
    }

    /// Takes back a hold that could not be written: the entry goes, and its writes go back to the
    /// places in their lane that they had (`before` has the lane's order), those that arrived since
    /// at the end. What a past run left in the entry goes back into it, as it was found: its grades
    /// and its hash, unjudged. When another Replace holds the same lecture the writes stay with it,
    /// and it puts them back. True when the entry a past run left is back as it was found.
    fn undo_hold(self: &Arc<Self>, held: &Held, before: &[String]) -> bool {
        let (restored, entry_back) = self.pending.change(|queue| {
            let last = {
                let mut holds = self.open_holds();
                match holds.iter().position(|hold| {
                    hold.root == held.root
                        && hold.course == held.course
                        && same_lecture(&hold.digest, &held.digest)
                }) {
                    Some(at) => {
                        holds[at].openers = holds[at].openers.saturating_sub(1);
                        let last = holds[at].openers == 0;
                        if last {
                            holds.remove(at);
                        }
                        last
                    }
                    None => true,
                }
            };
            if !last {
                return (false, false);
            }
            let Some(at) = queue.held.iter().position(|entry| {
                entry.root == held.root
                    && entry.course == held.course
                    && same_lecture(&entry.digest, &held.digest)
            }) else {
                return (false, false);
            };
            let mut pool = queue.held.remove(at).writes;
            pool.retain(|write| {
                !held
                    .inherited
                    .iter()
                    .flat_map(|found| found.writes.iter())
                    .any(|left| left.write_id == write.write_id)
            });
            queue.held.extend(held.inherited.iter().cloned());
            let mut all = queue
                .lanes
                .iter_mut()
                .find(|lane| lane.root == held.root && lane.course == held.course)
                .map(|lane| std::mem::take(&mut lane.writes))
                .unwrap_or_default();
            all.extend(pool);
            all.sort_by_key(|write| {
                before
                    .iter()
                    .position(|id| *id == write.write_id)
                    .unwrap_or(usize::MAX)
            });
            put_in_lane(queue, &held.root, &held.course, all, false);
            (true, !held.inherited.is_empty())
        });
        self.unpin_lane(held.lane, restored);
        entry_back
    }

    /// A hold on lane `id` ended: the lane keeps its names for one hold less. It gets a thread
    /// when writes were put back, and goes when nothing keeps it.
    fn unpin_lane(self: &Arc<Self>, id: u64, writes_back: bool) {
        let names = {
            let mut state = self.grades_state();
            let Some(at) = state.lanes.iter().position(|lane| lane.id == id) else {
                return;
            };
            let lane = &mut state.lanes[at];
            lane.pinned = lane.pinned.saturating_sub(1);
            let names = (lane.root.clone(), lane.course.clone());
            if writes_back {
                names
            } else {
                let idle = lane.pinned == 0 && lane.thread.is_none();
                let empty = lane_of(&self.pending.snapshot(), &names.0, &names.1)
                    .is_none_or(|lane| lane.writes.is_empty());
                if idle && empty {
                    state.lanes.remove(at);
                    self.grades.changed.notify_all();
                }
                return;
            }
        };
        self.wake_lane(&names.0, &names.1);
    }

    // --- the start ------------------------------------------------------------------------------

    /// What a start does for the queue the last run left, on a thread for each library in it, so
    /// that the start waits for nothing and a library whose disk does not answer holds back no
    /// other (but for one whose name the settings do not have, see `Runtime::unlisted`): the held grades whose digest is as it was are put back and the others are dropped
    /// (those of a library that is not there at all are kept), the lanes of a library that is not
    /// in the settings, or of a class whose folder is gone, are dropped with a line in the log,
    /// before anything of the library is sent; two lanes of one class are made one, in the order
    /// the writes were made; then the library's lanes are let go, every head at once. What the disk
    /// is asked is asked on threads of their own, and a check ends when the quit begins.
    pub(super) fn start_grades(self: &Arc<Self>, listed: Vec<PathBuf>) {
        let queue = self.pending.snapshot();
        let left: HashSet<String> = (queue.lanes.into_iter().map(|lane| lane.root))
            .chain(queue.held.into_iter().map(|hold| hold.root))
            .collect();
        {
            let mut state = self.grades_state();
            state.unlisted = (left.iter())
                .filter(|root| !listed.iter().any(|library| library == Path::new(root)))
                .cloned()
                .collect();
            state.checking = left.clone();
            state.open = true;
            self.grades.changed.notify_all();
        }
        if left.is_empty() {
            self.log_checked();
        }
        for root in left {
            let (inner, listed, checked) = (self.clone(), listed.clone(), root.clone());
            let started = self.try_spawn("arbor-grades-start", move || {
                guard::catch_event(&inner.log, "checking the queued grades", || {
                    inner.check_held_grades(&listed, &checked);
                    inner.check_queued_grades(&listed, &checked)
                });
                inner.let_go(&checked);
            });
            if let Err(error) = started {
                self.log.log(
                    Level::Error,
                    "grades",
                    &format!("could not start the check of the queued grades of {root}: {error}"),
                );
                self.let_go(&root);
            }
        }
    }

    /// Lets the lanes of the library `root` go, whatever its check did: a queue that could not be
    /// checked is sent as it is.
    fn let_go(self: &Arc<Self>, root: &str) {
        self.lane_step("opening", "");
        let last = {
            let mut state = self.grades_state();
            state.checking.remove(root);
            self.grades.changed.notify_all();
            state.checking.is_empty()
        };
        for lane in self.pending.snapshot().lanes {
            if lane.root == root {
                self.wake_lane(&lane.root, &lane.course);
            }
        }
        if last {
            self.log_checked();
        }
    }

    fn log_checked(&self) {
        self.log.log(
            Level::Info,
            "grades",
            "checked the queue the last run left: its lanes are let go",
        );
    }

    /// Whether `hold` is one a Replace of this run has open.
    fn is_open_hold(&self, hold: &Hold) -> bool {
        self.open_holds().iter().any(|open| {
            open.root == hold.root
                && open.course == hold.course
                && same_lecture(&open.digest, &hold.digest)
        })
    }

    /// The held grades a past run left of the library `root`. Each hold is sent (put back at the
    /// front of its lane, in the order it was held) when the digest file still has the hash the hold kept, and dropped
    /// otherwise, with a line in the log: a digest that is not there, in a library that is, counts
    /// as changed. A library that is not there at all (a drive that is away) keeps its holds in the
    /// file for a later start, as its queued grades are kept. A hold a Replace of this run has open
    /// is not judged here: the Replace judged it when it opened it. A hold that could not be judged
    /// (its look panicked, or got no thread) stays in the file for a later start. What the disk is asked is asked
    /// on a thread of its own (see [`ask_apart`]), waited for until the quit begins or Arbor is
    /// closed.
    fn check_held_grades(&self, listed: &[PathBuf], root: &str) {
        let found = self.pending.snapshot().held;
        let mut verdicts: Vec<(Hold, Option<&'static str>)> = Vec::new();
        for hold in found {
            if hold.root != root || self.is_open_hold(&hold) {
                continue;
            }
            let (known, asked) = (listed.to_vec(), hold.clone());
            let verdict =
                self.ask_disk("judging the held grades a past run left", None, move || {
                    held_verdict(&known, &asked)
                });
            match verdict {
                Ok(Verdict::Away) => {}
                Ok(Verdict::Is(why)) => verdicts.push((hold, why)),
                Err(_) if self.quitting_or_closed() => return,
                // It could not be judged: it is kept for a later start.
                Err(_) => {}
            }
        }
        if verdicts.is_empty() {
            return;
        }
        let done = self.pending.change(|queue| {
            let mut done = Vec::new();
            for (hold, why) in &verdicts {
                let Some(at) = queue.held.iter().position(|entry| {
                    entry.root == hold.root
                        && entry.course == hold.course
                        && entry.digest == hold.digest
                }) else {
                    continue;
                };
                if self.is_open_hold(&queue.held[at]) {
                    continue;
                }
                let entry = queue.held.remove(at);
                let count = entry.writes.len();
                if why.is_none() {
                    put_in_lane(queue, &entry.root, &entry.course, entry.writes, true);
                }
                done.push((entry.root, entry.course, count, *why));
            }
            done
        });
        for (root, course, count, why) in done {
            if count == 0 {
                continue;
            }
            match why {
                Some(why) => self.log_dropped_at_start(&root, &course, count, why),
                None => self.log.log(
                    Level::Info,
                    "grades",
                    &format!(
                        "put back {count} held grades of {course} in {root} at start: the digest is as it was"
                    ),
                ),
            }
        }
    }

    /// What a start does for the queued grades the last run left of the library `root`: those of a
    /// library that is not in the settings, or of a class whose folder is gone, are dropped; two
    /// lanes that are one class become one lane. A lane that could not be looked at is left as it
    /// is, and asks for itself. What the disk is asked is asked on a thread of its own (see
    /// [`ask_apart`]).
    fn check_queued_grades(self: &Arc<Self>, listed: &[PathBuf], root: &str) {
        let queue = self.pending.snapshot();
        let mut dropped: Vec<(String, String, Vec<String>, &str)> = Vec::new();
        let mut kept: Vec<(LaneKey, String, String)> = Vec::new();
        for lane in queue.lanes.iter().filter(|lane| lane.root == root) {
            // Only what the last run left: a write made since is the caller's, and is judged by
            // its own send.
            let left: Vec<String> = lane
                .writes
                .iter()
                .map(|write| write.write_id.clone())
                .filter(|id| self.grades.left.contains(id))
                .collect();
            if left.is_empty() {
                continue;
            }
            let (known, hook) = (listed.to_vec(), self.look_hook());
            let (root, course) = (lane.root.clone(), lane.course.clone());
            let verdict = self.ask_disk(
                "looking at the disk for the queued grades",
                None,
                move || queued_verdict(&known, hook, &root, &course),
            );
            match verdict {
                Ok(Ok(key)) => kept.push((key, lane.root.clone(), lane.course.clone())),
                Ok(Err(why)) => dropped.push((lane.root.clone(), lane.course.clone(), left, why)),
                Err(_) if self.quitting_or_closed() => return,
                Err(_) => {}
            }
        }
        if !dropped.is_empty() {
            self.pending.change(|queue| {
                for (root, course, ids, _) in &dropped {
                    for lane in queue
                        .lanes
                        .iter_mut()
                        .filter(|lane| lane.root == *root && lane.course == *course)
                    {
                        lane.writes.retain(|write| !ids.contains(&write.write_id));
                    }
                }
                queue.lanes.retain(|lane| !lane.writes.is_empty());
            });
            for (root, course, ids, why) in &dropped {
                self.log.log(
                    Level::Warn,
                    "grades",
                    &format!(
                        "dropped {} queued grades of {course} in {root} at start: {why}",
                        ids.len()
                    ),
                );
            }
        }
        // Two lanes that are one class become one lane: the lane the table has for the class, else
        // the first the file has, which the table is told of here, class and all. From this step on
        // a lane of another spelling that learns its class finds this one, so nothing can be sent
        // past the merged writes. The writes go in the order they were made.
        type Names = (String, String);
        let mut targets: Vec<Names> = Vec::new();
        let mut merges: Vec<(Names, Names)> = Vec::new();
        for (key, root, course) in kept {
            let own: Names = (root, course);
            let target: Names = {
                let mut state = self.grades_state();
                match state.class_lane(&key, None) {
                    Some(lane) => (lane.root.clone(), lane.course.clone()),
                    None => {
                        state.lane_for(&own.0, &own.1).key = Some(key);
                        own.clone()
                    }
                }
            };
            if target != own {
                merges.push((own, target.clone()));
            }
            targets.push(target);
        }
        if !merges.is_empty() {
            self.pending.change(|queue| {
                for (from, to) in &merges {
                    let moved = queue
                        .lanes
                        .iter_mut()
                        .find(|lane| lane.root == from.0 && lane.course == from.1)
                        .map(|lane| std::mem::take(&mut lane.writes))
                        .unwrap_or_default();
                    for write in moved {
                        self.route_write(queue, &to.0, &to.1, write);
                    }
                }
                for (_, to) in &merges {
                    if let Some(lane) = queue
                        .lanes
                        .iter_mut()
                        .find(|lane| lane.root == to.0 && lane.course == to.1)
                    {
                        self.in_order_made(&mut lane.writes);
                    }
                }
                queue.lanes.retain(|lane| !lane.writes.is_empty());
            });
        }
        // Each has a thread, which waits until the library is let go, or ends when nothing is left
        // for it.
        for (root, course) in targets {
            self.wake_lane(&root, &course);
        }
    }

    // --- a library that leaves the settings ---------------------------------------------------

    /// The libraries in `removed` left the settings: their queued and held grades are dropped with
    /// a line in the log for each class, and the class is told it has nothing unsaved. Nothing of
    /// them is sent afterwards (the lanes were marked when the save was made, see
    /// [`Grades::library_removed`]) and a write on its way is not waited for. It looks at the
    /// disk, so the settings lock is not held.
    ///
    /// A folder that is still listed under another name has not left: its grades are kept, under
    /// the name they were made with, and its lanes are given back.
    pub(super) fn drop_grades_of(self: &Arc<Self>, removed: &[String]) {
        if removed.is_empty() {
            return;
        }
        self.lane_step("dropping", "");
        let keys: Vec<PathBuf> = removed
            .iter()
            .map(|root| library_key(Path::new(root)))
            .collect();
        let mut named: HashSet<String> = removed.iter().cloned().collect();
        let queue = self.pending.snapshot();
        let mut seen = HashSet::new();
        for root in queue
            .lanes
            .iter()
            .map(|lane| &lane.root)
            .chain(queue.held.iter().map(|hold| &hold.root))
        {
            if seen.insert(root.clone()) && keys.contains(&library_key(Path::new(root))) {
                named.insert(root.clone());
            }
        }
        for lane in self.grades_state().lanes.iter().filter(|lane| lane.dropped) {
            named.insert(lane.root.clone());
        }
        // The other libraries' disks are asked only when there is something to drop.
        let mut kept: HashSet<String> = HashSet::new();
        let something = (queue.lanes.iter().map(|lane| &lane.root))
            .chain(queue.held.iter().map(|hold| &hold.root))
            .any(|root| named.contains(root));
        if something {
            let listed: Vec<PathBuf> = (self.settings.current().knowledge_roots.iter())
                .map(|library| library_key(Path::new(&library.path)))
                .collect();
            kept = (named.iter())
                .filter(|root| listed.contains(&library_key(Path::new(root))))
                .cloned()
                .collect();
            named.retain(|root| !kept.contains(root));
        }
        self.give_back(&kept);
        // (root, course, queued, held) for each class that had something.
        let classes = self.pending.change(|queue| {
            let mut classes: Vec<(String, String, usize, usize)> = Vec::new();
            let mut count = |root: &str, course: &str, queued: usize, held: usize| match classes
                .iter_mut()
                .find(|class| class.0 == root && class.1 == course)
            {
                Some(class) => {
                    class.2 += queued;
                    class.3 += held;
                }
                None => classes.push((root.to_string(), course.to_string(), queued, held)),
            };
            for lane in queue.lanes.iter().filter(|lane| named.contains(&lane.root)) {
                count(&lane.root, &lane.course, lane.writes.len(), 0);
            }
            for hold in queue.held.iter().filter(|hold| named.contains(&hold.root)) {
                count(&hold.root, &hold.course, 0, hold.writes.len());
            }
            queue.lanes.retain(|lane| !named.contains(&lane.root));
            queue.held.retain(|hold| !named.contains(&hold.root));
            self.open_holds().retain(|hold| !named.contains(&hold.root));
            classes
        });
        {
            let mut state = self.grades_state();
            state
                .lanes
                .retain(|lane| !(lane.dropped || named.contains(&lane.root)));
            self.grades.changed.notify_all();
        }
        for (root, course, queued, held) in classes {
            self.log.log(
                Level::Warn,
                "grades",
                &format!(
                    "dropped {queued} queued and {held} held grades of {course} in {root}: the library left the settings"
                ),
            );
            self.announce_grades(&root, &course, (0, None));
        }
        if !kept.is_empty() {
            self.wake_lanes();
        }
    }

    /// Gives the lanes of the libraries `names` back, which a save had marked as dropped.
    fn give_back(&self, names: &HashSet<String>) {
        let mut state = self.grades_state();
        for lane in (state.lanes.iter_mut()).filter(|lane| names.contains(&lane.root)) {
            lane.dropped = false;
        }
        state.unlisted.extend(names.iter().cloned());
        self.grades.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_is_marked_as_dropped_whatever_the_trailing_separator_of_either_name() {
        let grades = Grades::new([Duration::ZERO; 3], &Queue::default());
        {
            let mut state = grades.state.lock().unwrap();
            state.lanes.push(LaneRt::new(1, "/lib/a", "Bio"));
            state.lanes.push(LaneRt::new(2, "/lib/a/", "Chem"));
            state.lanes.push(LaneRt::new(3, "/lib/b", "Bio"));
        }
        grades.library_removed("/lib/a/");
        let state = grades.state.lock().unwrap();
        let dropped: Vec<bool> = state.lanes.iter().map(|lane| lane.dropped).collect();
        assert_eq!(dropped, [true, true, false]);
    }
}
