//! The caches Core keeps besides the settings (which [`crate::SettingsStore`] keeps) and the
//! sign-in answers (which [`crate::AuthCache`] keeps): the git email of each library and the
//! titles of digests.
//!
//! Each cache sits behind a lock of its own and is dropped whole when it goes stale; no entry is
//! ever dropped on its own. Every drop is counted, and a value is kept only if no drop happened
//! since its reading began: a read that was under way when the drop came gives its caller what it
//! read and keeps nothing. No lock is held while a value is read (a `git` call, a file).
//!
//! # Lock order
//!
//! A value is put in under the cache's lock, and that is where the cache asks whether it may be
//! kept (`keep`). For the digest titles the answer is the folder watch's: whether the library's
//! watch runs, which takes the watch's own locks (its slot, then one run's gate). So the order is
//! always **the titles' lock, then the watch's locks**, and nothing takes them the other way
//! round: the watch drops the titles (when it ends, and for the events it sees) with none of its
//! own locks held, and a save drops them after it has moved the watch, with none held.

use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::ApiError;
use crate::events::{CoreEvent, EventSink, SyncState};
use crate::git::Git;
use crate::library_paths::git_user_dirname;

/// Values by key that are dropped whole.
pub(crate) struct Dropped<K, V> {
    state: Mutex<State<K, V>>,
}

struct State<K, V> {
    /// How many times the cache was dropped.
    drops: u64,
    map: HashMap<K, V>,
}

impl<K: Hash + Eq + Clone, V: Clone> Dropped<K, V> {
    pub(crate) fn new() -> Self {
        Dropped {
            state: Mutex::new(State {
                drops: 0,
                map: HashMap::new(),
            }),
        }
    }

    /// The value kept for `key`, or what `read` gives. A value is kept when `read` succeeded, no
    /// drop came while it ran, and `keep` said yes both before the read and when the value is put
    /// in. The second answer is taken under the cache's lock, so it is the one that holds when the
    /// value is in: a reason to keep nothing that comes up after the read began (the watch that
    /// would notice a change ended) is seen, and one that comes before the read began (the watch
    /// was not running yet, so a change made before it was listening went unreported) is too. A
    /// failed read is an error and is kept nowhere. `keep` must not call into this cache.
    pub(crate) fn get_or_read<E>(
        &self,
        key: &K,
        keep: impl Fn() -> bool,
        read: impl FnOnce() -> Result<V, E>,
    ) -> Result<V, E> {
        let seen = {
            let state = self.state();
            if let Some(value) = state.map.get(key) {
                return Ok(value.clone());
            }
            state.drops
        };
        let may_keep = keep();
        let value = read()?;
        if may_keep {
            let mut state = self.state();
            if state.drops == seen && keep() {
                state.map.insert(key.clone(), value.clone());
            }
        }
        Ok(value)
    }

    /// Forgets everything. A read that began before this call keeps nothing.
    pub(crate) fn drop_all(&self) {
        let mut state = self.state();
        state.drops += 1;
        state.map.clear();
    }

    /// How many values are kept.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state().map.len()
    }

    fn state(&self) -> MutexGuard<'_, State<K, V>> {
        // Nothing of a caller's runs while the lock is held, so a panic can't leave a half-made
        // change in it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The name of each library's folder in `.arbor/users/`, which is git's `user.email` for the
/// library. Asking git takes a process, and every chat thread and reading-state call needs it.
///
/// Dropped when the active library is switched and when any save of the settings lands; a change
/// made outside the app shows after the next of those or a restart. A failed `git` is an error
/// and is not kept; the `arbor@localhost` that stands in when git has no email is an answer, and
/// is.
pub(crate) struct GitEmails {
    names: Dropped<PathBuf, String>,
}

impl GitEmails {
    pub(crate) fn new() -> Self {
        GitEmails {
            names: Dropped::new(),
        }
    }

    pub(crate) fn dirname(&self, git: &Git, root: &Path) -> Result<String, ApiError> {
        self.names
            .get_or_read(&root.to_path_buf(), || true, || git_user_dirname(git, root))
    }

    pub(crate) fn drop_all(&self) {
        self.names.drop_all();
    }
}

