//! The folder watch: one thread watches one library, and tells the window when its files changed.
//!
//! # What is reported
//!
//! A create, modify or remove of a PDF, PowerPoint, Word or Markdown file that is not inside one
//! of Arbor's own folders ([`should_watch`]) is noted. When a noted change has been quiet for
//! [`Timings::watch_debounce`], and the last report is at least that old, one
//! [`CoreEvent::FilesChanged`] goes out with the library's root as it was given, and the notes
//! are cleared. A note that was never reported is forgotten after [`Timings::watch_expiry`].
//!
//! Whether something is due is asked after every event as well as when none comes, so a steady
//! stream of events (a long copy of many files) does not keep the report back for ever. It is
//! asked at most once per [`poll_every`].
//!
//! The system reports the real paths of files, so a library reached through a link is matched
//! against the root's real path too; what is reported is still the root as given.
//!
//! Every change to a Markdown file of the library, in an internal folder as well, drops the digest
//! titles at once (the digests the titles are read from are in a folder [`should_watch`] refuses),
//! before the wait above.
//!
//! When the system says it lost events (a rescan notice, or an error from the watcher) nothing
//! says which files changed: the digest titles are dropped and one change is noted for the library,
//! so a [`CoreEvent::FilesChanged`] follows after the usual wait.
//!
//! # Threads
//!
//! A watch is a thread, and nothing else holds a watcher: starting a new one stops the old one,
//! which drops its watcher and ends. Stopping only tells the old thread, so the caller never
//! waits for a watcher to end, and the thread may still be setting up (a slow volume, a service
//! that does not answer) when it is told: it ends as soon as the setup returns, and reports
//! nothing. A report that was already on its way when a watch was told to end may still arrive
//! once; it names the library of its own watch.
//!
//! No lock of the hub's or of a watch's is held while the app's sink is called, so a sink may ask
//! Core anything, and may even save settings, which starts another watch.
//!
//! A panic while one event is handled is caught and logged, and the watch goes on.
//!
//! # A library that is slow to start
//!
//! Looking at the folder and setting a watcher up are calls to the system, and neither has a time
//! limit of its own: a volume that is gone, or a file-event service that does not answer, holds
//! the thread. A start makes its thread at once, and the thread's clock runs from then on, for
//! whatever the thread waits for. Past [`SETUP_LIMIT`] a library that is not watched yet is logged
//! and the window told once (`watch failed: …`, naming the library), and the thread goes on
//! waiting. When it does get there the watch runs as usual, and one [`CoreEvent::FilesChanged`]
//! for the library tells the window it works. A thread that was told to end by then reports
//! nothing.
//!
//! What is bounded is one setup for each library. A thread first takes the place of its library,
//! and waits while another thread is inside a setup of the same one; a thread told to end while
//! it waits leaves at once. The place is given back however the thread leaves it. So the threads
//! are bounded by the libraries the user has, and a library that hangs holds up only itself: going
//! back to it waits for the setup still going on, is told of after the limit, and is watched once
//! that setup returns.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use super::caches::DigestTitles;
use crate::events::{CoreEvent, EventSink};
use crate::guard;
use crate::log::{Level, LogWriter};
use crate::names::is_internal_folder_name;

/// How long a watcher's setup may take before the window is told the watch is not working.
pub(crate) const SETUP_LIMIT: Duration = Duration::from_secs(10);

/// The longest a thread waits for the report that the setup limit passed to be on its way.
const REPORT_WAIT: Duration = Duration::from_secs(5);

/// The longest the thread goes without asking whether a report is due (v0.6.3's 500 ms), and no
/// longer than the debounce itself.
pub(crate) fn poll_every(debounce: Duration) -> Duration {
    debounce.clamp(Duration::from_millis(1), Duration::from_millis(500))
}

/// Whether a change to `path` in the library at `root` is worth a report.
pub(crate) fn should_watch(root: &Path, path: &Path) -> bool {
    let Ok(relative_path) = path.strip_prefix(root) else {
        return false;
    };
    if relative_path
        .iter()
        .filter_map(|component| component.to_str())
        .any(is_internal_folder_name)
    {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(ext.as_str(), "pdf" | "pptx" | "docx" | "md")
}

/// Whether what happened at `path` (inside the library, `relative` to its root) may have changed
/// a digest's title: a Markdown file changed, or a folder that may hold some was made, removed or
/// renamed. Anything in `.git` is the repository's own bookkeeping.
fn may_change_titles(relative: &Path, kind: &EventKind) -> bool {
    if relative.iter().any(|part| part == ".git") {
        return false;
    }
    // The library's own folder: it changes when a file is added or taken from it, which the file's
    // own event says. Only its going away, or a new name, can change what is in it.
    if relative.as_os_str().is_empty() {
        return matches!(
            kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
    }
    match relative.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("md") => true,
        // A file with another name cannot be a digest, unless it is a folder that was moved or made
        // or taken away (the system says which for most events, not all).
        Some(_) => matches!(
            kind,
            EventKind::Create(CreateKind::Folder)
                | EventKind::Remove(RemoveKind::Folder)
                | EventKind::Modify(ModifyKind::Name(_))
        ),
        // No extension: a file's data changing is not a folder changing.
        None => !matches!(kind, EventKind::Modify(ModifyKind::Data(_))),
    }
}

/// What the watcher has noted and not yet reported.
#[derive(Default)]
pub(crate) struct Pending {
    noted: HashMap<PathBuf, Instant>,
    last_report: Option<Instant>,
}

impl Pending {
    pub(crate) fn note(&mut self, path: PathBuf, now: Instant) {
        self.noted.insert(path, now);
    }

    /// Whether a report is due at `now`; when it is, the notes are cleared. v0.6.3's rule, with the
    /// expiry applied before the readiness test.
    pub(crate) fn due(&mut self, now: Instant, debounce: Duration, expiry: Duration) -> bool {
        self.noted
            .retain(|_, at| now.saturating_duration_since(*at) < expiry);
        let ready = self
            .noted
            .values()
            .any(|at| now.saturating_duration_since(*at) >= debounce);
        if !ready {
            return false;
        }
        if self
            .last_report
            .is_some_and(|t| now.saturating_duration_since(t) < debounce)
        {
            return false;
        }
        self.noted.clear();
        self.last_report = Some(now);
        true
    }
}

/// What the watcher's callback and the stop send to the watch thread.
enum Msg {
    Event(notify::Result<notify::Event>),
    Stop,
}

/// Where a watcher's callback sends what it sees.
#[derive(Clone)]
pub struct WatchFeed(Sender<Msg>);

impl WatchFeed {
    /// Tells the watch thread what the watcher saw.
    pub fn event(&self, result: notify::Result<notify::Event>) {
        // The thread may be gone; nobody is left to tell.
        let _ = self.0.send(Msg::Event(result));
    }
}

/// Starts a watcher on `root` that sends what it sees to `feed`. The thing it returns keeps the
/// watcher alive until it is dropped; it stays on the thread that made it. The text of an error is
/// what `watch failed: …` says.
pub type WatchSetup = Arc<dyn Fn(&Path, WatchFeed) -> Result<Box<dyn Any>, String> + Send + Sync>;

/// The setup the app uses: the system's recommended watcher over the whole folder.
pub(crate) fn notify_setup() -> WatchSetup {
    Arc::new(|root, feed| {
        let mut watcher = RecommendedWatcher::new(move |res| feed.event(res), Config::default())
            .map_err(|e| e.to_string())?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|e| e.to_string())?;
        Ok(Box::new(watcher) as Box<dyn Any>)
    })
}

/// What a watch thread needs from Core, and the hub's own state.
struct Shared {
    sink: Arc<dyn EventSink>,
    titles: Arc<DigestTitles>,
    log: Arc<LogWriter>,
    setup: WatchSetup,
    /// Looks at the folder of a library: where its files are, or `None` when it is not there. A
    /// field so that a test can make the look hang, as one does on a volume that is gone.
    look: Look,
    setup_limit: Duration,
    debounce: Duration,
    expiry: Duration,
    slot: Mutex<Slot>,
    /// Told when a library's place is given back and when a thread is told to end, for a thread
    /// that waits for a place.
    moved: Condvar,
}

type Look = Box<dyn Fn(&Path) -> Option<Locator> + Send + Sync>;

/// The look the app takes: the folder is there when it is a folder.
fn look_at_folder(root: &Path) -> Option<Locator> {
    root.is_dir().then(|| Locator::new(root))
}

