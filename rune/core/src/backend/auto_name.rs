//! When a library asks to have its sources named after their lectures: the state behind that one
//! decision, with no thread, no clock and no call of its own, so the rules can be read and tested on
//! their own. The follow-up thread ([`super::follow_up`]) feeds it what happened and does what it
//! answers.
//!
//! A library is asked for a name pass
//!
//! * once, the first time it is the active library (at start, or at the switch that makes it so);
//! * each time it goes from busy (a job running, or a sync that is not idle) to idle after a job
//!   ran in it. Only a job arms that: a library command's own busy period and a sync's say
//!   nothing, so a call never asks for the next one;
//! * once more after the pause [`Names::new`] is given, when the call was refused because the
//!   library was busy. The retry's own refusal is not retried.
//!
//! A call that is out is never doubled: an edge that comes while it is out asks once more when it
//! returns. A call the library kept out (a job, a sync or a conflict held it, which the call says
//! itself) asks again at the first end of a sync hold, since no job ends that.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::events::SyncState;

/// A call to make: the library and whether a refusal that says the library is busy is tried once
/// more after the pause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Call {
    pub(super) root: PathBuf,
    pub(super) retry_if_busy: bool,
}

/// How a call ended, as the state needs to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Done {
    /// The library took the call (it may have named nothing), or it was never made: a viewer.
    Ran,
    /// A job, a sync or a conflict kept the call out.
    KeptOut,
    /// The call was refused because the library was busy.
    Busy,
}

#[derive(Default)]
struct Library {
    /// The name the settings or the first event gave: what a call and its events name. A library
    /// is known by that name alone: the disk is not asked, so two names of one folder are two
    /// libraries here (a second call that finds nothing is the whole cost, and a call is never
    /// doubled within one name).
    root: PathBuf,
    asked_at_start: bool,
    /// A job has run since the last call.
    armed: bool,
    in_flight: bool,
    /// An edge came while the call was out.
    ask_after: bool,
    kept_out: bool,
    /// The last sync state the hub announced for it.
    seen: Option<(SyncState, usize)>,
    retry_at: Option<Instant>,
    /// Whether the call out is the retry.
    retrying: bool,
    /// The library left the settings while its call was out: the entry stays only to remember
    /// that call, which no other may overlap.
    gone: bool,
    /// The call out belongs to an earlier life of the library (it left and came back): its end
    /// frees the library and says nothing about the new one.
    old_out: bool,
}

pub(super) struct Names {
    retry_after: Duration,
    libraries: HashMap<PathBuf, Library>,
}

impl Names {
    pub(super) fn new(retry_after: Duration) -> Names {
        Names {
            retry_after,
            libraries: HashMap::new(),
        }
    }

    fn library(&mut self, root: &Path) -> &mut Library {
        let library = self.libraries.entry(root.to_path_buf()).or_default();
        if library.gone {
            // Back in the settings with the call of its earlier life still out.
            *library = Library {
                root: root.to_path_buf(),
                in_flight: true,
                old_out: true,
                ..Library::default()
            };
        }
        if library.root.as_os_str().is_empty() {
            library.root = root.to_path_buf();
        }
        library
    }

    /// A job started in the library: the next time it goes from busy to idle it asks.
    pub(super) fn job_started(&mut self, root: &Path) {
        self.library(root).armed = true;
    }

    /// The library is the active one. Asks the first time only.
    pub(super) fn active(&mut self, root: &Path) -> Option<Call> {
        let library = self.library(root);
        if library.asked_at_start {
            return None;
        }
        library.asked_at_start = true;
        if library.in_flight {
            // The call of an earlier life is out: this one is made when it returns.
            library.armed = true;
            library.ask_after = true;
            return None;
        }
        Self::start_call(library, true)
    }

    /// The hub announced the library's sync state.
    pub(super) fn sync_state(
        &mut self,
        root: &Path,
        state: SyncState,
        running: usize,
    ) -> Option<Call> {
        let library = self.library(root);
        let before = library
            .seen
            .replace((state, running))
            .unwrap_or((SyncState::Idle, 0));
        let was_busy = before.0 != SyncState::Idle || before.1 > 0;
        if !(was_busy && state == SyncState::Idle && running == 0) {
            return None;
        }
        // The end of a hold: a sync, or a conflict that was resolved. A call that was kept out
        // by one asks again, since no job's end will.
        if before.0 != SyncState::Idle && library.kept_out {
            library.kept_out = false;
            library.armed = true;
        }
        Self::ask_at_idle(library)
    }

