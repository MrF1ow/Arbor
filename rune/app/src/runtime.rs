//! App-side runtime bridges between `arbor-core` and Rune:
//! - `AppNotifier`: `rune-notify` backed `Notifier` with B94 unbundled/denied skip + single log line.
//! - `UiMainThread`: FIFO queue drained on the UI thread in `poll`, waking the window on enqueue.
//! - `AppEventSink`: `EventSink` queue drained on the UI thread in `poll`, waking the window.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arbor_core::clock::SystemClock;
use arbor_core::config::{CoreConfig, MainThread, Notifier, PythonBridge, Timings, QUIT_GRACE};
use arbor_core::events::{CoreEvent, EventSink};
use arbor_core::Core;
use rune::Waker;
use rune_core::dirs::AppDirs;

use crate::keychain::KeychainStore;

pub const APP_QUALIFIER: &str = "com.arbor.app";

/// `EventSink` that buffers `CoreEvent`s and wakes the Rune frame loop.
#[derive(Default)]
pub struct AppEventSink {
    queue: Mutex<VecDeque<CoreEvent>>,
    waker: Mutex<Option<Waker>>,
}

impl AppEventSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn drain(&self) -> Vec<CoreEvent> {
        let Ok(mut guard) = self.queue.lock() else {
            return Vec::new();
        };
        guard.drain(..).collect()
    }

    fn wake(&self) {
        if let Ok(guard) = self.waker.lock() {
            if let Some(waker) = guard.as_ref() {
                (waker)();
            }
        }
    }
}

impl EventSink for AppEventSink {
    fn send(&self, ev: CoreEvent) {
        if let Ok(mut guard) = self.queue.lock() {
            guard.push_back(ev);
        }
        self.wake();
    }
}

/// Queue of `MainThread` closures drained on the UI thread in FIFO order.
#[derive(Default)]
pub struct UiMainThread {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
    waker: Mutex<Option<Waker>>,
}

impl UiMainThread {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn wake(&self) {
        if let Ok(guard) = self.waker.lock() {
            if let Some(waker) = guard.as_ref() {
                (waker)();
            }
        }
    }

    pub fn as_main_thread(self: &Arc<Self>) -> MainThread {
        let this = Arc::clone(self);
        MainThread::new(move |f| {
            if let Ok(mut guard) = this.queue.lock() {
                guard.push_back(f);
            }
            if let Ok(guard) = this.waker.lock() {
                if let Some(waker) = guard.as_ref() {
                    (waker)();
                }
            }
        })
    }

    /// Runs every queued closure in FIFO order on the calling (UI) thread.
    pub fn drain(&self) -> usize {
        let jobs: Vec<_> = {
            let Ok(mut guard) = self.queue.lock() else {
                return 0;
            };
            guard.drain(..).collect()
        };
        let count = jobs.len();
        for job in jobs {
            job();
        }
        count
    }
}

/// `Notifier` backed by `rune-notify`.
///
/// B94: if the process is unbundled (e.g. `cargo run`), notifications are unavailable, or
/// permission is denied, `notify` skips posting and logs a single line instead of panicking.
pub struct AppNotifier {
    counter: AtomicU64,
    logged_skip: AtomicBool,
    sink: Arc<AppEventSink>,
    /// Override for tests to simulate unavailable/denied notifications without touching the OS.
    force_unavailable: bool,
}

impl AppNotifier {
    pub fn new(sink: Arc<AppEventSink>) -> Arc<Self> {
        Arc::new(Self {
            counter: AtomicU64::new(1),
            logged_skip: AtomicBool::new(false),
            sink,
            force_unavailable: false,
        })
    }

    #[cfg(test)]
    pub fn unavailable_for_test(sink: Arc<AppEventSink>) -> Arc<Self> {
        Arc::new(Self {
            counter: AtomicU64::new(1),
            logged_skip: AtomicBool::new(false),
            sink,
            force_unavailable: true,
        })
    }

    fn log_skip_once(&self, reason: &str) {
        if !self.logged_skip.swap(true, Ordering::Relaxed) {
            self.sink.send(CoreEvent::FollowUpLog {
                root: std::path::PathBuf::new(),
                course: String::new(),
                message: format!("Notifications skipped: {reason}"),
            });
        }
    }
}

impl Notifier for AppNotifier {
    fn notify(&self, title: &str, body: &str) {
        if self.force_unavailable || !rune_notify::available() {
            self.log_skip_once("system notifications are unavailable in this environment");
            return;
        }
        let id = format!("arbor-{}", self.counter.fetch_add(1, Ordering::Relaxed));
        let notification = rune_notify::Notification::new(id, title).body(body);
        if !rune_notify::post(&notification) {
            self.log_skip_once("system notification center declined the notification");
        }
    }
}

/// Starts the real `arbor-core` instance for the live desktop window.
pub fn start_live_core(
    sink: Arc<AppEventSink>,
    main_thread: Arc<UiMainThread>,
) -> Result<(Arc<Core>, AppDirs), String> {
    let dirs = AppDirs::new(APP_QUALIFIER)
        .ok_or_else(|| "Could not determine application data directories".to_string())?;
    let notifier = AppNotifier::new(Arc::clone(&sink));
    let config = CoreConfig {
        dirs: dirs.clone(),
        secrets: Arc::new(KeychainStore),
        sink,
        notifier,
        main: main_thread.as_main_thread(),
        python: PythonBridge::new(),
        quit_grace: QUIT_GRACE,
        timings: Timings::default(),
        clock: Arc::new(SystemClock),
        block_remote_api: false,
    };
    Core::start(config)
        .map(|core| (core, dirs))
        .map_err(|err| err.message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b94_unavailable_notifier_skips_with_one_log_line_and_never_panics() {
        let sink = AppEventSink::new();
        let notifier = AppNotifier::unavailable_for_test(Arc::clone(&sink));
        notifier.notify("Update done", "3 digests updated");
        notifier.notify("Second notice", "Should not spam log");
        let events = sink.drain();
        assert_eq!(events.len(), 1);
        match &events[0] {
            CoreEvent::FollowUpLog { message, .. } => {
                assert!(message.contains("Notifications skipped"));
            }
            other => panic!("expected FollowUpLog, got {other:?}"),
        }
    }

    #[test]
    fn main_thread_runs_closures_in_fifo_order() {
        let mt = UiMainThread::new();
        let handle = mt.as_main_thread();
        let log = Arc::new(Mutex::new(Vec::<u32>::new()));
        for i in 1..=3 {
            let l = Arc::clone(&log);
            handle.run(Box::new(move || {
                l.lock().unwrap().push(i);
            }));
        }
        assert_eq!(mt.drain(), 3);
        assert_eq!(*log.lock().unwrap(), vec![1, 2, 3]);
    }
}