impl Shared {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One watch thread's state, shared with the hub and the thread's clock.
struct Run {
    feed: WatchFeed,
    gate: Mutex<Gate>,
    /// Told when the thread is told to end, when it has come out of its start and when the clock
    /// has reported.
    changed: Condvar,
}

struct Gate {
    /// The thread has been told to end: nothing more is reported.
    stopped: bool,
    /// The watcher is set up and the thread is watching.
    ready: bool,
    /// The thread has not come back from its start yet: taking the place of its library, looking
    /// at the folder and setting the watcher up.
    starting: bool,
    /// The setup limit passed while the thread was starting.
    slow: bool,
    /// The report that the limit passed has been made (or is not made: the thread was told to end).
    told: bool,
}

impl Run {
    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop(&self) {
        {
            let mut gate = self.gate();
            gate.stopped = true;
            gate.ready = false;
        }
        self.changed.notify_all();
        let _ = self.feed.0.send(Msg::Stop);
    }

    fn is_stopped(&self) -> bool {
        self.gate().stopped
    }

    /// Sends `event` unless the thread was told to end. No lock is held while the sink runs, so a
    /// stop can come in between, and the event then arrives once after it.
    fn report(&self, shared: &Shared, event: CoreEvent) {
        if self.is_stopped() {
            return;
        }
        // The sink is the app's: a panic in it is logged with the thread's name and the watch goes
        // on to the next event.
        guard::catch_event(&shared.log, "telling the sink of a watch event", || {
            shared.sink.send(event)
        });
    }

    /// Marks the thread as watching, unless it was told to end while it set up.
    fn mark_ready(&self) -> bool {
        let mut gate = self.gate();
        if gate.stopped {
            return false;
        }
        gate.ready = true;
        true
    }

    /// Notes that the thread has come back from its start, and whether the setup limit passed in
    /// it. The clock reports nothing after this.
    fn finish_starting(&self) -> bool {
        let slow = {
            let mut gate = self.gate();
            gate.starting = false;
            gate.slow
        };
        self.changed.notify_all();
        slow
    }

    /// Waits, for a little, until the report that the setup limit passed has been made.
    fn wait_until_told(&self) {
        let gate = self.gate();
        let _ = self
            .changed
            .wait_timeout_while(gate, REPORT_WAIT, |gate| !gate.told)
            .unwrap_or_else(|e| e.into_inner());
    }
}

struct Current {
    root: PathBuf,
    run: Arc<Run>,
    thread: JoinHandle<()>,
}

struct Slot {
    /// No new watch starts after this.
    closed: bool,
    current: Option<Current>,
    /// Threads that were told to end and may still be on their way out.
    retired: Vec<JoinHandle<()>>,
    /// The libraries a thread is inside a start of: the place of each is taken.
    placed: HashSet<PathBuf>,
}

/// The hub of the folder watch: at most one thread watches, for one library at a time.
pub(crate) struct WatchHub {
    shared: Arc<Shared>,
}

impl WatchHub {
    pub(crate) fn new(
        sink: Arc<dyn EventSink>,
        titles: Arc<DigestTitles>,
        log: Arc<LogWriter>,
        debounce: Duration,
        expiry: Duration,
        setup: WatchSetup,
        setup_limit: Duration,
    ) -> WatchHub {
        WatchHub {
            shared: Arc::new(Shared {
                sink,
                titles,
                log,
                setup,
                look: Box::new(look_at_folder),
                setup_limit,
                debounce,
                expiry,
                slot: Mutex::new(Slot {
                    closed: false,
                    current: None,
                    retired: Vec::new(),
                    placed: HashSet::new(),
                }),
                moved: Condvar::new(),
            }),
        }
    }

    /// The hub with another look at the folder, for a test. Before the first start.
    #[cfg(test)]
    fn looking(mut self, look: Look) -> WatchHub {
        Arc::get_mut(&mut self.shared)
            .expect("no watch has started")
            .look = look;
        self
    }

    /// Watches the library at `root` from now on, and ends the thread that watched another. The
    /// root already watched is left as it is. The folder is looked at, and the watcher set up, on
    /// the new thread: this returns at once, whatever the volume and whatever the system's
    /// file-event service does. The event it returns, when no thread could be made, is for the
    /// caller to send, with no lock of its own held.
    pub(crate) fn start(&self, root: &Path) -> Option<CoreEvent> {
        let mut slot = self.shared.slot();
        if slot.closed {
            return None;
        }
        if let Some(current) = &slot.current {
            if current.root == root && !current.thread.is_finished() {
                return None;
            }
        }
        retire(&self.shared, &mut slot);
        launch(&self.shared, &mut slot, root)
    }

    /// Ends the watch, if there is one, and any later `start` does nothing. The threads are told
    /// and not waited for; [`WatchHub::threads_running`] counts them until they have ended.
    pub(crate) fn close(&self) {
        let mut slot = self.shared.slot();
        slot.closed = true;
        retire(&self.shared, &mut slot);
    }

    /// Ends the watch of the current library without closing the hub: a library switch to none.
    pub(crate) fn stop(&self) {
        let mut slot = self.shared.slot();
        retire(&self.shared, &mut slot);
    }

    /// The library being watched, once its watcher is set up.
    pub(crate) fn watched(&self) -> Option<PathBuf> {
        let slot = self.shared.slot();
        let current = slot.current.as_ref()?;
        let ready = current.run.gate().ready;
        ready.then(|| current.root.clone())
    }

    /// Whether the library at `root` is being watched.
    pub(crate) fn is_watching(&self, root: &Path) -> bool {
        self.watched().is_some_and(|watched| watched == root)
    }

    /// How many watch threads have not ended: the current one and any told to end that are still
    /// on their way out.
    pub(crate) fn threads_running(&self) -> usize {
        let slot = self.shared.slot();
        let current = slot
            .current
            .iter()
            .filter(|c| !c.thread.is_finished())
            .count();
        current + slot.retired.iter().filter(|t| !t.is_finished()).count()
    }
}

/// Tells the current thread to end and keeps its handle until it has. Threads that have ended
/// are joined now, so a long run leaves none behind. A thread that waits for a place is told, so
/// it leaves at once.
fn retire(shared: &Shared, slot: &mut Slot) {
    if let Some(old) = slot.current.take() {
        old.run.stop();
        shared.moved.notify_all();
        slot.retired.push(old.thread);
    }
    let (finished, running): (Vec<_>, Vec<_>) = std::mem::take(&mut slot.retired)
        .into_iter()
        .partition(|thread| thread.is_finished());
    for thread in finished {
        let _ = thread.join();
    }
    slot.retired = running;
}

/// Starts the thread that watches `root`, and the clock that tells the window when its start takes
/// too long. With the slot held; the event it returns, when no thread could be made, is for the
/// caller to send once it has let go of the slot.
fn launch(shared: &Arc<Shared>, slot: &mut Slot, root: &Path) -> Option<CoreEvent> {
    let (tx, rx) = channel();
    let run = Arc::new(Run {
        feed: WatchFeed(tx),
        gate: Mutex::new(Gate {
            stopped: false,
            ready: false,
            starting: true,
            slow: false,
            told: false,
        }),
        changed: Condvar::new(),
    });
    let thread_shared = shared.clone();
    let thread_run = run.clone();
    let thread_root = root.to_path_buf();
    let spawned = Builder::new().name("arbor-watch".into()).spawn(move || {
        let (shared, run) = (thread_shared, thread_run);
        let outcome = guard::catch(&shared.log, "watching a folder", || {
            watch(&shared, &run, &thread_root, &rx);
        });
        if outcome.is_err() {
            shared.log.log(
                Level::Error,
                "watch",
                &format!(
                    "the folder watch of {} stopped after a panic outside any one event",
                    thread_root.display()
                ),
            );
            run.finish_starting();
            run.report(
                &shared,
                CoreEvent::WatchError {
                    root: thread_root,
                    message: "watch failed: something went wrong inside Arbor".to_string(),
                },
            );
        }
        // Whatever ended the thread, nothing is watching now, so nothing may be kept that a
        // change would have dropped.
        run.stop();
        shared.titles.drop_all();
    });
    match spawned {
        Ok(thread) => {
            slot.current = Some(Current {
                root: root.to_path_buf(),
                run: run.clone(),
                thread,
            });
            let clock_shared = shared.clone();
            let clock_root = root.to_path_buf();
            let clock = Builder::new()
                .name("arbor-watch-clock".into())
                .spawn(move || {
                    // The clock is one event of its own: a panic in it is logged and ends only it.
                    // The thread waits for the clock's report, which a clock that is gone never
                    // makes, so the wait is over.
                    let ran = guard::catch_event(
                        &clock_shared.log,
                        "timing the start of a watch",
                        || setup_clock(&clock_shared, &run, &clock_root),
                    );
                    if !ran {
                        run.gate().told = true;
                        run.changed.notify_all();
                    }
                });
            if let Err(e) = clock {
                shared.log.log(
                    Level::Warn,
                    "watch",
                    &format!(
                        "could not start the clock of the watch of {}: {e}",
                        root.display()
                    ),
                );
            }
            None
        }
        Err(e) => {
            shared.log.log(
                Level::Error,
                "watch",
                &format!("could not start a thread to watch {}: {e}", root.display()),
            );
            Some(CoreEvent::WatchError {
                root: root.to_path_buf(),
                message: format!("watch failed: {e}"),
            })
        }
    }
}

/// The place of a library among the starts: the thread that holds it is the one inside a start of
/// that library. Given back when it is dropped, however the thread leaves it.
struct Place<'a> {
    shared: &'a Shared,
    root: &'a Path,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.shared.slot().placed.remove(self.root);
        self.shared.moved.notify_all();
    }
}