    /// The call for `root` ended as `how`. Asks again at once when an edge came while it was out.
    pub(super) fn done(&mut self, root: &Path, how: Done, now: Instant) -> Option<Call> {
        let retry_after = self.retry_after;
        let library = self.libraries.get_mut(root)?;
        if library.gone {
            // The library left while the call was out: nothing of it is kept.
            self.libraries.remove(root);
            return None;
        }
        library.in_flight = false;
        let was_retry = std::mem::take(&mut library.retrying);
        // The end of a call of an earlier life tells nothing about this one.
        let how = if std::mem::take(&mut library.old_out) {
            Done::Ran
        } else {
            how
        };
        match how {
            Done::Ran => {}
            Done::KeptOut => library.kept_out = true,
            Done::Busy => {
                library.kept_out = true;
                if !was_retry {
                    library.retry_at = Some(now + retry_after);
                }
            }
        }
        if std::mem::take(&mut library.ask_after) {
            return Self::ask_at_idle(library);
        }
        None
    }

    /// The calls whose pause is over. A library whose call is out has none.
    pub(super) fn due(&mut self, now: Instant) -> Vec<Call> {
        let mut calls = Vec::new();
        for library in self.libraries.values_mut() {
            if !library.gone && library.retry_at.is_some_and(|at| at <= now) {
                library.retry_at = None;
                if let Some(call) = Self::start_call(library, false) {
                    library.retrying = true;
                    calls.push(call);
                }
            }
        }
        calls
    }

    /// Whether a call is out for any library.
    pub(super) fn in_flight(&self) -> bool {
        self.libraries.values().any(|library| library.in_flight)
    }

