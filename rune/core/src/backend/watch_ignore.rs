//! The window in which a library's folder watch is not believed: Core's own file moves (an import,
//! a Replace, a rename, a New lecture, an auto-name) make reports of their own, and none of them is
//! a new file to digest.
//!
//! # One window for each library
//!
//! [`WatchIgnore`] keeps the state of each library's window in a map behind a lock of its own.
//! Nothing else is held with it and it is held for one read or one write of the map, never while
//! the disk, the hub or the sink is asked. A call that may move files opens a [`Window`] when it
//! begins, and the library is inside a window for as long as the call goes on, however long that
//! is. When the call ends the window is renewed: the library stays inside it for
//! [`Timings::watch_ignore`](crate::Timings::watch_ignore) from the call's end, so the reports of a
//! long call's last moves are covered too. A report inside the window starts no auto-update: the
//! tap of the sink asks [`WatchIgnore::is_open`] when the report arrives, not when the follow-up
//! thread gets to it, which may be much later.
//!
//! A call that can have moved nothing gives its window back ([`Window::lift`]): it is closed at the
//! call's end and renews nothing. A call that ended in an error after the worker was asked has not
//! shown that, so it renews. A window another call has open, or has renewed, stays.
//!
//! A library is known by the names the call gives: the one it was asked with and, when the disk
//! says it is another, its resolved path, so a report that names the library by either is inside
//! the window. The reader looks a name up as it is and asks the disk nothing.
//!
//! The report still reaches the app's sink inside the window: it only starts no auto-update. The
//! app refreshes what it shows from it, and the titles Core keeps are dropped by it, so dropping it
//! would leave a rename's old title in the cache and a file added by someone else within the
//! window unseen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What one library's window is made of.
#[derive(Default)]
struct Mark {
    /// How many calls that may move files are in progress in the library.
    open: usize,
    /// The latest moment to which a call that ended has renewed the window.
    renewed: Option<Instant>,
}

/// The window of each library.
pub(super) struct WatchIgnore {
    span: Duration,
    marks: Mutex<HashMap<PathBuf, Mark>>,
}

impl WatchIgnore {
    pub(super) fn new(span: Duration) -> Arc<WatchIgnore> {
        Arc::new(WatchIgnore {
            span,
            marks: Mutex::new(HashMap::new()),
        })
    }

    fn map(&self) -> MutexGuard<'_, HashMap<PathBuf, Mark>> {
        self.marks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens a window for the library known by `names`, until the value is dropped or lifted.
    pub(super) fn open(self: &Arc<Self>, names: Vec<PathBuf>) -> Window {
        let mut map = self.map();
        for name in &names {
            map.entry(name.clone()).or_default().open += 1;
        }
        drop(map);
        Window {
            ignore: self.clone(),
            names,
            lifted: false,
        }
    }

    /// The end of a call: its window is closed, and renewed unless the call moved nothing.
    fn close(&self, names: &[PathBuf], renew: bool) {
        let now = Instant::now();
        let until = now + self.span;
        let mut map = self.map();
        for name in names {
            let Some(mark) = map.get_mut(name) else {
                continue;
            };
            mark.open = mark.open.saturating_sub(1);
            if renew && !mark.renewed.is_some_and(|renewed| renewed >= until) {
                mark.renewed = Some(until);
            }
        }
        // The map keeps no more than the libraries that are inside a window.
        map.retain(|_, mark| mark.open > 0 || mark.renewed.is_some_and(|renewed| renewed > now));
    }

    #[cfg(test)]
    fn renewed(&self, root: &Path) -> Option<Instant> {
        self.map().get(root).and_then(|mark| mark.renewed)
    }

    /// Whether the library named `root` is inside a window now.
    pub(super) fn is_open(&self, root: &Path) -> bool {
        self.map().get(root).is_some_and(|mark| {
            mark.open > 0 || mark.renewed.is_some_and(|renewed| renewed > Instant::now())
        })
    }
}

/// A window a call opened. Dropped, it is renewed from that moment; [`Window::lift`] gives it back
/// instead.
pub(crate) struct Window {
    ignore: Arc<WatchIgnore>,
    names: Vec<PathBuf>,
    lifted: bool,
}

impl Window {
    /// Gives the window back: the call can have moved nothing, so it is closed with nothing renewed.
    pub(crate) fn lift(mut self) {
        self.lifted = true;
        self.ignore.close(&self.names, false);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.lifted {
            self.ignore.close(&self.names, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPAN: Duration = Duration::from_secs(3600);

    fn lib() -> PathBuf {
        PathBuf::from("/lib")
    }

    #[test]
    fn a_window_is_open_from_the_call_and_given_back_when_nothing_moved() {
        let ignore = WatchIgnore::new(SPAN);
        assert!(!ignore.is_open(&lib()));
        let window = ignore.open(vec![lib()]);
        assert!(ignore.is_open(&lib()));
        window.lift();
        assert!(!ignore.is_open(&lib()), "its own window is taken back");
    }

    #[test]
    fn a_call_that_moved_nothing_never_takes_back_the_window_of_another() {
        let ignore = WatchIgnore::new(SPAN);
        let first = ignore.open(vec![lib()]);
        let second = ignore.open(vec![lib()]);
        first.lift();
        assert!(
            ignore.is_open(&lib()),
            "the call that is still going on keeps its window"
        );
        second.lift();
        assert!(!ignore.is_open(&lib()), "nothing is left of either");
    }

    #[test]
    fn a_call_that_moved_nothing_leaves_what_a_call_that_ended_renewed() {
        let ignore = WatchIgnore::new(SPAN);
        let earlier = ignore.open(vec![lib()]);
        let later = ignore.open(vec![lib()]);
        drop(earlier);
        later.lift();
        assert!(
            ignore.is_open(&lib()),
            "the moves of the call that ended are still being reported"
        );
    }

    #[test]
    fn a_window_stays_open_as_long_as_its_call_goes_on_and_is_renewed_when_it_ends() {
        // A span that has run out at once: only the call keeps the library inside the window.
        let ignore = WatchIgnore::new(Duration::ZERO);
        let window = ignore.open(vec![lib()]);
        assert!(ignore.is_open(&lib()), "a call longer than the span");
        drop(window);
        assert!(
            !ignore.is_open(&lib()),
            "the span after the call has run out"
        );
        let ignore = WatchIgnore::new(SPAN);
        let window = ignore.open(vec![lib()]);
        assert_eq!(ignore.renewed(&lib()), None);
        drop(window);
        assert!(ignore.renewed(&lib()).unwrap() > Instant::now());
        assert!(ignore.is_open(&lib()));
        assert!(!ignore.is_open(Path::new("/other")));
    }

    #[test]
    fn both_names_of_a_library_share_the_window() {
        let ignore = WatchIgnore::new(SPAN);
        let window = ignore.open(vec![lib(), PathBuf::from("/real/lib")]);
        assert!(ignore.is_open(Path::new("/real/lib")));
        assert!(ignore.is_open(&lib()));
        window.lift();
        assert!(!ignore.is_open(Path::new("/real/lib")));
    }
}
