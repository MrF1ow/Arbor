//! The events Core has sent and the window hasn't drawn yet.
//!
//! Core can run for a long time with nobody drawing (the window is behind another, or gone), so
//! the queue between them must not grow without bound. [`EventBacklog`] is the sink Core sends to
//! and the app drains once per frame:
//!
//! - Progress lines are kept to [`MAX_PROGRESS_LINES`] per job, the oldest dropped first. Lines
//!   that belong to no job are counted per library instead.
//! - The undelivered `ChatDelta`s of one thread are joined into one, which keeps the place of the
//!   first. A delta never joins one that a later event of the same thread (`ChatRetrieved`,
//!   `ChatDone`, `ChatFailed`) has passed, so the order within a thread holds.
//! - Every other event is kept.
//!
//! There is no timing condition: the same holds whether the window drew a moment ago or never.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use crate::events::{CoreEvent, EventSink, JobId, ThreadId};

pub const MAX_PROGRESS_LINES: usize = 5_000;

#[derive(Default)]
pub struct EventBacklog {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    closed: bool,
    next: u64,
    /// Undelivered events, in the order they were sent.
    events: BTreeMap<u64, CoreEvent>,
    progress: HashMap<ProgressKey, VecDeque<u64>>,
    /// Where each thread's open (still joinable) delta sits.
    open_deltas: HashMap<ThreadId, u64>,
}

#[derive(PartialEq, Eq, Hash)]
enum ProgressKey {
    Job(JobId),
    Library(PathBuf),
}

impl EventBacklog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything not yet delivered, in order. The backlog is empty afterwards.
    pub fn drain(&self) -> Vec<CoreEvent> {
        let mut state = self.state();
        state.progress.clear();
        state.open_deltas.clear();
        std::mem::take(&mut state.events).into_values().collect()
    }

    /// The window is gone: drop what is queued, and every event sent from now on, without a word.
    pub fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.events.clear();
        state.progress.clear();
        state.open_deltas.clear();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State {
    fn push(&mut self, ev: CoreEvent) -> u64 {
        let seq = self.next;
        self.next += 1;
        self.events.insert(seq, ev);
        seq
    }

    fn push_progress(&mut self, key: ProgressKey, ev: CoreEvent) {
        let seq = self.push(ev);
        let lines = self.progress.entry(key).or_default();
        lines.push_back(seq);
        if lines.len() > MAX_PROGRESS_LINES {
            if let Some(oldest) = lines.pop_front() {
                self.events.remove(&oldest);
            }
        }
    }

    fn push_delta(&mut self, thread: ThreadId, text: String) {
        if let Some(CoreEvent::ChatDelta { text: joined, .. }) = self
            .open_deltas
            .get(&thread)
            .and_then(|seq| self.events.get_mut(seq))
        {
            joined.push_str(&text);
            return;
        }
        let seq = self.push(CoreEvent::ChatDelta {
            thread: thread.clone(),
            text,
        });
        self.open_deltas.insert(thread, seq);
    }
}

impl EventSink for EventBacklog {
    fn send(&self, ev: CoreEvent) {
        let mut state = self.state();
        if state.closed {
            return;
        }
        match ev {
            CoreEvent::Progress { job, root, line } => {
                let key = match &job {
                    Some(job) => ProgressKey::Job(job.clone()),
                    None => ProgressKey::Library(root.clone()),
                };
                state.push_progress(key, CoreEvent::Progress { job, root, line });
            }
            CoreEvent::ChatDelta { thread, text } => state.push_delta(thread, text),
            CoreEvent::ChatRetrieved { ref thread }
            | CoreEvent::ChatDone { ref thread, .. }
            | CoreEvent::ChatFailed { ref thread, .. } => {
                state.open_deltas.remove(thread);
                state.push(ev);
            }
            other => {
                state.push(other);
            }
        }
    }
}
