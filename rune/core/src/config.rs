//! What the app hands Core when it starts it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rune_core::dirs::AppDirs;

use crate::clock::Clock;
use crate::events::EventSink;
use crate::secrets::SecretStore;

/// Shows the user a notification (a system banner in the app, a recorder in tests).
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

type MainThreadRunner = dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync;

/// Runs a closure on the UI thread, which dictation needs.
#[derive(Clone)]
pub struct MainThread {
    runner: Arc<MainThreadRunner>,
}

impl MainThread {
    pub fn new(runner: impl Fn(Box<dyn FnOnce() + Send>) + Send + Sync + 'static) -> Self {
        MainThread {
            runner: Arc::new(runner),
        }
    }

    /// Runs each closure at once, on the calling thread. For tests and tools that have no UI
    /// thread.
    pub fn inline() -> Self {
        Self::new(|f| f())
    }

    pub fn run(&self, f: Box<dyn FnOnce() + Send>) {
        (self.runner)(f)
    }
}

/// The handle for running the Python worker. It holds no process yet: the code that starts the
/// worker is added to this type.
#[derive(Clone, Debug, Default)]
pub struct PythonBridge {
    test_home: Option<PathBuf>,
}

impl PythonBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// A bridge for tests: its children get `home` as their `HOME`, never the real one.
    pub fn for_test(home: impl Into<PathBuf>) -> Self {
        PythonBridge {
            test_home: Some(home.into()),
        }
    }

    pub fn test_home(&self) -> Option<&Path> {
        self.test_home.as_deref()
    }
}

/// Core's waits. [`Timings::default`] is what the app runs with; tests use [`Timings::fast`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timings {
    /// How long a change must have been there before the watcher reports it, and the least time
    /// between two reports.
    pub watch_debounce: Duration,
    /// How long a change that was never reported stays pending, then is forgotten (v0.6.3's
    /// `DEBOUNCE * 4` in `watch.rs`).
    pub watch_expiry: Duration,
    /// How long the watch is ignored around Arbor's own file moves (import, Replace, rename, New
    /// lecture, auto-name).
    pub watch_ignore: Duration,
    /// The waits before the first three retries of a failed grade write; later retries wait as
    /// long as the last.
    pub grade_retry: [Duration; 3],
    /// How long Core may spend handling one finished job (deciding the next step and queuing
    /// it) before it gives up on that handling; not a limit on any job's run time.
    pub follow_up_limit: Duration,
    /// The wait before auto-naming tries once more after finding the library busy.
    pub auto_name_retry: Duration,
    /// How often the background refresh asks for the active provider's sign-in status.
    pub auth_refresh: Duration,
    /// The deadline of one `git` call, past which it fails as "git took too long".
    pub git_deadline: Duration,
    /// The longest Core lets its quit steps take; `shutdown` returns within it plus the 2 s the
    /// watcher needs to stop.
    pub quit_ceiling: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        let s = Duration::from_secs;
        Timings {
            watch_debounce: s(3),
            watch_expiry: s(12),
            watch_ignore: s(5),
            grade_retry: [s(1), s(5), s(30)],
            follow_up_limit: s(60),
            auto_name_retry: s(5),
            auth_refresh: s(60),
            git_deadline: s(120),
            quit_ceiling: s(135),
        }
    }
}

impl Timings {
    /// Every wait a hundredth of its default, so a test that waits on one takes milliseconds.
    pub fn fast() -> Self {
        let d = Timings::default();
        let shrink = |t: Duration| t / 100;
        Timings {
            watch_debounce: shrink(d.watch_debounce),
            watch_expiry: shrink(d.watch_expiry),
            watch_ignore: shrink(d.watch_ignore),
            grade_retry: d.grade_retry.map(shrink),
            follow_up_limit: shrink(d.follow_up_limit),
            auto_name_retry: shrink(d.auto_name_retry),
            auth_refresh: shrink(d.auth_refresh),
            git_deadline: shrink(d.git_deadline),
            quit_ceiling: shrink(d.quit_ceiling),
        }
    }
}

/// Everything Core needs from the app.
pub struct CoreConfig {
    /// Where Core's files go. Core never looks for a home folder itself.
    pub dirs: AppDirs,
    pub secrets: Arc<dyn SecretStore>,
    pub sink: Arc<dyn EventSink>,
    pub notifier: Arc<dyn Notifier>,
    pub main: MainThread,
    pub python: PythonBridge,
    /// How long a quit waits for jobs and chats before it saves and stops them.
    pub quit_grace: Duration,
    pub timings: Timings,
    pub clock: Arc<dyn Clock>,
    /// True in tests and the golden tool: no API key reaches a provider and the two remote API
    /// hosts are refused. False in the app.
    pub block_remote_api: bool,
}