/// The title of each digest read so far: the first heading of the file, or `None` when it has
/// none. Dropped when files change, when a job commits, when a sync finishes and when the active
/// library is switched.
///
/// A file that changes under a library nobody watches goes unnoticed, so [`DigestTitles::title`]
/// keeps nothing for one, and each listing reads the files. A title is never served for a library
/// that is not watched, except the one just read.
pub(crate) struct DigestTitles {
    titles: Dropped<PathBuf, Option<String>>,
}

impl DigestTitles {
    pub(crate) fn new() -> Self {
        DigestTitles {
            titles: Dropped::new(),
        }
    }

    /// The title of the digest file `path`, read through the cache. `keep` says whether anything
    /// would notice a change to the file: whether the folder watch of its library runs. It is
    /// asked before the read and again when the title is put in, under the cache's lock (see the
    /// module's text for the order of the locks). A file that can't be read has no title, as in
    /// v0.6.3.
    pub(crate) fn title(&self, path: &Path, keep: impl Fn() -> bool) -> Option<String> {
        let read = || -> Result<Option<String>, std::convert::Infallible> {
            Ok(std::fs::read_to_string(path)
                .ok()
                .and_then(|text| markdown_title(&text)))
        };
        match self.titles.get_or_read(&path.to_path_buf(), keep, read) {
            Ok(title) => title,
            Err(never) => match never {},
        }
    }

    pub(crate) fn drop_all(&self) {
        self.titles.drop_all();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.titles.len()
    }
}

/// The text of a digest's first heading: its first line that is not blank or a comment, when that
/// line is `# <title>`. Any other first line gives none.
pub fn markdown_title(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }
        return trimmed
            .strip_prefix("# ")
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string);
    }
    None
}

/// Whether the window, told of `event`, may read digest titles that the event makes stale: a job
/// ended (it may have committed), a library's files changed, a sync ended (it may have pulled
/// files), sources were renamed by auto-naming. A sync that has only begun or is waiting changes
/// nothing yet.
pub(crate) fn makes_titles_stale(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::JobFinished { .. } | CoreEvent::FilesChanged { .. } => true,
        CoreEvent::SyncState(row) => matches!(row.state, SyncState::Idle | SyncState::Conflict),
        // Sources that were moved are the library's files too.
        CoreEvent::AutoNamed { moves, .. } => !moves.is_empty(),
        _ => false,
    }
}

/// The sink Core's parts send to: it drops the digest titles first when the event makes them
/// stale, and then passes the event on, so the window never reads the old titles back after it
/// was told they changed.
pub(crate) struct DropTitlesFirst {
    next: Arc<dyn EventSink>,
    titles: Arc<DigestTitles>,
}

impl DropTitlesFirst {
    pub(crate) fn new(next: Arc<dyn EventSink>, titles: Arc<DigestTitles>) -> Self {
        DropTitlesFirst { next, titles }
    }
}

