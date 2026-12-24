//! At most three one-shot worker processes at once, as v0.6.3 allowed.
//!
//! A call that finds all three taken waits for one, and that wait is not part of its deadline:
//! the deadline starts when its own process does. A call that waits a long time for a slot is
//! then not cut short by it, as in v0.6.3.

use std::sync::{Condvar, Mutex, MutexGuard};

/// How many one-shot worker processes may run at once.
pub const MAX_ONE_SHOT: usize = 3;

#[derive(Default)]
struct State {
    active: usize,
    waiting: usize,
    high_water: usize,
}

/// The slots, shared by every call through one bridge.
pub struct Slots {
    max: usize,
    state: Mutex<State>,
    freed: Condvar,
}

/// A taken slot, given back when dropped.
pub struct Slot<'a>(&'a Slots);

/// How the slots stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotCounts {
    pub active: usize,
    pub waiting: usize,
    /// The most that were ever taken at once.
    pub high_water: usize,
}

impl Slots {
    pub fn new(max: usize) -> Slots {
        Slots {
            max,
            state: Mutex::new(State::default()),
            freed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a free slot and takes it.
    pub fn acquire(&self) -> Slot<'_> {
        let mut state = self.lock();
        state.waiting += 1;
        while state.active >= self.max {
            state = self.freed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.waiting -= 1;
        state.active += 1;
        state.high_water = state.high_water.max(state.active);
        Slot(self)
    }

    pub fn counts(&self) -> SlotCounts {
        let state = self.lock();
        SlotCounts {
            active: state.active,
            waiting: state.waiting,
            high_water: state.high_water,
        }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.active = state.active.saturating_sub(1);
        self.0.freed.notify_one();
    }
}