    /// When the next pause ends.
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.libraries.values().filter_map(|l| l.retry_at).min()
    }

    /// Whether the library at `root` has a call out that nothing else may overlap.
    #[cfg(test)]
    fn out(&self, root: &Path) -> bool {
        self.libraries.get(root).is_some_and(|l| l.in_flight)
    }

    /// The library is gone from the settings: nothing of it is kept, except that a call that is
    /// out stays out until it returns, so that a library that comes back is not asked beside it.
    pub(super) fn remove(&mut self, root: &Path) {
        match self.libraries.get_mut(root) {
            Some(library) if library.in_flight => {
                library.gone = true;
                library.retry_at = None;
                library.armed = false;
                library.ask_after = false;
            }
            _ => {
                self.libraries.remove(root);
            }
        }
    }

    /// The call for `root` has returned, and the library was not one of the settings' libraries
    /// when it looked. The call is not out any more, whichever way the library went meanwhile:
    ///
    /// * it left and stayed away, or was never listed: nothing of it is kept;
    /// * it left and came back while the call was out: the new life is kept, free of the call of
    ///   the earlier one, and what it asked while that was out is asked now.
    ///
    /// [`Names::remove`] is for a library that leaves the settings, and keeps the call that is out.
    pub(super) fn returned_unlisted(&mut self, root: &Path) -> Option<Call> {
        let library = self.libraries.get_mut(root)?;
        if library.gone || !library.old_out {
            self.libraries.remove(root);
            return None;
        }
        library.in_flight = false;
        library.old_out = false;
        if std::mem::take(&mut library.ask_after) {
            return Self::ask_at_idle(library);
        }
        None
    }

    fn ask_at_idle(library: &mut Library) -> Option<Call> {
        if !library.armed {
            return None;
        }
        if library.in_flight {
            library.ask_after = true;
            return None;
        }
        library.armed = false;
        Self::start_call(library, true)
    }

    fn start_call(library: &mut Library, retry_if_busy: bool) -> Option<Call> {
        if library.in_flight {
            return None;
        }
        library.in_flight = true;
        Some(Call {
            root: library.root.clone(),
            retry_if_busy,
        })
    }

    /// The retry that waits for `root`, for a test of the state.
    #[cfg(test)]
    fn retry_at(&self, root: &Path) -> Option<Instant> {
        self.libraries.get(root).and_then(|l| l.retry_at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAUSE: Duration = Duration::from_secs(5);

    fn lib() -> PathBuf {
        PathBuf::from("/lib")
    }

    fn names() -> Names {
        Names::new(PAUSE)
    }

    fn edge(names: &mut Names, state: SyncState, running: usize) -> Option<Call> {
        names.sync_state(&lib(), state, running)
    }

    fn call(retry_if_busy: bool) -> Call {
        Call {
            root: lib(),
            retry_if_busy,
        }
    }

    #[test]
    fn a_library_asks_once_when_it_first_is_the_active_one() {
        let mut names = names();
        assert_eq!(names.active(&lib()), Some(call(true)));
        names.done(&lib(), Done::Ran, Instant::now());
        assert_eq!(names.active(&lib()), None, "not again");
    }

    #[test]
    fn only_a_job_arms_the_edge_from_busy_to_idle() {
        let mut names = names();
        // A command's own busy period: `{idle, 1}` and then `{idle, 0}`.
        assert_eq!(edge(&mut names, SyncState::Idle, 1), None);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), None);
        // A job.
        names.job_started(&lib());
        assert_eq!(edge(&mut names, SyncState::Idle, 1), None);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
    }

    #[test]
    fn a_call_that_is_out_is_not_doubled_and_an_edge_meanwhile_asks_when_it_returns() {
        let mut names = names();
        names.job_started(&lib());
        edge(&mut names, SyncState::Idle, 1);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
        // A second job runs and ends while the call is out.
        names.job_started(&lib());
        edge(&mut names, SyncState::Idle, 1);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), None);
        assert_eq!(
            names.done(&lib(), Done::Ran, Instant::now()),
            Some(call(true))
        );
        assert_eq!(names.done(&lib(), Done::Ran, Instant::now()), None);
    }

    #[test]
    fn a_busy_refusal_is_tried_once_more_after_the_pause_and_the_retry_is_not_retried() {
        let mut names = names();
        let now = Instant::now();
        names.active(&lib());
        assert_eq!(names.done(&lib(), Done::Busy, now), None);
        assert_eq!(names.retry_at(&lib()), Some(now + PAUSE));
        assert_eq!(names.next_due(), Some(now + PAUSE));
        assert!(names.due(now).is_empty(), "not before the pause is over");
        assert_eq!(names.due(now + PAUSE), vec![call(false)]);
        assert_eq!(names.next_due(), None);
        // The retry is refused too: no third try.
        names.done(&lib(), Done::Busy, now + PAUSE);
        assert_eq!(names.retry_at(&lib()), None);
    }

    #[test]
    fn a_retry_waits_while_a_call_is_out_and_is_then_dropped() {
        let mut names = names();
        let now = Instant::now();
        names.active(&lib());
        names.done(&lib(), Done::Busy, now);
        // An edge starts another call before the pause is over.
        names.job_started(&lib());
        edge(&mut names, SyncState::Idle, 1);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
        assert!(names.due(now + PAUSE).is_empty());
    }

    #[test]
    fn a_call_that_was_kept_out_by_a_sync_asks_again_when_the_hold_ends_and_not_for_a_command() {
        let mut names = names();
        let now = Instant::now();
        names.active(&lib());
        assert_eq!(edge(&mut names, SyncState::Syncing, 0), None);
        names.done(&lib(), Done::KeptOut, now);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
        // Kept out again, by a job this time: a command's busy period is no hold.
        names.done(&lib(), Done::KeptOut, now);
        assert_eq!(edge(&mut names, SyncState::Idle, 1), None);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), None);
        // The end of a hold does ask.
        assert_eq!(edge(&mut names, SyncState::Syncing, 0), None);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
    }

    #[test]
    fn a_library_that_left_the_settings_keeps_nothing() {
        let mut names = names();
        names.active(&lib());
        names.done(&lib(), Done::Busy, Instant::now());
        names.remove(&lib());
        assert_eq!(names.next_due(), None);
        assert_eq!(names.done(&lib(), Done::Ran, Instant::now()), None);
        assert_eq!(names.active(&lib()), Some(call(true)), "as new");
    }

    #[test]
    fn a_library_that_left_and_came_back_is_not_asked_beside_the_call_of_its_earlier_life() {
        let mut names = names();
        assert_eq!(names.active(&lib()), Some(call(true)));
        names.remove(&lib());
        assert!(names.out(&lib()), "the call is still out");
        // Back as the active library: the call that is out is not doubled.
        assert_eq!(names.active(&lib()), None);
        assert!(names.out(&lib()));
        // The old call returns, refused as busy: that says nothing of the new library, which is
        // asked now, and its refusal is not kept to be tried again.
        assert_eq!(
            names.done(&lib(), Done::Busy, Instant::now()),
            Some(call(true))
        );
        assert_eq!(names.retry_at(&lib()), None);
        assert!(names.out(&lib()), "the new call is out");
        assert_eq!(names.done(&lib(), Done::Ran, Instant::now()), None);
        assert!(!names.out(&lib()));
    }

    #[test]
    fn a_library_that_left_twice_while_one_call_was_out_is_asked_once_when_it_returns() {
        let mut names = names();
        names.active(&lib());
        names.remove(&lib());
        assert_eq!(names.active(&lib()), None);
        names.remove(&lib());
        assert_eq!(names.active(&lib()), None);
        assert!(names.out(&lib()));
        assert_eq!(
            names.done(&lib(), Done::Ran, Instant::now()),
            Some(call(true))
        );
        assert_eq!(names.done(&lib(), Done::Ran, Instant::now()), None);
        assert!(!names.out(&lib()));
    }

    #[test]
    fn a_call_that_found_its_library_gone_for_good_frees_it_and_keeps_nothing() {
        let mut names = names();
        assert_eq!(names.active(&lib()), Some(call(true)));
        names.remove(&lib());
        assert!(names.out(&lib()), "the call is still out");
        // The call returns: its library is not listed, and nothing of it is kept.
        assert_eq!(names.returned_unlisted(&lib()), None);
        assert!(!names.out(&lib()));
        assert!(!names.in_flight(), "nothing is out for any library");
        assert_eq!(names.next_due(), None);
        assert_eq!(names.active(&lib()), Some(call(true)), "as new");
    }

    #[test]
    fn a_call_that_found_its_library_gone_after_it_left_twice_frees_it_too() {
        let mut names = names();
        names.active(&lib());
        names.remove(&lib());
        assert_eq!(names.active(&lib()), None);
        names.remove(&lib());
        assert_eq!(names.returned_unlisted(&lib()), None);
        assert!(!names.in_flight());
        assert_eq!(names.active(&lib()), Some(call(true)), "as new");
    }

    #[test]
    fn a_call_that_found_its_library_gone_leaves_the_new_life_of_one_that_came_back_and_asks_what_it_asked_meanwhile(
    ) {
        let mut names = names();
        names.active(&lib());
        names.remove(&lib());
        // Back as the active library while the call of its earlier life is out: not asked beside it.
        assert_eq!(names.active(&lib()), None);
        assert!(names.out(&lib()));
        // The old call returns, its look at the settings having been made while the library was
        // away. The new life is kept, no call of its own is out, and what it asked is asked now.
        assert_eq!(names.returned_unlisted(&lib()), Some(call(true)));
        assert!(names.out(&lib()), "the call it asked for is out");
        // That call returns like any other: nothing of the earlier life is left.
        assert_eq!(names.done(&lib(), Done::Busy, Instant::now()), None);
        assert!(
            names.retry_at(&lib()).is_some(),
            "a refusal is retried as for any call"
        );
        assert!(!names.out(&lib()));
    }

    #[test]
    fn a_call_that_found_its_library_gone_leaves_a_new_life_that_asked_nothing_free_and_armed_as_it_was(
    ) {
        let mut names = names();
        names.active(&lib());
        names.remove(&lib());
        // A job started in the library that came back: nothing was asked while the call was out.
        names.job_started(&lib());
        assert!(names.out(&lib()));
        assert_eq!(names.returned_unlisted(&lib()), None);
        assert!(!names.out(&lib()), "no call is out");
        assert!(!names.in_flight());
        // The new life is kept: its job, ended while nothing is out, asks.
        assert_eq!(edge(&mut names, SyncState::Idle, 1), None);
        assert_eq!(edge(&mut names, SyncState::Idle, 0), Some(call(true)));
    }

    #[test]
    fn a_call_that_found_a_library_that_was_never_listed_frees_it_and_keeps_nothing() {
        let mut names = names();
        // Asked for a library the settings do not list (yet): no removal came first.
        assert_eq!(names.active(&lib()), Some(call(true)));
        assert!(names.out(&lib()));
        assert_eq!(names.returned_unlisted(&lib()), None);
        assert!(!names.out(&lib()));
        assert!(!names.in_flight());
        assert_eq!(names.active(&lib()), Some(call(true)), "as new");
    }

    #[test]
    fn a_library_that_left_with_no_call_out_is_forgotten_at_once() {
        let mut names = names();
        names.active(&lib());
        names.done(&lib(), Done::Ran, Instant::now());
        names.remove(&lib());
        assert!(!names.out(&lib()));
        assert_eq!(
            names.active(&lib()),
            Some(call(true)),
            "as new, with nothing to wait for"
        );
    }
}