impl EventSink for DropTitlesFirst {
    fn send(&self, event: CoreEvent) {
        if makes_titles_stale(&event) {
            self.titles.drop_all();
        }
        self.next.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;
    use std::sync::Barrier;

    #[test]
    fn auto_naming_makes_the_titles_stale_when_it_moved_a_source_and_not_when_it_only_failed() {
        let event = |moves: Vec<(PathBuf, PathBuf)>, failures: Vec<String>| CoreEvent::AutoNamed {
            root: PathBuf::from("/library"),
            moves,
            failures,
        };
        let moved = || vec![(PathBuf::from("Bio/a-2.pdf"), PathBuf::from("Bio/Cells.pdf"))];
        assert!(makes_titles_stale(&event(moved(), vec![])));
        assert!(makes_titles_stale(&event(
            moved(),
            vec!["one failed".into()]
        )));
        assert!(!makes_titles_stale(&event(
            vec![],
            vec!["one failed".into()]
        )));
    }

    #[test]
    fn a_value_is_kept_and_read_once() {
        let cache: Dropped<&str, u32> = Dropped::new();
        let mut reads = 0;
        for _ in 0..3 {
            let got = cache.get_or_read::<()>(
                &"a",
                || true,
                || {
                    reads += 1;
                    Ok(7)
                },
            );
            assert_eq!(got, Ok(7));
        }
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_failed_read_is_an_error_and_is_not_kept() {
        let cache: Dropped<&str, u32> = Dropped::new();
        assert_eq!(
            cache.get_or_read(&"a", || true, || Err("boom")),
            Err("boom")
        );
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.get_or_read::<&str>(&"a", || true, || Ok(1)), Ok(1));
    }

    #[test]
    fn a_value_is_not_kept_when_nothing_would_notice_a_change() {
        let cache: Dropped<&str, u32> = Dropped::new();
        assert_eq!(cache.get_or_read::<()>(&"a", || false, || Ok(1)), Ok(1));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn whether_to_keep_is_asked_when_the_value_is_put_in() {
        // The watch of the library ends while the file is read: what was read is given to the
        // caller and kept nowhere.
        let cache: Dropped<&str, u32> = Dropped::new();
        let watched = AtomicBool::new(true);
        let got = cache.get_or_read::<()>(
            &"a",
            || watched.load(Ordering::SeqCst),
            || {
                watched.store(false, Ordering::SeqCst);
                Ok(1)
            },
        );
        assert_eq!(got, Ok(1));
        assert_eq!(
            cache.len(),
            0,
            "a value was kept for a library nobody watches"
        );
    }

    #[test]
    fn nothing_is_kept_when_the_watch_was_not_running_as_the_read_began() {
        // The watch comes up while the file is read: a change made before it was listening was
        // never reported, so what was read may already be old.
        let cache: Dropped<&str, u32> = Dropped::new();
        let watched = AtomicBool::new(false);
        let got = cache.get_or_read::<()>(
            &"a",
            || watched.load(Ordering::SeqCst),
            || {
                watched.store(true, Ordering::SeqCst);
                Ok(1)
            },
        );
        assert_eq!(got, Ok(1));
        assert_eq!(
            cache.len(),
            0,
            "a value read before the watch was running was kept"
        );
    }

    #[test]
    fn a_value_found_in_the_cache_is_given_without_asking_whether_to_keep_it() {
        let cache: Dropped<&str, u32> = Dropped::new();
        assert_eq!(cache.get_or_read::<()>(&"a", || true, || Ok(1)), Ok(1));
        let got = cache.get_or_read::<()>(&"a", || panic!("asked"), || panic!("read"));
        assert_eq!(got, Ok(1));
    }

    #[test]
    fn a_read_that_a_drop_overtook_keeps_nothing() {
        let cache = Arc::new(Dropped::<&str, u32>::new());
        let (reading_tx, reading_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        let reader = {
            let cache = cache.clone();
            std::thread::spawn(move || {
                cache.get_or_read::<()>(
                    &"a",
                    || true,
                    || {
                        reading_tx.send(()).unwrap();
                        go_rx.recv().unwrap();
                        Ok(1)
                    },
                )
            })
        };
        reading_rx.recv().unwrap();
        // The drop comes while the read is open.
        cache.drop_all();
        go_tx.send(()).unwrap();
        // The reader still gets what it read.
        assert_eq!(reader.join().unwrap(), Ok(1));
        assert_eq!(cache.len(), 0, "the value read before the drop was kept");
    }

    #[test]
    fn a_drop_that_comes_before_the_read_began_leaves_the_value_kept() {
        let cache: Dropped<&str, u32> = Dropped::new();
        cache.drop_all();
        assert_eq!(cache.get_or_read::<()>(&"a", || true, || Ok(1)), Ok(1));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn reads_of_other_keys_and_a_drop_at_once_never_keep_a_stale_value() {
        // Many readers and droppers; whatever the interleaving, a value kept at the end was read
        // after the last drop that was counted before the keep.
        let cache = Arc::new(Dropped::<u32, u32>::new());
        let start = Arc::new(Barrier::new(5));
        let mut threads = Vec::new();
        for n in 0..4u32 {
            let (cache, start) = (cache.clone(), start.clone());
            threads.push(std::thread::spawn(move || {
                start.wait();
                for i in 0..200 {
                    let _ = cache.get_or_read::<()>(&(n * 1000 + i), || true, || Ok(i));
                }
            }));
        }
        let dropper = {
            let (cache, start) = (cache.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..50 {
                    cache.drop_all();
                }
            })
        };
        for t in threads {
            t.join().unwrap();
        }
        dropper.join().unwrap();
    }

    #[test]
    fn the_title_is_the_first_heading_unless_something_else_comes_first() {
        let cases: [(&str, Option<&str>); 9] = [
            (
                "<!-- arbor-pages:1-4 -->\n# Glycolysis net yield\n## Overview\nNotes.\n",
                Some("Glycolysis net yield"),
            ),
            ("# Intro\n", Some("Intro")),
            ("\n\n  # Spaced  \n", Some("Spaced")),
            ("Notes first\n# Late heading\n", None),
            ("## Not a first-level heading\n", None),
            ("#NoSpace\n", None),
            ("# \n", None),
            ("", None),
            ("<!-- only a comment -->\n", None),
        ];
        for (text, want) in cases {
            assert_eq!(markdown_title(text).as_deref(), want, "{text:?}");
        }
    }

    #[test]
    fn titles_are_dropped_by_the_events_that_make_them_stale_and_by_no_other() {
        use crate::events::{
            JobId, JobStart, JobStatus, JobTrigger, SyncStateRow, ThreadId, UpdatePlan,
        };
        let root = PathBuf::from("/lib");
        let job = JobStart {
            job: JobId::from("j"),
            root: root.clone(),
            course: None,
            kind: "update".into(),
            trigger: JobTrigger::Manual,
        };
        let sync = |state| {
            CoreEvent::SyncState(SyncStateRow {
                root: root.clone(),
                state,
                running: 0,
            })
        };
        let drops: Vec<(&str, CoreEvent, bool)> = vec![
            (
                "job finished",
                CoreEvent::JobFinished {
                    job: JobId::from("j"),
                    status: JobStatus::Failed,
                    summary: String::new(),
                    operation: "update".into(),
                    root: root.clone(),
                    course: None,
                },
                true,
            ),
            (
                "files changed",
                CoreEvent::FilesChanged { root: root.clone() },
                true,
            ),
            ("sync idle", sync(SyncState::Idle), true),
            ("sync conflict", sync(SyncState::Conflict), true),
            ("sync syncing", sync(SyncState::Syncing), false),
            ("sync queued", sync(SyncState::Queued), false),
            ("job queued", CoreEvent::JobQueued(job.clone()), false),
            ("job started", CoreEvent::JobStarted(job), false),
            (
                "sync warning",
                CoreEvent::SyncWarning {
                    root: root.clone(),
                    message: "m".into(),
                },
                false,
            ),
            (
                "watch error",
                CoreEvent::WatchError {
                    root: root.clone(),
                    message: "m".into(),
                },
                false,
            ),
            (
                "chat delta",
                CoreEvent::ChatDelta {
                    thread: ThreadId::from("t"),
                    text: "x".into(),
                },
                false,
            ),
            (
                "auth changed",
                CoreEvent::AuthChanged {
                    provider: "claude".into(),
                },
                false,
            ),
            (
                "review needed",
                CoreEvent::ReviewNeeded {
                    root: root.clone(),
                    course: "c".into(),
                    plan: UpdatePlan::default(),
                },
                false,
            ),
            (
                "grade dropped",
                CoreEvent::GradeDropped {
                    message: "m".into(),
                },
                false,
            ),
        ];
        struct Nobody;
        impl EventSink for Nobody {
            fn send(&self, _: CoreEvent) {}
        }
        for (name, event, drops_titles) in drops {
            let titles = Arc::new(DigestTitles::new());
            let layer = DropTitlesFirst::new(Arc::new(Nobody), titles.clone());
            titles
                .titles
                .get_or_read::<()>(&PathBuf::from("a.md"), || true, || Ok(None))
                .unwrap();
            assert_eq!(titles.len(), 1);
            layer.send(event);
            assert_eq!(titles.len() == 0, drops_titles, "{name}");
        }
    }

    #[test]
    fn the_layer_drops_the_titles_before_it_passes_the_event_on() {
        struct Looks(Arc<DigestTitles>, Mutex<Vec<usize>>);
        impl EventSink for Looks {
            fn send(&self, _: CoreEvent) {
                self.1.lock().unwrap().push(self.0.len());
            }
        }
        let titles = Arc::new(DigestTitles::new());
        let next = Arc::new(Looks(titles.clone(), Mutex::new(Vec::new())));
        let layer = DropTitlesFirst::new(next.clone(), titles.clone());
        titles
            .titles
            .get_or_read::<()>(&PathBuf::from("a.md"), || true, || Ok(None))
            .unwrap();
        layer.send(CoreEvent::FilesChanged {
            root: PathBuf::from("/lib"),
        });
        // Seen from the next sink, the cache was already empty.
        assert_eq!(*next.1.lock().unwrap(), vec![0]);
    }
}
