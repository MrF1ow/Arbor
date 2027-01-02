//! The children that are running, known to the one that ends them.
//!
//! A quit can't wait for the threads that drive the children: after a logout starts it, the
//! process ends within moments, and a thread that was about to kill its child never does. So every
//! child a [`Fleet`] was given at its start is entered here, with the number of its process group
//! (the child leads a session, so the group is the child and everything it started), and the quit
//! sends the signal itself ([`Fleet::close`]) before it returns.
//!
//! # Seen and killed, or never started
//!
//! A start looks at the closed flag, makes the process with no lock held, and enters it. A close
//! sets the flag first and only then takes the lock to signal the entries, so for each child it is
//! one of three: the child was entered before the close looked, and the close kills it (unless it
//! is spared, below); or the close came first and the start is refused before a process is made;
//! or the close came while the process was being made, and the start, which looks at the flag
//! again once it has entered the child, ends the child itself. The lock is held only to enter an
//! entry, take one out or send the signals, never while a process is made, so a start that hangs
//! in the system (an exec from a volume that does not answer) holds up no close and no other
//! child's end.
//!
//! # What is spared
//!
//! A child may be entered as spared: a commit or a sync that is under way, which a quit lets
//! finish rather than cut it short. A close leaves those alone; [`Fleet::kill_all`] does not, and
//! is the last step of a quit that has waited as long as it may. A spared child that is started
//! after the close is refused like any other: no commit or sync begins once the quit is past its
//! grace. One whose process is being made when the close comes is under way already: it is counted
//! from before its start looks at the flag, so [`Fleet::wait_spared_gone`] waits for it though it
//! is not entered yet.
//!
//! The last kill is seen the same three ways, for a child that is spared too: it sets its own flag
//! before it takes the lock, and a start that finds the flag set once it has entered its child, a
//! spared one included, ends that child itself. So a spared child that was being made when the
//! last kill came does not outlive it.
//!
//! # A sequence of calls
//!
//! A commit made of several `git` calls (`git init`, then `git commit`) is cut in the middle by a
//! quit that lets each call finish but refuses the next one: the repository is left with no
//! commit. A [`Sequence`] is taken before the first call, while the fleet is open, and held until
//! the last: it counts as a spared start for the whole time ([`Fleet::wait_spared_gone`] waits for
//! it), and the calls made in it ([`Command::in_sequence`](super::Command::in_sequence)) are
//! spared, and are made after a close too, until the last kill. Nothing else changes: a spared
//! call that is not in a sequence is refused after a close, and so is a sequence that is taken
//! after it.
//!
//! # Entries go before the child is waited for
//!
//! A group's number is only ours while its leader has not been waited for: afterwards it can be
//! given to another process. So an entry is taken out before the leader is waited for
//! ([`super::Group`]), and the fleet signals only numbers that are still entered, with its lock
//! held. A leader that has ended and is not waited for yet is a zombie, which keeps its number.

use std::collections::BTreeMap;
use std::io;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::group::kill_group;

/// How often a close that waits for the fleet's lock looks again.
const LOCK_STEP: Duration = Duration::from_millis(1);

/// The moments of a child's start, for a test that holds one open.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartStage {
    /// Before the start looks at the closed flag: a close can still come first.
    Before,
    /// After the flag was seen open, before the process is made: a close that comes now does not
    /// wait for the start.
    Making,
}

type Hook = Arc<dyn Fn(StartStage) + Send + Sync>;

struct Entry {
    pgid: libc::pid_t,
    spared: bool,
}

struct State {
    next: u64,
    live: BTreeMap<u64, Entry>,
    /// Spared starts that have not entered their child yet, nor given up.
    spared_starts: usize,
}

struct Shared {
    /// Set by the first close, before anything else: nothing new starts from then on.
    closed: AtomicBool,
    /// Set by the last kill, before it takes the lock: a child that is entered after it, spared
    /// or not, is ended by its own start.
    killed_all: AtomicBool,
    state: Mutex<State>,
    /// Rung when an entry is taken out, and when a spared start is over.
    gone: Condvar,
    hook: Mutex<Option<Hook>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The children of one Core. Clones share one set.
#[derive(Clone)]
pub struct Fleet {
    shared: Arc<Shared>,
}

impl Default for Fleet {
    fn default() -> Fleet {
        Fleet::new()
    }
}

/// Why a child was not started.
pub(super) enum StartError {
    /// The fleet is closed.
    Closed,
    /// The system could not make the process.
    Spawn(io::Error),
}

/// A child's entry. Dropping it takes the child out of the fleet.
pub(super) struct Lease {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.shared.lock().live.remove(&self.id);
        self.shared.gone.notify_all();
    }
}

/// A run of spared calls that a quit lets finish together: see the module's text. Clones share
/// the one hold, which ends when the last of them is dropped.
#[derive(Clone)]
pub struct Sequence {
    hold: Arc<SequenceHold>,
}

struct SequenceHold {
    shared: Arc<Shared>,
}

impl Drop for SequenceHold {
    fn drop(&mut self) {
        self.shared.lock().spared_starts -= 1;
        self.shared.gone.notify_all();
    }
}

impl Sequence {
    pub(super) fn fleet(&self) -> Fleet {
        Fleet {
            shared: self.hold.shared.clone(),
        }
    }
}

/// A spared start, from before it looks at the closed flag until its child is entered or it has
/// none.
struct SparedStart<'a>(&'a Shared);

impl<'a> SparedStart<'a> {
    fn new(shared: &'a Shared) -> SparedStart<'a> {
        shared.lock().spared_starts += 1;
        SparedStart(shared)
    }
}

impl Drop for SparedStart<'_> {
    fn drop(&mut self) {
        self.0.lock().spared_starts -= 1;
        self.0.gone.notify_all();
    }
}