/// Takes the place of the library at `root`, waiting while another thread has it. `None` when the
/// thread is told to end, which it is told at once when it waits.
fn take_place<'a>(shared: &'a Shared, run: &Run, root: &'a Path) -> Option<Place<'a>> {
    let mut slot = shared.slot();
    loop {
        if run.is_stopped() {
            return None;
        }
        if slot.placed.insert(root.to_path_buf()) {
            return Some(Place { shared, root });
        }
        slot = shared.moved.wait(slot).unwrap_or_else(|e| e.into_inner());
    }
}

/// Waits for the thread's start to return, to the setup limit. Past it, a start that is still
/// going on is logged and reported once, unless the thread was told to end.
fn setup_clock(shared: &Shared, run: &Run, root: &Path) {
    let end = Instant::now() + shared.setup_limit;
    let mut gate = run.gate();
    while gate.starting && !gate.stopped {
        let Some(left) = end
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            gate.slow = true;
            drop(gate);
            shared.log.log(
                Level::Warn,
                "watch",
                &format!(
                    "the watch of {} is not running after {:?}: the folder or the system's file-event service has not answered; the watch goes on waiting",
                    root.display(),
                    shared.setup_limit
                ),
            );
            run.report(
                shared,
                CoreEvent::WatchError {
                    root: root.to_path_buf(),
                    message:
                        "watch failed: the folder or the system's file-event service has not answered"
                            .to_string(),
                },
            );
            run.gate().told = true;
            run.changed.notify_all();
            return;
        };
        gate = run
            .changed
            .wait_timeout(gate, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Resolves where an event's paths are, relative to the library.
struct Locator {
    given: PathBuf,
    /// The root with every link followed, as the system reports paths.
    resolved: PathBuf,
}

impl Locator {
    fn new(root: &Path) -> Locator {
        Locator {
            given: root.to_path_buf(),
            resolved: std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
        }
    }

    /// The root `path` is under, in the spelling `path` uses.
    fn base(&self, path: &Path) -> Option<&Path> {
        [&self.resolved, &self.given]
            .into_iter()
            .map(PathBuf::as_path)
            .find(|root| path.starts_with(root))
    }
}

/// A library that is being watched, for the log: says so when the watch begins, and again when
/// it has ended, whichever way the thread leaves it. A watch that never got as far as running
/// says nothing here (its own warning says why).
struct Watching<'a> {
    log: &'a LogWriter,
    root: &'a Path,
    on: bool,
}

impl Watching<'_> {
    fn begin(&mut self) {
        self.on = true;
        self.log.log(
            Level::Info,
            "watch",
            &format!("watching {}", self.root.display()),
        );
    }
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        if self.on {
            self.log.log(
                Level::Info,
                "watch",
                &format!("stopped watching {}", self.root.display()),
            );
        }
    }
}