impl Fleet {
    pub fn new() -> Fleet {
        Fleet {
            shared: Arc::new(Shared {
                closed: AtomicBool::new(false),
                killed_all: AtomicBool::new(false),
                state: Mutex::new(State {
                    next: 0,
                    live: BTreeMap::new(),
                    spared_starts: 0,
                }),
                gone: Condvar::new(),
                hook: Mutex::new(None),
            }),
        }
    }

    /// Whether a close has come: no child starts any more.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// How many children are entered, and how many of those are spared.
    pub fn counts(&self) -> (usize, usize) {
        let state = self.shared.lock();
        let spared = state.live.values().filter(|e| e.spared).count();
        (state.live.len(), spared)
    }

    /// The process-group numbers entered, for a test that checks what a close did. A test sends
    /// no signal to a number it did not get from the child it started.
    #[doc(hidden)]
    pub fn groups(&self) -> Vec<u32> {
        let state = self.shared.lock();
        state.live.values().map(|e| e.pgid as u32).collect()
    }

    /// Makes `hold` run at the moments of a start (see [`StartStage`]). For a test that holds a
    /// start open.
    #[doc(hidden)]
    pub fn on_start(&self, hold: impl Fn(StartStage) + Send + Sync + 'static) {
        *self.shared.hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hold));
    }

    fn stage(&self, stage: StartStage) {
        let hook = self
            .shared
            .hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(stage);
        }
    }

    /// Begins a sequence of spared calls (see the module's text). `None` when the fleet is closed:
    /// nothing begins once a quit is past its grace.
    pub(crate) fn sequence(&self) -> Option<Sequence> {
        // Counted before the flag is looked at, as a spared start is: a quit that closes the fleet
        // and then waits for the spared either finds the sequence counted, or the sequence finds
        // the flag.
        self.shared.lock().spared_starts += 1;
        let sequence = Sequence {
            hold: Arc::new(SequenceHold {
                shared: self.shared.clone(),
            }),
        };
        // Dropped here when closed, which takes the count back.
        (!self.is_closed()).then_some(sequence)
    }

    /// Makes a child with `spawn` and enters it, `spared` or not. Refused when the fleet is
    /// closed, unless `in_sequence` (a call of a [`Sequence`], which is `spared` too): that one is
    /// refused only after the last kill.
    pub(super) fn start(
        &self,
        spared: bool,
        in_sequence: bool,
        spawn: impl FnOnce() -> io::Result<Child>,
    ) -> Result<(Child, Lease), StartError> {
        self.stage(StartStage::Before);
        // Counted before the flag is looked at: a quit that closes the fleet and then waits for
        // the spared either finds this start counted, or this start finds the flag.
        let _under_way = spared.then(|| SparedStart::new(&self.shared));
        let refused = if in_sequence {
            self.shared.killed_all.load(Ordering::SeqCst)
        } else {
            self.is_closed()
        };
        if refused {
            return Err(StartError::Closed);
        }
        self.stage(StartStage::Making);
        let child = spawn().map_err(StartError::Spawn)?;
        let pgid = child.id() as libc::pid_t;
        let id = {
            let mut state = self.shared.lock();
            let id = state.next;
            state.next += 1;
            state.live.insert(id, Entry { pgid, spared });
            id
        };
        let killed_all = self.shared.killed_all.load(Ordering::SeqCst);
        if killed_all || (self.is_closed() && !spared) {
            // A close, or the last kill, that came while the process was being made set its flag
            // before it looked at the entries: either it saw this one, or this sees the flag. The
            // child is not waited for yet, so its group number is still its own.
            kill_group(pgid);
        }
        Ok((
            child,
            Lease {
                shared: self.shared.clone(),
                id,
            },
        ))
    }

    /// Closes the fleet and kills every child that is not spared, within `limit`: the closed flag
    /// is set first, then the lock is waited for up to `limit`. True when the children were
    /// killed here; false when the lock was not free in time (it is held only for an entry or a
    /// pass of signals, so only a thread that is stalled in the middle of one holds it), in which
    /// case a child that is entered later is still ended by its own start.
    pub fn close(&self, limit: Duration) -> bool {
        self.shared.closed.store(true, Ordering::SeqCst);
        let end = Instant::now() + limit;
        loop {
            match self.shared.state.try_lock() {
                Ok(state) => {
                    kill(&state, false);
                    return true;
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    kill(&poisoned.into_inner(), false);
                    return true;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= end {
                        return false;
                    }
                    std::thread::sleep(LOCK_STEP);
                }
            }
        }
    }

    /// Runs `f` with the fleet's lock held. For a test that makes a close find the lock taken.
    #[doc(hidden)]
    pub fn holding_the_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _state = self.shared.lock();
        f()
    }

    /// Kills every child, the spared ones too: the last step of a quit that has waited as long as
    /// it may.
    pub fn kill_all(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.killed_all.store(true, Ordering::SeqCst);
        kill(&self.shared.lock(), true);
    }

    /// Waits until no spared child is entered or being made, or `until`. True when none is.
    pub fn wait_spared_gone(&self, until: Instant) -> bool {
        let mut state = self.shared.lock();
        loop {
            if state.spared_starts == 0 && !state.live.values().any(|e| e.spared) {
                return true;
            }
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self
                .shared
                .gone
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Signals the groups entered in `state`: every one, or those that are not spared.
fn kill(state: &State, spared_too: bool) {
    for entry in state.live.values() {
        if spared_too || !entry.spared {
            kill_group(entry.pgid);
        }
    }
}