/// The body of a watch thread.
fn watch(shared: &Arc<Shared>, run: &Run, root: &Path, rx: &Receiver<Msg>) {
    // The folder is looked at and the watcher set up behind the place of the library: one thread
    // at a time, and with the clock running, whatever either call waits for.
    let started = {
        let Some(_place) = take_place(shared, run, root) else {
            return;
        };
        match (shared.look)(root) {
            None => None,
            // Told to end while it looked: no watcher is needed.
            Some(_) if run.is_stopped() => return,
            Some(locator) => Some((locator, (shared.setup)(root, run.feed.clone()))),
        }
    };
    // Declared before the watcher, so that its line comes after the watcher has been let go.
    let mut watching = Watching {
        log: &shared.log,
        root,
        on: false,
    };
    let slow = run.finish_starting();
    if slow {
        // The report that it took too long goes first, so the window ends up with the later news.
        run.wait_until_told();
    }
    let Some((locator, setup)) = started else {
        run.report(
            shared,
            CoreEvent::WatchError {
                root: root.to_path_buf(),
                message: format!("Library folder not found: {}", root.display()),
            },
        );
        return;
    };
    let _watcher = match setup {
        Ok(watcher) => watcher,
        Err(e) => {
            shared.log.log(
                Level::Warn,
                "watch",
                &format!("could not watch {}: {e}", root.display()),
            );
            run.report(
                shared,
                CoreEvent::WatchError {
                    root: root.to_path_buf(),
                    message: format!("watch failed: {e}"),
                },
            );
            return;
        }
    };
    if !run.mark_ready() {
        return;
    }
    watching.begin();
    if slow {
        run.report(
            shared,
            CoreEvent::FilesChanged {
                root: root.to_path_buf(),
            },
        );
    }
    let tick = poll_every(shared.debounce);
    let mut pending = Pending::default();
    let mut last_poll = Instant::now();
    let mut first_error = true;
    loop {
        match rx.recv_timeout(tick) {
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(Msg::Event(Ok(event))) => {
                // A panic is logged with its message and the watch goes on to the next event.
                guard::catch_event(&shared.log, "handling a file event", || {
                    handle(shared, &locator, &mut pending, &event);
                });
            }
            Ok(Msg::Event(Err(e))) => {
                // The system said it lost something. One line says so; every error counts as a
                // change, since nothing says which files it was about.
                if std::mem::take(&mut first_error) {
                    shared.log.log(
                        Level::Warn,
                        "watch",
                        &format!("the watch of {} reported an error: {e}", root.display()),
                    );
                }
                lost_events(shared, &locator, &mut pending);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        // After events as well as when none came: a stream of events must not hold a report back.
        let now = Instant::now();
        if now.saturating_duration_since(last_poll) >= tick {
            last_poll = now;
            if pending.due(now, shared.debounce, shared.expiry) {
                run.report(
                    shared,
                    CoreEvent::FilesChanged {
                        root: root.to_path_buf(),
                    },
                );
            }
        }
    }
}

/// The system lost events: no title read so far can be trusted, and any file may have changed.
fn lost_events(shared: &Shared, locator: &Locator, pending: &mut Pending) {
    shared.titles.drop_all();
    pending.note(locator.given.clone(), Instant::now());
}

/// Notes what one event changed, and drops the digest titles it makes stale.
fn handle(shared: &Shared, locator: &Locator, pending: &mut Pending, event: &notify::Event) {
    if event.need_rescan() {
        lost_events(shared, locator, pending);
        return;
    }
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return;
    }
    let now = Instant::now();
    for path in &event.paths {
        let Some(base) = locator.base(path) else {
            continue;
        };
        if let Ok(relative) = path.strip_prefix(base) {
            if may_change_titles(relative, &event.kind) {
                shared.titles.drop_all();
            }
        }
        if should_watch(base, path) {
            pending.note(path.clone(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    // v0.6.3's two tests of `watch.rs`, with the folder-name rule where it lives now.

    #[test]
    fn should_watch_scopes_reserved_names_to_the_knowledge_root() {
        let root = Path::new("/tmp/.hidden-knowledge");

        assert!(!should_watch(root, &root.join("study/foo.pdf")));
        assert!(should_watch(root, &root.join("Biology/lecture.pdf")));
        assert!(!should_watch(root, &root.join("Biology/digests/x.md")));
    }

    #[test]
    fn should_watch_keeps_existing_chat_and_local_folders() {
        let root = Path::new("/tmp/knowledge");

        assert!(should_watch(root, &root.join("Bio/Chat/lec.pdf")));
        assert!(should_watch(root, &root.join("Bio/Local/lec.pdf")));
        assert!(should_watch(root, &root.join("Chat/lec.pdf")));
    }

    #[test]
    fn should_watch_takes_the_four_extensions_in_any_case_and_nothing_outside_the_root() {
        let root = Path::new("/lib");
        for name in ["a.pdf", "a.PPTX", "a.Docx", "a.md", "dir/a.MD"] {
            assert!(should_watch(root, &root.join(name)), "{name}");
        }
        for name in ["a.txt", "a", "a.pdf.tmp", "a.png", ".a.pdf", "x/.git/a.pdf"] {
            assert!(!should_watch(root, &root.join(name)), "{name}");
        }
        assert!(!should_watch(root, Path::new("/elsewhere/a.pdf")));
        assert!(!should_watch(root, Path::new("/lib2/a.pdf")));
    }

    #[test]
    fn markdown_and_folders_may_change_a_title_and_other_files_may_not() {
        use notify::event::{DataChange, MetadataKind, RenameMode};
        let create_file = EventKind::Create(CreateKind::File);
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        let meta = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let cases: [(&str, EventKind, bool); 18] = [
            ("Bio/digests/a.md", data, true),
            ("Bio/digests/a.MD", create_file, true),
            (
                "Bio/digests/a.md",
                EventKind::Remove(RemoveKind::File),
                true,
            ),
            ("Bio/digests/a.md", rename, true),
            ("Bio", EventKind::Create(CreateKind::Folder), true),
            ("Bio", EventKind::Remove(RemoveKind::Folder), true),
            ("Bio", rename, true),
            ("Unit 1.5", EventKind::Remove(RemoveKind::Folder), true),
            ("notes.txt", data, false),
            ("Bio/lec.pdf", create_file, false),
            ("Bio/digests/a.md.tmp", create_file, false),
            ("Makefile", data, false),
            ("Makefile", meta, true),
            (".git/objects/ab/cdef", create_file, false),
            // The library's own folder changes whenever a file is added to it.
            ("", meta, false),
            ("", data, false),
            ("", EventKind::Remove(RemoveKind::Folder), true),
            ("", rename, true),
        ];
        for (path, kind, want) in cases {
            assert_eq!(
                may_change_titles(Path::new(path), &kind),
                want,
                "{path} {kind:?}"
            );
        }
    }

    #[test]
    fn a_change_is_reported_once_it_has_been_quiet_for_the_debounce_and_then_forgotten() {
        let (debounce, expiry) = (Duration::from_secs(3), Duration::from_secs(12));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut pending = Pending::default();
        assert!(!pending.due(at(0), debounce, expiry), "nothing noted");
        pending.note(PathBuf::from("a.pdf"), at(0));
        assert!(!pending.due(at(2), debounce, expiry));
        assert!(pending.due(at(3), debounce, expiry));
        assert!(
            !pending.due(at(4), debounce, expiry),
            "cleared by the report"
        );
        // A change noted at once after the report waits for the next quiet moment.
        pending.note(PathBuf::from("b.pdf"), at(4));
        assert!(!pending.due(at(6), debounce, expiry));
        assert!(pending.due(at(7), debounce, expiry));
    }

    #[test]
    fn a_report_waits_until_the_last_one_is_a_debounce_old() {
        let (debounce, expiry) = (Duration::from_secs(3), Duration::from_secs(12));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut pending = Pending::default();
        pending.note(PathBuf::from("a.pdf"), at(0));
        assert!(pending.due(at(3), debounce, expiry));
        // Ready, but the last report is too young: the notes stay for the next look.
        pending.note(PathBuf::from("b.pdf"), at(1));
        assert!(!pending.due(at(4), debounce, expiry));
        assert!(pending.due(at(6), debounce, expiry));
    }

    #[test]
    fn a_change_that_was_never_reported_is_forgotten_after_the_expiry() {
        let (debounce, expiry) = (Duration::from_secs(3), Duration::from_secs(12));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut pending = Pending::default();
        pending.note(PathBuf::from("a.pdf"), at(0));
        // Nobody asked for 13 s: the note is older than the expiry, so it is gone.
        assert!(!pending.due(at(13), debounce, expiry));
        assert!(!pending.due(at(14), debounce, expiry));
    }

    #[test]
    fn a_stream_of_changes_to_different_files_still_gets_its_report() {
        // A new file every second, for 10 s: each is asked about after it came, so the oldest is
        // reported 3 s in and the stream is no reason to wait for its end.
        let (debounce, expiry) = (Duration::from_secs(3), Duration::from_secs(12));
        let t0 = Instant::now();
        let mut pending = Pending::default();
        let mut reported = Vec::new();
        for s in 0..10u64 {
            let now = t0 + Duration::from_secs(s);
            pending.note(PathBuf::from(format!("{s}.pdf")), now);
            if pending.due(now, debounce, expiry) {
                reported.push(s);
            }
        }
        assert_eq!(reported, vec![3, 7]);
    }

    #[test]
    fn the_poll_interval_is_the_debounce_up_to_half_a_second() {
        assert_eq!(
            poll_every(Duration::from_secs(3)),
            Duration::from_millis(500)
        );
        assert_eq!(
            poll_every(Duration::from_millis(30)),
            Duration::from_millis(30)
        );
        assert_eq!(poll_every(Duration::ZERO), Duration::from_millis(1));
    }

    // --- the thread, with a setup a test controls ------------------------------------------------

    #[derive(Default)]
    struct Sent(Mutex<Vec<CoreEvent>>);

    impl EventSink for Sent {
        fn send(&self, event: CoreEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    impl Sent {
        fn events(&self) -> Vec<CoreEvent> {
            self.0.lock().unwrap().clone()
        }

        /// What was said about the library at `root`. A test whose setup limit is a few
        /// milliseconds asks this and not for every event: on a busy machine a library that
        /// answers may pass that limit too, and is then told of as it should be.
        fn about(&self, root: &Path) -> Vec<CoreEvent> {
            let mut events = self.events();
            events.retain(|event| match event {
                CoreEvent::WatchError { root: of, .. } | CoreEvent::FilesChanged { root: of } => {
                    of == root
                }
                _ => true,
            });
            events
        }
    }

    /// The library at `root` answers, so all that may be said of it is nothing or, when its start
    /// was past the limit, that it is slow and then that it works. A library told of as slow is
    /// waited for until it is told of as working: the second report comes a moment after the
    /// first.
    fn assert_answers(sent: &Sent, root: &Path) {
        let slow_then_works = [
            not_answering(root),
            CoreEvent::FilesChanged {
                root: root.to_path_buf(),
            },
        ];
        wait_for(
            "the library told of as slow to be told of as working",
            || {
                let said = sent.about(root);
                assert!(slow_then_works.starts_with(&said), "{said:?}");
                said.len() != 1
            },
        );
    }

    fn quiet_log() -> Arc<LogWriter> {
        LogWriter::with_output(
            Err(std::io::Error::other("no log in these tests")),
            "the test log",
            Level::Debug,
            Arc::new(SystemClock),
            Box::new(|_| {}),
        )
    }

    fn hub_with(setup: WatchSetup) -> (WatchHub, Arc<Sent>, tempfile::TempDir) {
        let (hub, sent, _, dir) = hub_with_titles(setup);
        (hub, sent, dir)
    }

    fn hub_with_titles(
        setup: WatchSetup,
    ) -> (WatchHub, Arc<Sent>, Arc<DigestTitles>, tempfile::TempDir) {
        let sent = Arc::new(Sent::default());
        let titles = Arc::new(DigestTitles::new());
        let hub = WatchHub::new(
            sent.clone(),
            titles.clone(),
            quiet_log(),
            Duration::from_millis(20),
            EXPIRY,
            setup,
            SETUP_LIMIT,
        );
        (hub, sent, titles, tempfile::tempdir().unwrap())
    }

    /// For a wait that must end: long enough for a slow machine.
    const WAIT: Duration = Duration::from_secs(60);

    /// How long a hub of these tests keeps a change it hasn't reported. Longer than any pause of
    /// the machine: past the expiry the change is dropped and its report never comes, so no wait
    /// would save the test. What the expiry does is tested on [`Pending`], with times of its own.
    const EXPIRY: Duration = Duration::from_secs(3600);

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A setup that tells the test it was called and waits to be let go, then fails or watches.
    fn slow_setup(entered: mpsc::Sender<()>, release: mpsc::Receiver<()>, ok: bool) -> WatchSetup {
        let release = Mutex::new(release);
        let entered = Mutex::new(entered);
        Arc::new(move |_, _| {
            entered.lock().unwrap().send(()).unwrap();
            let _ = release.lock().unwrap().recv_timeout(WAIT);
            if ok {
                Ok(Box::new(()) as Box<dyn Any>)
            } else {
                Err("the volume went away".to_string())
            }
        })
    }

    #[test]
    fn a_watcher_that_cannot_start_is_a_watch_error_and_the_thread_ends() {
        let setup: WatchSetup = Arc::new(|_, _| Err("too many open files".to_string()));
        let (hub, sent, dir) = hub_with(setup);
        hub.start(dir.path());
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(
            sent.events(),
            vec![CoreEvent::WatchError {
                root: dir.path().to_path_buf(),
                message: "watch failed: too many open files".to_string(),
            }]
        );
        assert_eq!(hub.watched(), None);
    }

    #[test]
    fn a_watch_that_ends_on_its_own_leaves_no_digest_title_behind() {
        let failing: WatchSetup = Arc::new(|_, _| Err("too many open files".to_string()));
        let unused: WatchSetup = Arc::new(|_, _| panic!("a missing folder is not set up"));
        for (setup, missing) in [(failing, false), (unused, true)] {
            let (hub, _, titles, dir) = hub_with_titles(setup);
            let digest = dir.path().join("a.md");
            std::fs::write(&digest, "# A title\n").unwrap();
            assert_eq!(titles.title(&digest, || true).as_deref(), Some("A title"));
            assert_eq!(titles.len(), 1);
            hub.start(&if missing {
                dir.path().join("gone")
            } else {
                dir.path().to_path_buf()
            });
            wait_for("the thread to end", || hub.threads_running() == 0);
            assert_eq!(titles.len(), 0, "a title was kept after the watch ended");
        }
    }

    #[test]
    fn a_folder_that_is_not_there_is_a_watch_error_with_the_not_found_text() {
        let setup: WatchSetup = Arc::new(|_, _| panic!("a missing folder is not set up"));
        let (hub, sent, dir) = hub_with(setup);
        let gone = dir.path().join("gone");
        hub.start(&gone);
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(
            sent.events(),
            vec![CoreEvent::WatchError {
                root: gone.clone(),
                message: format!("Library folder not found: {}", gone.display()),
            }]
        );
        assert!(!gone.exists(), "nothing was made");
    }

    #[test]
    fn a_watch_told_to_end_while_it_sets_up_ends_when_the_setup_returns_and_reports_nothing() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (hub, sent, dir) = hub_with(slow_setup(entered_tx, release_rx, false));
        hub.start(dir.path());
        entered_rx.recv_timeout(WAIT).unwrap();
        // The thread is inside the setup now. Stopping returns at once, with the thread still there.
        let started = Instant::now();
        hub.stop();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(hub.threads_running(), 1, "the thread is still setting up");
        release_tx.send(()).unwrap();
        wait_for("the thread to end", || hub.threads_running() == 0);
        // The setup failed after the stop: nobody is told.
        assert_eq!(sent.events(), Vec::new());
    }

    #[test]
    fn a_new_watch_ends_the_old_thread_even_when_no_event_ever_comes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let setup: WatchSetup = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(()) as Box<dyn Any>)
        });
        let (hub, _sent, dir) = hub_with(setup);
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        hub.start(&a);
        wait_for("the first watch", || {
            hub.watched().as_deref() == Some(a.as_path())
        });
        assert_eq!(hub.threads_running(), 1);
        hub.start(&b);
        wait_for("the second watch", || {
            hub.watched().as_deref() == Some(b.as_path())
        });
        wait_for("the first thread to end", || hub.threads_running() == 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        hub.stop();
        wait_for("every thread to end", || hub.threads_running() == 0);
    }

    #[test]
    fn starting_the_root_already_watched_does_nothing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let setup: WatchSetup = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(()) as Box<dyn Any>)
        });
        let (hub, _sent, dir) = hub_with(setup);
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        hub.start(dir.path());
        hub.start(dir.path());
        assert_eq!(hub.threads_running(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_watch_that_failed_to_start_is_started_again_for_the_same_root() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let setup: WatchSetup = Arc::new(move |_, _| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("first try".to_string())
            } else {
                Ok(Box::new(()) as Box<dyn Any>)
            }
        });
        let (hub, sent, dir) = hub_with(setup);
        hub.start(dir.path());
        wait_for("the first thread to end", || hub.threads_running() == 0);
        hub.start(dir.path());
        wait_for("the second watch", || hub.watched().is_some());
        assert_eq!(sent.events().len(), 1);
    }

    #[test]
    fn after_close_no_watch_starts() {
        let setup: WatchSetup = Arc::new(|_, _| panic!("closed"));
        let (hub, _sent, dir) = hub_with(setup);
        hub.close();
        hub.start(dir.path());
        assert_eq!(hub.threads_running(), 0);
        assert_eq!(hub.watched(), None);
    }

    #[test]
    fn two_starts_at_once_end_with_one_thread_for_one_of_them() {
        let setup: WatchSetup = Arc::new(|_, _| Ok(Box::new(()) as Box<dyn Any>));
        let (hub, _sent, dir) = hub_with(setup);
        let hub = Arc::new(hub);
        let roots: Vec<PathBuf> = (0..2).map(|n| dir.path().join(format!("r{n}"))).collect();
        for root in &roots {
            std::fs::create_dir_all(root).unwrap();
        }
        let threads: Vec<_> = roots
            .iter()
            .cloned()
            .map(|root| {
                let hub = hub.clone();
                std::thread::spawn(move || hub.start(&root))
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        wait_for("one thread", || hub.threads_running() == 1);
        wait_for("a watch", || hub.watched().is_some());
        assert!(roots.contains(&hub.watched().unwrap()));
        hub.stop();
        wait_for("none", || hub.threads_running() == 0);
    }

    #[test]
    fn a_sink_that_panics_on_a_report_does_not_end_the_watch() {
        // The feed of the running watch, so the test can send events through it by hand.
        let feed: Arc<Mutex<Option<WatchFeed>>> = Arc::default();
        let kept = feed.clone();
        let setup: WatchSetup = Arc::new(move |_, f| {
            *kept.lock().unwrap() = Some(f);
            Ok(Box::new(()) as Box<dyn Any>)
        });
        // A sink that panics on the first report.
        struct Panics(Mutex<Vec<CoreEvent>>, AtomicUsize);
        impl EventSink for Panics {
            fn send(&self, event: CoreEvent) {
                if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("the sink failed");
                }
                self.0.lock().unwrap().push(event);
            }
        }
        let sink = Arc::new(Panics(Mutex::default(), AtomicUsize::new(0)));
        let hub = WatchHub::new(
            sink.clone(),
            Arc::new(DigestTitles::new()),
            quiet_log(),
            Duration::from_millis(20),
            EXPIRY,
            setup,
            SETUP_LIMIT,
        );
        let dir = tempfile::tempdir().unwrap();
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        let feed = feed.lock().unwrap().clone().unwrap();
        let change = |name: &str| {
            let mut event = notify::Event::new(EventKind::Create(CreateKind::File));
            event
                .paths
                .push(std::fs::canonicalize(dir.path()).unwrap().join(name));
            feed.event(Ok(event));
        };
        change("a.pdf");
        wait_for("the first report to be tried", || {
            sink.1.load(Ordering::SeqCst) >= 1
        });
        change("b.pdf");
        wait_for("the second report", || !sink.0.lock().unwrap().is_empty());
        assert_eq!(hub.threads_running(), 1, "the thread went on");
    }

    // --- events the system lost ------------------------------------------------------------------

    /// A setup that keeps the feed of the watcher it "starts", so a test can send events through it.
    fn kept_feed() -> (WatchSetup, Arc<Mutex<Option<WatchFeed>>>) {
        let feed: Arc<Mutex<Option<WatchFeed>>> = Arc::default();
        let kept = feed.clone();
        let setup: WatchSetup = Arc::new(move |_, f| {
            *kept.lock().unwrap() = Some(f);
            Ok(Box::new(()) as Box<dyn Any>)
        });
        (setup, feed)
    }

    fn the_feed(feed: &Arc<Mutex<Option<WatchFeed>>>) -> WatchFeed {
        feed.lock().unwrap().clone().expect("the watch is set up")
    }

    /// A digest whose title Core has read and kept while the watch runs.
    fn kept_title(titles: &DigestTitles, dir: &Path) {
        let digest = dir.join("a.md");
        std::fs::write(&digest, "# A title\n").unwrap();
        assert_eq!(titles.title(&digest, || true).as_deref(), Some("A title"));
        assert_eq!(titles.len(), 1);
    }

    #[test]
    fn a_rescan_notice_drops_the_titles_and_is_reported_as_a_change() {
        let (setup, feed) = kept_feed();
        let (hub, sent, titles, dir) = hub_with_titles(setup);
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        kept_title(&titles, dir.path());
        // What the system sends when it dropped events: no path, and a flag.
        let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        assert!(rescan.need_rescan());
        the_feed(&feed).event(Ok(rescan));
        wait_for("the titles to be dropped", || titles.len() == 0);
        wait_for("the report", || {
            sent.events()
                == vec![CoreEvent::FilesChanged {
                    root: dir.path().to_path_buf(),
                }]
        });
    }

    #[test]
    fn an_error_from_the_watcher_drops_the_titles_and_is_reported_as_a_change() {
        let (setup, feed) = kept_feed();
        let (hub, sent, titles, dir) = hub_with_titles(setup);
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        kept_title(&titles, dir.path());
        the_feed(&feed).event(Err(notify::Error::generic("the stream lost events")));
        wait_for("the titles to be dropped", || titles.len() == 0);
        wait_for("the report", || {
            sent.events()
                == vec![CoreEvent::FilesChanged {
                    root: dir.path().to_path_buf(),
                }]
        });
        // A second error is one more change and still no other event.
        the_feed(&feed).event(Err(notify::Error::generic("again")));
        wait_for("the second report", || sent.events().len() == 2);
        assert_eq!(hub.threads_running(), 1, "the watch went on");
    }

    // --- no lock of Core's is held while the app's sink runs -------------------------------------

    /// A sink that asks the hub what Core's own calls ask while it is told of an event.
    struct AsksTheHub {
        hub: Mutex<Option<Arc<WatchHub>>>,
        told: Mutex<Vec<CoreEvent>>,
    }

    impl EventSink for AsksTheHub {
        fn send(&self, event: CoreEvent) {
            let hub = self.hub.lock().unwrap().clone().unwrap();
            // Each of these takes the hub's own locks.
            let _ = hub.watched();
            let _ = hub.is_watching(Path::new("/nowhere"));
            let _ = hub.threads_running();
            hub.stop();
            self.told.lock().unwrap().push(event);
        }
    }

    #[test]
    fn a_sink_that_asks_the_hub_and_ends_the_watch_is_not_held_up_by_the_report() {
        let (setup, feed) = kept_feed();
        let sink = Arc::new(AsksTheHub {
            hub: Mutex::new(None),
            told: Mutex::new(Vec::new()),
        });
        let hub = Arc::new(WatchHub::new(
            sink.clone(),
            Arc::new(DigestTitles::new()),
            quiet_log(),
            Duration::from_millis(20),
            EXPIRY,
            setup,
            SETUP_LIMIT,
        ));
        *sink.hub.lock().unwrap() = Some(hub.clone());
        let dir = tempfile::tempdir().unwrap();
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        let mut event = notify::Event::new(EventKind::Create(CreateKind::File));
        event
            .paths
            .push(std::fs::canonicalize(dir.path()).unwrap().join("a.pdf"));
        the_feed(&feed).event(Ok(event));
        // A hub that holds a lock over the sink call never gets to the end of the sink's questions.
        wait_for("the sink to be told and to finish asking", || {
            !sink.told.lock().unwrap().is_empty()
        });
        wait_for("every thread to end", || hub.threads_running() == 0);
    }

    // --- a service that does not answer ----------------------------------------------------------

    /// How often a library's setup was entered, is being, and was at most at once.
    #[derive(Default, Clone, Copy)]
    struct Visits {
        entered: usize,
        inside: usize,
        most: usize,
    }

    /// A setup that does not return until the test lets it, and that counts the threads in it.
    struct Hang {
        open: Mutex<bool>,
        changed: Condvar,
        entered: AtomicUsize,
        inside: AtomicUsize,
        most_inside: AtomicUsize,
        /// The visits to each library's setup.
        visits: Mutex<HashMap<PathBuf, Visits>>,
        /// The libraries whose setup waits; every other one returns at once. All wait when empty.
        hung: Vec<PathBuf>,
        /// What the setup returns once it is let go.
        outcome: Result<(), String>,
    }

    impl Hang {
        /// A setup that waits in every library.
        fn new(outcome: Result<(), String>) -> Arc<Hang> {
            Hang::only(outcome, Vec::new())
        }

        /// A setup that waits in the libraries `hung`, or in every one when there are none.
        fn only(outcome: Result<(), String>, hung: Vec<PathBuf>) -> Arc<Hang> {
            Arc::new(Hang {
                open: Mutex::new(false),
                changed: Condvar::new(),
                entered: AtomicUsize::new(0),
                inside: AtomicUsize::new(0),
                most_inside: AtomicUsize::new(0),
                visits: Mutex::new(HashMap::new()),
                hung,
                outcome,
            })
        }

        fn setup(self: &Arc<Self>) -> WatchSetup {
            let hang = self.clone();
            Arc::new(move |root, _| {
                hang.entered.fetch_add(1, Ordering::SeqCst);
                let inside = hang.inside.fetch_add(1, Ordering::SeqCst) + 1;
                hang.most_inside.fetch_max(inside, Ordering::SeqCst);
                {
                    let mut visits = hang.visits.lock().unwrap();
                    let visit = visits.entry(root.to_path_buf()).or_default();
                    visit.entered += 1;
                    visit.inside += 1;
                    visit.most = visit.most.max(visit.inside);
                }
                if hang.hung.is_empty() || hang.hung.iter().any(|hung| hung == root) {
                    let open = hang.open.lock().unwrap();
                    let _ = hang.changed.wait_timeout_while(open, WAIT, |open| !*open);
                }
                hang.visits
                    .lock()
                    .unwrap()
                    .get_mut(root)
                    .expect("entered above")
                    .inside -= 1;
                hang.inside.fetch_sub(1, Ordering::SeqCst);
                hang.outcome.clone().map(|()| Box::new(()) as Box<dyn Any>)
            })
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }

        /// How often the setup of the library at `root` was entered.
        fn entered_for(&self, root: &Path) -> usize {
            self.visits
                .lock()
                .unwrap()
                .get(root)
                .map_or(0, |visit| visit.entered)
        }

        /// The most setups of one library that were inside it at once.
        fn most_inside_one_library(&self) -> usize {
            self.visits
                .lock()
                .unwrap()
                .values()
                .map(|visit| visit.most)
                .max()
                .unwrap_or(0)
        }
    }

    /// A hub whose setups get `limit` before the window is told.
    fn hub_limited(setup: WatchSetup, limit: Duration) -> (WatchHub, Arc<Sent>, tempfile::TempDir) {
        let sent = Arc::new(Sent::default());
        let hub = WatchHub::new(
            sent.clone(),
            Arc::new(DigestTitles::new()),
            quiet_log(),
            Duration::from_millis(20),
            EXPIRY,
            setup,
            limit,
        );
        (hub, sent, tempfile::tempdir().unwrap())
    }

    fn not_answering(root: &Path) -> CoreEvent {
        CoreEvent::WatchError {
            root: root.to_path_buf(),
            message: "watch failed: the folder or the system's file-event service has not answered"
                .to_string(),
        }
    }

    #[test]
    fn a_setup_past_the_limit_is_one_watch_error_and_the_watch_runs_when_it_returns() {
        let hang = Hang::new(Ok(()));
        let (hub, sent, dir) = hub_limited(hang.setup(), Duration::from_millis(30));
        let started = Instant::now();
        hub.start(dir.path());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "start returns at once"
        );
        wait_for("the report that the watch is slow", || {
            sent.events().len() == 1
        });
        assert_eq!(sent.events(), vec![not_answering(dir.path())]);
        assert_eq!(hub.watched(), None, "not watching yet");
        assert_eq!(hub.threads_running(), 1, "the thread goes on waiting");

        hang.release();
        wait_for("the watch", || hub.watched().is_some());
        wait_for("the report that it works", || sent.events().len() == 2);
        assert_eq!(
            sent.events(),
            vec![
                not_answering(dir.path()),
                CoreEvent::FilesChanged {
                    root: dir.path().to_path_buf()
                }
            ]
        );
    }

    /// A log that keeps its lines and panics once, at the first one that holds `at`.
    struct PanicsOnce {
        lines: Arc<Mutex<Vec<String>>>,
        at: &'static str,
        done: bool,
    }

    impl crate::log::LogOutput for PanicsOnce {
        fn write_line(&mut self, line: &str) -> std::io::Result<()> {
            self.lines.lock().unwrap().push(line.to_string());
            if !self.done && line.contains(self.at) {
                self.done = true;
                panic!("the log output panicked");
            }
            Ok(())
        }
    }

    /// The clock is a thread of its own and a panic in what it does (the line it logs) is logged
    /// on that thread, by its name, and ends only the clock: the watch it timed still runs.
    #[test]
    fn a_panic_in_the_clock_of_a_slow_start_is_logged_on_its_thread_and_the_watch_still_runs() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = LogWriter::with_output(
            Ok(Box::new(PanicsOnce {
                lines: lines.clone(),
                at: "is not running after",
                done: false,
            })),
            "the test log",
            Level::Debug,
            Arc::new(SystemClock),
            Box::new(|_| {}),
        );
        let hang = Hang::new(Ok(()));
        let sent = Arc::new(Sent::default());
        let hub = WatchHub::new(
            sent.clone(),
            Arc::new(DigestTitles::new()),
            log,
            Duration::from_millis(20),
            EXPIRY,
            hang.setup(),
            Duration::from_millis(30),
        );
        let dir = tempfile::tempdir().unwrap();
        hub.start(dir.path());
        // The two lines of the panic: what it said, then that the thread goes on.
        wait_for("the clock's panic to be logged", || {
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("goes on after the panic"))
        });
        let all = lines.lock().unwrap().join("\n");
        assert!(
            all.contains("thread 'arbor-watch-clock' panicked while timing the start of a watch: the log output panicked"),
            "{all}"
        );
        assert!(all.contains("goes on after the panic"), "{all}");
        // The watch's thread waits for the clock's report once its setup returns; a clock that
        // is gone makes none, so that wait is already over.
        wait_for("the clock's end to be noted", || {
            hub.shared
                .slot()
                .current
                .as_ref()
                .is_some_and(|current| current.run.gate().told)
        });

        hang.release();
        wait_for("the watch", || hub.watched().is_some());
    }

    #[test]
    fn a_setup_in_time_reports_nothing_whatever_the_limit() {
        let setup: WatchSetup = Arc::new(|_, _| Ok(Box::new(()) as Box<dyn Any>));
        // Room for a thread to be started on a busy machine.
        let limit = Duration::from_millis(500);
        let (hub, sent, dir) = hub_limited(setup, limit);
        hub.start(dir.path());
        wait_for("the watch", || hub.watched().is_some());
        // Waiting for something that must not happen: the clock has to be over by now.
        std::thread::sleep(limit * 2);
        assert_eq!(sent.events(), Vec::new());
    }

    #[test]
    fn a_thread_told_to_end_in_a_slow_setup_reports_nothing_more() {
        let hang = Hang::new(Ok(()));
        let (hub, sent, dir) = hub_limited(hang.setup(), Duration::from_millis(30));
        hub.start(dir.path());
        wait_for("the report that the watch is slow", || {
            sent.events().len() == 1
        });
        hub.stop();
        hang.release();
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(sent.events(), vec![not_answering(dir.path())]);
        assert_eq!(hub.watched(), None);
    }

    #[test]
    fn a_thread_told_to_end_before_the_limit_reports_nothing_at_all() {
        let hang = Hang::new(Err("the volume went away".to_string()));
        // The limit is long: the stop comes first, and the clock is told at once.
        let (hub, sent, dir) = hub_limited(hang.setup(), Duration::from_secs(3600));
        hub.start(dir.path());
        wait_for("the setup", || hang.entered.load(Ordering::SeqCst) == 1);
        hub.stop();
        hang.release();
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(sent.events(), Vec::new());
    }

    #[test]
    fn a_setup_that_fails_after_the_limit_is_told_after_the_slow_report() {
        let hang = Hang::new(Err("the volume went away".to_string()));
        let (hub, sent, dir) = hub_limited(hang.setup(), Duration::from_millis(30));
        hub.start(dir.path());
        wait_for("the report that the watch is slow", || {
            sent.events().len() == 1
        });
        hang.release();
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(
            sent.events(),
            vec![
                not_answering(dir.path()),
                CoreEvent::WatchError {
                    root: dir.path().to_path_buf(),
                    message: "watch failed: the volume went away".to_string(),
                }
            ]
        );
    }

    /// A sink that holds its first event until the test lets it go, and keeps the events in the
    /// order the sink finished with them.
    struct HoldsTheFirst {
        sent: Sent,
        first: AtomicUsize,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EventSink for HoldsTheFirst {
        fn send(&self, event: CoreEvent) {
            if self.first.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.send(()).unwrap();
                let _ = self.release.lock().unwrap().recv_timeout(WAIT);
            }
            self.sent.send(event);
        }
    }

    #[test]
    fn the_report_that_the_watch_works_never_comes_before_the_report_that_it_was_slow() {
        let (entered, in_sink) = mpsc::channel();
        let (let_go, release) = mpsc::channel();
        let sink = Arc::new(HoldsTheFirst {
            sent: Sent::default(),
            first: AtomicUsize::new(0),
            entered,
            release: Mutex::new(release),
        });
        let hang = Hang::new(Ok(()));
        let hub = WatchHub::new(
            sink.clone(),
            Arc::new(DigestTitles::new()),
            quiet_log(),
            Duration::from_millis(20),
            EXPIRY,
            hang.setup(),
            Duration::from_millis(30),
        );
        let dir = tempfile::tempdir().unwrap();
        hub.start(dir.path());
        // The report that the watch is slow is being told, and the sink holds it.
        in_sink.recv_timeout(WAIT).unwrap();
        // The setup returns meanwhile: the news that it works waits for the first one to be told.
        hang.release();
        wait_for("the setup to return", || {
            hang.inside.load(Ordering::SeqCst) == 0
        });
        // Waiting for something that must not happen: the thread would have said it by now.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(sink.sent.events(), Vec::new());
        let_go.send(()).unwrap();
        wait_for("both reports", || sink.sent.events().len() == 2);
        assert_eq!(
            sink.sent.events(),
            vec![
                not_answering(dir.path()),
                CoreEvent::FilesChanged {
                    root: dir.path().to_path_buf()
                }
            ]
        );
    }

    /// A hub whose look at a folder is `look`.
    fn hub_looking(
        setup: WatchSetup,
        limit: Duration,
        look: Look,
    ) -> (WatchHub, Arc<Sent>, tempfile::TempDir) {
        let (hub, sent, dir) = hub_limited(setup, limit);
        (hub.looking(look), sent, dir)
    }

    /// `n` library folders in `dir`.
    fn libraries(dir: &Path, n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let root = dir.join(format!("lib{i}"));
                std::fs::create_dir_all(&root).unwrap();
                root
            })
            .collect()
    }

    #[test]
    fn a_place_is_given_back_whichever_way_the_thread_leaves_it() {
        for how in ["the folder is gone", "the setup fails", "the setup panics"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let setup: WatchSetup =
                Arc::new(
                    move |_, _| match (how, counted.fetch_add(1, Ordering::SeqCst)) {
                        ("the setup fails", 0) => Err("first try".to_string()),
                        ("the setup panics", 0) => panic!("the setup panicked"),
                        _ => Ok(Box::new(()) as Box<dyn Any>),
                    },
                );
            let (hub, _sent, dir) = hub_limited(setup, Duration::from_secs(3600));
            let root = dir.path().join("lib");
            if how != "the folder is gone" {
                std::fs::create_dir_all(&root).unwrap();
            }
            hub.start(&root);
            wait_for("the first thread to end", || hub.threads_running() == 0);
            // The library's place is free again: the next start of it gets as far as its setup.
            std::fs::create_dir_all(&root).unwrap();
            hub.start(&root);
            wait_for(how, || hub.watched().as_deref() == Some(root.as_path()));
        }
    }

    #[test]
    fn a_watch_that_panics_is_told_to_the_window_once() {
        let setup: WatchSetup = Arc::new(|_, _| panic!("the setup panicked"));
        let (hub, sent, dir) = hub_limited(setup, Duration::from_secs(3600));
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        hub.start(&root);
        wait_for("the thread to end", || hub.threads_running() == 0);
        assert_eq!(
            sent.events(),
            [CoreEvent::WatchError {
                root,
                message: "watch failed: something went wrong inside Arbor".to_string(),
            }]
        );
        assert_eq!(hub.watched(), None);
    }

    #[test]
    fn a_thread_told_to_end_while_it_waits_for_its_place_leaves_at_once() {
        for close in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let roots = libraries(dir.path(), 2);
            let hang = Hang::only(Ok(()), vec![roots[0].clone()]);
            let (hub, _sent, _) = hub_limited(hang.setup(), Duration::from_secs(3600));
            hub.start(&roots[0]);
            wait_for("the first setup", || hang.entered_for(&roots[0]) == 1);
            hub.start(&roots[1]);
            wait_for("the other library", || {
                hub.watched().as_deref() == Some(roots[1].as_path())
            });
            // Back to the library whose setup hangs: this thread waits for it.
            hub.start(&roots[0]);
            wait_for("the thread of the other library to end", || {
                hub.threads_running() == 2
            });
            assert_eq!(hang.entered_for(&roots[0]), 1, "the second thread went in");
            // Told to end, it leaves, while the first setup goes on hanging.
            if close {
                hub.close();
            } else {
                hub.stop();
            }
            wait_for("the waiting thread to leave", || hub.threads_running() == 1);
            assert_eq!(hang.inside.load(Ordering::SeqCst), 1, "close: {close}");
            hang.release();
            wait_for("every thread to end", || hub.threads_running() == 0);
            assert_eq!(hang.entered_for(&roots[0]), 1, "close: {close}");
            assert_eq!(hub.watched(), None);
        }
    }

    #[test]
    fn libraries_whose_setup_hangs_hold_up_only_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let roots = libraries(dir.path(), 4);
        let (hung, good) = (&roots[..3], &roots[3]);
        let hang = Hang::only(Ok(()), hung.to_vec());
        let (hub, sent, _) = hub_limited(hang.setup(), Duration::from_millis(30));
        for root in hung {
            hub.start(root);
            // Each one is told of by its own clock, whatever the ones before it wait for.
            wait_for("the report that the library is not watched", || {
                sent.about(root).len() == 1
            });
            // A thread that is told to end before it begins never enters its setup.
            wait_for("the setup that hangs", || hang.entered_for(root) == 1);
        }
        hub.start(good);
        wait_for("the library that answers", || {
            hub.watched().as_deref() == Some(good.as_path())
        });
        for root in hung {
            assert_eq!(sent.about(root), [not_answering(root)]);
        }
        assert_answers(&sent, good);
        assert_eq!(hub.threads_running(), roots.len(), "one thread a library");
        hang.release();
        wait_for("the hung ones to end", || hub.threads_running() == 1);
        // They were told to end long ago: nobody is told that they work.
        for root in hung {
            assert_eq!(sent.about(root), [not_answering(root)]);
        }
        assert_eq!(hub.watched().as_deref(), Some(good.as_path()));
    }

    #[test]
    fn going_back_to_a_library_that_hangs_waits_for_it_is_told_of_and_is_watched_when_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let roots = libraries(dir.path(), 2);
        let (lib, other) = (&roots[0], &roots[1]);
        let hang = Hang::only(Ok(()), vec![lib.clone()]);
        let (hub, sent, _) = hub_limited(hang.setup(), Duration::from_millis(30));
        hub.start(lib);
        wait_for("the first report", || sent.events().len() == 1);
        // A thread that is told to end before it begins never enters its setup: the setup that
        // hangs is the first one only once it is inside.
        wait_for("the first setup", || hang.entered_for(lib) == 1);
        hub.start(other);
        wait_for("the other library", || {
            hub.watched().as_deref() == Some(other.as_path())
        });
        // Back to the library whose earlier setup still hangs: the new thread waits for that one,
        // and its own clock tells the window.
        hub.start(lib);
        wait_for("the report of the second wait", || {
            sent.about(lib).len() == 2
        });
        assert_eq!(sent.about(lib), [not_answering(lib), not_answering(lib)]);
        assert_eq!(hub.watched(), None, "not watched yet");
        assert_eq!(
            hang.entered_for(lib),
            1,
            "one setup of the library at a time"
        );

        hang.release();
        wait_for("the library to be watched", || {
            hub.watched().as_deref() == Some(lib.as_path())
        });
        wait_for("the report that it works", || sent.about(lib).len() == 3);
        assert_answers(&sent, other);
        assert_eq!(
            sent.about(lib),
            vec![
                not_answering(lib),
                not_answering(lib),
                CoreEvent::FilesChanged { root: lib.clone() }
            ]
        );
        assert_eq!(hang.entered_for(lib), 2);
        assert_eq!(hang.most_inside_one_library(), 1);
        wait_for("the first thread to end", || hub.threads_running() == 1);
    }

    #[test]
    fn switching_often_while_every_setup_hangs_keeps_the_threads_to_the_libraries_there_are() {
        const LIBRARIES: usize = 6;
        let hang = Hang::new(Ok(()));
        let (hub, _sent, dir) = hub_limited(hang.setup(), Duration::from_secs(3600));
        let roots = libraries(dir.path(), LIBRARIES);
        for round in 0..4 {
            for (n, root) in roots.iter().enumerate() {
                hub.start(root);
                if round == 0 {
                    // A thread told to end before it reaches its setup never gets there.
                    wait_for("the thread to be in its setup", || {
                        hang.entered.load(Ordering::SeqCst) == n + 1
                    });
                }
                // The ones inside a setup, and the one that waits for its place: a thread that
                // waited for the one before is told to end by this start, and leaves.
                wait_for("the waiting threads to leave", || {
                    hub.threads_running() <= LIBRARIES + 1
                });
            }
        }
        hang.release();
        let last = roots.last().unwrap();
        wait_for("the last library to be watched", || {
            hub.watched().as_deref() == Some(last.as_path())
        });
        wait_for("the others to end", || hub.threads_running() == 1);
        // One setup of each library, and the last one's again for the thread that waited for it:
        // the libraries in between were never set up a second time.
        assert_eq!(hang.entered.load(Ordering::SeqCst), LIBRARIES + 1);
        assert_eq!(hang.most_inside_one_library(), 1);
    }

    /// A look that takes the folder as it is, and waits in the library `hung` until the test lets
    /// it go. Counts the looks at each library.
    struct HangLook {
        hung: PathBuf,
        open: Mutex<bool>,
        changed: Condvar,
        looks: Mutex<HashMap<PathBuf, usize>>,
    }

    impl HangLook {
        fn new(hung: &Path) -> Arc<HangLook> {
            Arc::new(HangLook {
                hung: hung.to_path_buf(),
                open: Mutex::new(false),
                changed: Condvar::new(),
                looks: Mutex::new(HashMap::new()),
            })
        }

        fn look(self: &Arc<Self>) -> Look {
            let me = self.clone();
            Box::new(move |root| {
                *me.looks
                    .lock()
                    .unwrap()
                    .entry(root.to_path_buf())
                    .or_default() += 1;
                if root == me.hung {
                    let open = me.open.lock().unwrap();
                    let _ = me.changed.wait_timeout_while(open, WAIT, |open| !*open);
                }
                Some(Locator::new(root))
            })
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }

        fn looks_at(&self, root: &Path) -> usize {
            self.looks.lock().unwrap().get(root).copied().unwrap_or(0)
        }
    }

    #[test]
    fn a_look_at_a_folder_that_hangs_is_told_of_and_waits_for_the_place_like_a_setup() {
        let dir = tempfile::tempdir().unwrap();
        let roots = libraries(dir.path(), 2);
        let (lib, other) = (&roots[0], &roots[1]);
        let looks = HangLook::new(lib);
        // Setups that return at once, and are counted.
        let setups = Hang::only(Ok(()), vec![PathBuf::from("/no/library/is/here")]);
        let (hub, sent, _) = hub_looking(setups.setup(), Duration::from_millis(30), looks.look());
        hub.start(lib);
        wait_for("the look", || looks.looks_at(lib) == 1);
        // The clock runs while the thread looks at the folder.
        wait_for("the first report", || sent.events().len() == 1);
        assert_eq!(sent.events(), vec![not_answering(lib)]);
        hub.start(other);
        wait_for("the other library", || {
            hub.watched().as_deref() == Some(other.as_path())
        });
        hub.start(lib);
        wait_for("the report of the second wait", || {
            sent.about(lib).len() == 2
        });
        // The second thread waits for the place before it looks.
        assert_eq!(looks.looks_at(lib), 1, "two looks at one library at once");

        looks.release();
        wait_for("the library to be watched", || {
            hub.watched().as_deref() == Some(lib.as_path())
        });
        assert_answers(&sent, other);
        // The first thread was told to end while it looked: it set nothing up.
        assert_eq!(setups.entered_for(lib), 1);
        assert_eq!(looks.looks_at(lib), 2);
        wait_for("the first thread to end", || hub.threads_running() == 1);
    }
}
