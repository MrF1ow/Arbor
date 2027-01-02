//! What the tests of `Core` share: a Core started on a scratch folder with a stand-in worker, the
//! events it sends, and the waits that go with them.
//!
//! Nothing here reaches the owner's files, programs or Keychain: the folders are the scratch
//! folder's, the bridge is `PythonBridge::for_test` with a shell script as its worker, and the
//! keys are in memory. Waits are for a state or an event with a deadline; none is a sleep that
//! hopes.
//!
//! A Core made here watches with a [`FakeWatch`], which the test feeds the events its library
//! should see: the system's file-event service is slow to start and to report, and a test that
//! waits for it also loads the whole machine. A test that is about the system's own watcher says
//! so with [`Setup::with_system_watcher`].
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arbor_core::events::{CoreEvent, EventSink};
use arbor_core::job_scheduler::{JobKind, JobScope, JobTicket, LaunchSpec, Selection};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::{
    ApiError, Core, KnowledgeKind, KnowledgeRootEntry, MemorySecretStore, PythonBridge,
    SaveSettingsArgs, Saved, Settings, WatchFeed, WatchSetup,
};
use notify::event::{DataChange, ModifyKind};
use notify::{Event, EventKind};
use serde_json::{json, Map};

use crate::common::files::test_git;
use crate::common::standin::{sh, with_sh_worker};
use crate::common::{library_in, test_config, Scratch};

/// For a wait that must end: long enough for a slow machine, short enough to fail a hang.
pub const WAIT: Duration = Duration::from_secs(60);
/// How long a test looks for something that must not happen.
pub const NOTHING: Duration = Duration::from_millis(300);

/// What the app does when it is told of an event.
type Hook = Arc<dyn Fn(&CoreEvent) + Send + Sync>;

/// Every event the app was sent, with a way to wait for one.
#[derive(Default)]
pub struct Events {
    list: Mutex<Vec<CoreEvent>>,
    changed: Condvar,
    /// What the app does when it is told of an event, after the event is kept.
    on_event: Mutex<Option<Hook>>,
}

impl EventSink for Events {
    fn send(&self, event: CoreEvent) {
        self.list.lock().unwrap().push(event.clone());
        self.changed.notify_all();
        let hook = self.on_event.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(&event);
        }
    }
}

impl Events {
    /// From now on `hook` runs on the thread that sends each event, with no lock of ours held.
    pub fn on_event(&self, hook: impl Fn(&CoreEvent) + Send + Sync + 'static) {
        *self.on_event.lock().unwrap() = Some(Arc::new(hook));
    }

    pub fn all(&self) -> Vec<CoreEvent> {
        self.list.lock().unwrap().clone()
    }

    pub fn count(&self, which: impl Fn(&CoreEvent) -> bool) -> usize {
        self.list
            .lock()
            .unwrap()
            .iter()
            .filter(|e| which(e))
            .count()
    }

    /// Blocks until `done` holds of the events so far, or `limit` has passed. Whether it held.
    pub fn wait_for(&self, limit: Duration, done: impl Fn(&[CoreEvent]) -> bool) -> bool {
        let end = Instant::now() + limit;
        let mut list = self.list.lock().unwrap();
        loop {
            if done(&list) {
                return true;
            }
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return false;
            };
            list = self.changed.wait_timeout(list, left).unwrap().0;
        }
    }

    /// Blocks until `done` holds of the events so far.
    pub fn wait_until(&self, what: &str, done: impl Fn(&[CoreEvent]) -> bool) {
        assert!(
            self.wait_for(WAIT, done),
            "timed out waiting for {what}: {:#?}",
            self.all()
        );
    }
}

/// Whether `event` says the files of `root` changed.
pub fn files_changed(event: &CoreEvent, root: &Path) -> bool {
    matches!(event, CoreEvent::FilesChanged { root: r } if r == root)
}

/// Whether `event` is a watch error of `root`.
pub fn watch_error_of<'a>(event: &'a CoreEvent, root: &Path) -> Option<&'a str> {
    match event {
        CoreEvent::WatchError { root: r, message } if r == root => Some(message),
        _ => None,
    }
}

/// Waits, up to `limit`, until `done` holds. For a state of Core that no event announces.
pub fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A worker that logs every call to `calls` beside it and answers `check-auth` with what
/// `auth-answer` holds (signed in when there is no such file), or fails when `auth-fails` is there.
/// The jobs end well.
pub const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth)
    if [ -e "$here/auth-fails" ]; then echo "no answer" >&2; exit 3; fi
    if [ -e "$here/auth-answer" ]; then cat "$here/auth-answer"; else echo '{"authenticated":true}'; fi
    ;;
  update|generate)
    echo '{"type":"run_started"}'
    echo '{"type":"run_done"}'
    ;;
  sync)
    echo '{"ok":true,"action":"pushed"}'
    ;;
esac
"#;

/// A stand-in for the system's folder watcher: Core's watch is set up with it, and the test sends
/// the events the watch should see, as if the system had reported them.
#[derive(Clone)]
pub struct FakeWatch {
    state: Arc<FakeState>,
}

struct FakeState {
    /// The feed of each library whose watcher is set up now.
    feeds: Mutex<HashMap<PathBuf, WatchFeed>>,
    changed: Condvar,
    /// How many times a watcher was set up.
    setups: AtomicUsize,
    /// Whether a setup may return. While not, every setup waits, as one does when the system's
    /// service does not answer.
    open: Mutex<bool>,
    opened: Condvar,
}

/// What the fake hands Core to keep its "watcher" alive: dropping it ends the watcher.
struct FakeWatcher {
    state: Arc<FakeState>,
    root: PathBuf,
}

impl Drop for FakeWatcher {
    fn drop(&mut self) {
        self.state.feeds.lock().unwrap().remove(&self.root);
        self.state.changed.notify_all();
    }
}

impl FakeWatch {
    /// A watcher that is set up at once.
    pub fn new() -> FakeWatch {
        FakeWatch::with_open(true)
    }

    /// A watcher whose setup does not return until [`FakeWatch::release`].
    pub fn hanging() -> FakeWatch {
        FakeWatch::with_open(false)
    }

    fn with_open(open: bool) -> FakeWatch {
        FakeWatch {
            state: Arc::new(FakeState {
                feeds: Mutex::default(),
                changed: Condvar::new(),
                setups: AtomicUsize::new(0),
                open: Mutex::new(open),
                opened: Condvar::new(),
            }),
        }
    }

    /// What Core is started with in place of the system's watcher.
    pub fn setup(&self) -> WatchSetup {
        let state = self.state.clone();
        Arc::new(move |root, feed| {
            state.setups.fetch_add(1, Ordering::SeqCst);
            let open = state.open.lock().unwrap();
            let (_open, timeout) = state
                .opened
                .wait_timeout_while(open, WAIT, |open| !*open)
                .unwrap();
            if timeout.timed_out() {
                return Err("the fake watcher was never released".to_string());
            }
            state.feeds.lock().unwrap().insert(root.to_path_buf(), feed);
            state.changed.notify_all();
            Ok(Box::new(FakeWatcher {
                state: state.clone(),
                root: root.to_path_buf(),
            }) as Box<dyn std::any::Any>)
        })
    }

    /// Lets every setup that waits, and every later one, return.
    pub fn release(&self) {
        *self.state.open.lock().unwrap() = true;
        self.state.opened.notify_all();
    }

    /// How many watchers were set up, or are being.
    pub fn setups(&self) -> usize {
        self.state.setups.load(Ordering::SeqCst)
    }

    /// Whether the watcher of the library at `root` is set up.
    pub fn is_set_up(&self, root: &Path) -> bool {
        self.state.feeds.lock().unwrap().contains_key(root)
    }

    /// The feed of the watcher of `root`, once it is set up.
    pub fn feed(&self, root: &Path) -> WatchFeed {
        let end = Instant::now() + WAIT;
        let mut feeds = self.state.feeds.lock().unwrap();
        loop {
            if let Some(feed) = feeds.get(root) {
                return feed.clone();
            }
            let left = end
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("no watcher was set up for {}", root.display()));
            feeds = self.state.changed.wait_timeout(feeds, left).unwrap().0;
        }
    }

    /// Tells the watch of `root` that the file `relative` (under it) was written, as the system
    /// does for a file saved in the library.
    pub fn file_changed(&self, root: &Path, relative: &str) {
        let event = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(root.join(relative));
        self.feed(root).event(Ok(event));
    }
}

impl Default for FakeWatch {
    fn default() -> Self {
        FakeWatch::new()
    }
}

/// What watches the library of a Core made here.
pub enum Watcher {
    Fake(FakeWatch),
    System,
}

/// A Core on a scratch folder.
pub struct Running {
    /// The watcher Core was given; unused when Core was started with the system's.
    pub watch: FakeWatch,
    pub scratch: Scratch,
    pub events: Arc<Events>,
    pub secrets: Arc<MemorySecretStore>,
    pub core: Arc<Core>,
    /// The bridge Core runs the worker through, a handle to the same one: for a test that makes a
    /// call to the worker itself.
    pub bridge: PythonBridge,
}

/// What a Core is started with, apart from the scratch folder.
pub struct Setup {
    pub scratch: Scratch,
    pub worker: String,
    pub settings: Option<Settings>,
    pub block_remote_api: bool,
    /// How often the sign-in refresh looks, when not the fast default.
    pub auth_refresh: Option<Duration>,
    /// How long a shutdown waits for jobs to end on their own, when not the fast default.
    pub quit_grace: Option<Duration>,
    /// The keys, which a test can fill and have refuse before Core starts.
    pub secrets: Arc<MemorySecretStore>,
    pub watcher: Watcher,
    /// How long a watcher may take to start before the window is told it is slow.
    pub setup_limit: Duration,
    /// What stands in for the system's speech recogniser, microphone and timers, when not the
    /// system's own (which a test program is refused: it has no bundle).
    pub dictation: Option<arbor_core::dictation::Parts>,
    /// The UI thread, when not the calling thread.
    pub main: Option<arbor_core::MainThread>,
    /// Core's waits, when not the fast ones. The watch's expiry and `git`'s deadline are
    /// always long ones.
    pub timings: Option<arbor_core::Timings>,
    /// What Core keeps its keys in, when not `secrets`.
    pub secret_store: Option<Arc<dyn arbor_core::SecretStore>>,
    /// What Core tells the user through, when the test wants to read it.
    pub notifier: Option<Arc<crate::common::RecordingNotifier>>,
    /// Whether the persistent `serve` worker runs. Off for most tests, which want every call to be
    /// a one-shot worker they can count; on for a test of what the quit does to the `serve` worker.
    pub serve: bool,
    /// The longest any call of the worker may take, when a test ends one that never answers.
    pub deadline_cap: Option<Duration>,
    /// What Core dates its writes by, when not the one fixed time.
    pub clock: Option<Arc<dyn arbor_core::Clock>>,
    /// What Core sends its events to, when not the recorder: a test of a window that is gone gives
    /// one that drops them.
    pub sink: Option<Arc<dyn EventSink>>,
}

impl Setup {
    pub fn new() -> Setup {
        Setup {
            scratch: Scratch::new(),
            worker: WORKER.to_string(),
            settings: None,
            block_remote_api: true,
            auth_refresh: None,
            quit_grace: None,
            secrets: Arc::new(MemorySecretStore::new()),
            watcher: Watcher::Fake(FakeWatch::new()),
            setup_limit: Duration::from_secs(10),
            dictation: None,
            main: None,
            timings: None,
            secret_store: None,
            notifier: None,
            serve: false,
            deadline_cap: None,
            clock: None,
            sink: None,
        }
    }

    /// Core sends its events to `sink` and not to the recorder, which then stays empty.
    pub fn with_sink(mut self, sink: Arc<dyn EventSink>) -> Setup {
        self.sink = Some(sink);
        self
    }

    /// Core dates what it writes by `clock`: one that steps lets a test order writes by their time.
    pub fn with_clock(mut self, clock: Arc<dyn arbor_core::Clock>) -> Setup {
        self.clock = Some(clock);
        self
    }

    /// No call of the worker may take longer than `cap`: a worker that never answers ends at it.
    pub fn with_deadline_cap(mut self, cap: Duration) -> Setup {
        self.deadline_cap = Some(cap);
        self
    }

    /// The persistent `serve` worker runs, as it does in the app: Core starts it ahead of the first
    /// call and every short call that it serves goes to it. The stand-in worker is then asked to
    /// `serve`, and the test's body answers that.
    pub fn with_serve(mut self) -> Setup {
        self.serve = true;
        self
    }

    /// Core tells the user through `notifier`, which the test keeps a clone of.
    pub fn with_notifier(mut self, notifier: Arc<crate::common::RecordingNotifier>) -> Setup {
        self.notifier = Some(notifier);
        self
    }

    /// Core keeps its keys in `store`, which a test can make fail in its own ways. The keys of
    /// `secrets` are not used then.
    pub fn with_secret_store(mut self, store: Arc<dyn arbor_core::SecretStore>) -> Setup {
        self.secret_store = Some(store);
        self
    }

    /// Core is given these stand-ins for the system's dictation.
    pub fn with_dictation(mut self, parts: arbor_core::dictation::Parts) -> Setup {
        self.dictation = Some(parts);
        self
    }

    /// Core is given this UI thread.
    pub fn with_main(mut self, main: arbor_core::MainThread) -> Setup {
        self.main = Some(main);
        self
    }

    /// Core is given these waits, but for the watch's expiry and `git`'s deadline, which are
    /// always long ones.
    pub fn with_timings(mut self, timings: arbor_core::Timings) -> Setup {
        self.timings = Some(timings);
        self
    }

    /// Core is given the system's own folder watcher. Only a test about that watcher does this:
    /// the system may take a long time to start it and to report a change, and a wait for it is
    /// bounded by a deadline that says the system never answered.
    pub fn with_system_watcher(mut self) -> Setup {
        self.watcher = Watcher::System;
        self
    }

    /// Core is given this watcher, which the test keeps a clone of.
    pub fn with_watch(mut self, watch: FakeWatch) -> Setup {
        self.watcher = Watcher::Fake(watch);
        self
    }

    pub fn with_setup_limit(mut self, limit: Duration) -> Setup {
        self.setup_limit = limit;
        self
    }

    /// A library of the scratch folder that is listed in the settings, and the active one.
    pub fn with_library(mut self, name: &str, active: bool) -> (Setup, PathBuf) {
        let root = library_in(&self.scratch, name);
        let settings = self.settings.get_or_insert_with(Settings::default);
        list(settings, &root, active);
        (self, root)
    }

    pub fn with_settings(mut self, settings: Settings) -> Setup {
        self.settings = Some(settings);
        self
    }

    pub fn with_worker(mut self, body: &str) -> Setup {
        self.worker = body.to_string();
        self
    }

    pub fn start(self) -> Running {
        match self.try_start() {
            Ok(running) => running,
            Err(error) => panic!("Core did not start: {error}"),
        }
    }

    pub fn try_start(self) -> Result<Running, ApiError> {
        let watch = match &self.watcher {
            Watcher::Fake(watch) => watch.clone(),
            Watcher::System => FakeWatch::new(),
        };
        let (scratch, events, secrets, core, bridge) = self.start_with_bridge()?;
        Ok(Running {
            watch,
            scratch,
            events,
            secrets,
            core,
            bridge,
        })
    }

    /// Starts Core and hands over its parts, with nothing that ends it when they are dropped.
    #[allow(clippy::type_complexity)]
    pub fn start_unguarded(
        self,
    ) -> Result<(Scratch, Arc<Events>, Arc<MemorySecretStore>, Arc<Core>), ApiError> {
        let (scratch, events, secrets, core, _bridge) = self.start_with_bridge()?;
        Ok((scratch, events, secrets, core))
    }

    /// [`Setup::start_unguarded`], and a handle to the bridge Core runs the worker through.
    #[allow(clippy::type_complexity)]
    pub fn start_with_bridge(
        self,
    ) -> Result<
        (
            Scratch,
            Arc<Events>,
            Arc<MemorySecretStore>,
            Arc<Core>,
            PythonBridge,
        ),
        ApiError,
    > {
        if let Some(settings) = &self.settings {
            write_settings(&self.scratch, settings);
        }
        let events = Arc::new(Events::default());
        let secrets = self.secrets.clone();
        // The folder the stand-in writes its files to, as a variable the body can use.
        let body = format!("here='{}'\n{}", self.scratch.root.display(), self.worker);
        let program = sh(&self.scratch.root, "worker", &body);
        let mut config = test_config(&self.scratch, events.clone());
        if let Some(sink) = self.sink {
            config.sink = sink;
        }
        let bridge = with_sh_worker(PythonBridge::for_test(&self.scratch.decoy_home), &program);
        config.python = if self.serve {
            bridge
        } else {
            bridge.without_serve()
        };
        if let Some(cap) = self.deadline_cap {
            config.python = config.python.with_deadline_cap(cap);
        }
        if let Some(clock) = self.clock {
            config.clock = clock;
        }
        let bridge = config.python.clone();
        if let Some(notifier) = self.notifier {
            config.notifier = notifier;
        }
        config.secrets = match self.secret_store {
            Some(store) => store,
            None => secrets.clone(),
        };
        config.block_remote_api = self.block_remote_api;
        if let Some(every) = self.auth_refresh {
            config.timings.auth_refresh = every;
        }
        if let Some(grace) = self.quit_grace {
            config.quit_grace = grace;
        }
        if let Some(main) = self.main {
            config.main = main;
        }
        if let Some(timings) = self.timings {
            config.timings = timings;
        }
        // The fast expiry is 120 ms. A machine that pauses the watch thread for longer drops the
        // change, and the report a test waits for never comes. What the expiry does is tested where
        // the time is the test's own, in `backend/watch.rs`.
        config.timings.watch_expiry = Duration::from_secs(3600);
        // The fast deadline of a `git` call is 1.2 s. On a slow machine the real `git` a test needs
        // an answer from can take longer, and would be killed. The deadline is tested in
        // `git_runner.rs`.
        config.timings.git_deadline = arbor_core::Timings::default().git_deadline;
        let core = match (&self.watcher, self.dictation) {
            (Watcher::Fake(watch), None) => {
                Core::start_with_watch(config, watch.setup(), self.setup_limit)?
            }
            (Watcher::Fake(watch), Some(parts)) => {
                Core::start_with_dictation(config, watch.setup(), self.setup_limit, parts)?
            }
            (Watcher::System, None) => Core::start(config)?,
            (Watcher::System, Some(_)) => {
                panic!("a test of dictation uses the fake watcher")
            }
        };
        // Core names the active library once as it starts, and the library is held for a moment
        // while it does: a test that acts on the library right away would be refused as busy. The
        // wait is bounded, for a stand-in that answers nothing.
        let _ = core.wait_follow_ups_settled(Duration::from_secs(5));
        Ok((self.scratch, events, secrets, core, bridge))
    }
}

impl Default for Setup {
    fn default() -> Self {
        Setup::new()
    }
}

/// Lists `root` among the libraries of `settings`, and makes it the active one if `active`.
pub fn list(settings: &mut Settings, root: &Path, active: bool) {
    let path = root.to_string_lossy().into_owned();
    settings.knowledge_roots.push(KnowledgeRootEntry {
        path: path.clone(),
        kind: KnowledgeKind::Personal,
        name: path.rsplit('/').next().unwrap_or("").to_string(),
        worker_id: None,
        extra: Map::new(),
    });
    if active {
        settings.active_root = Some(path.clone());
        settings.knowledge_root = Some(path);
    }
}

/// Writes `settings` as the settings file of the scratch folder's app.
pub fn write_settings(scratch: &Scratch, settings: &Settings) {
    let folder = scratch.dirs().config().to_path_buf();
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join("settings.json"),
        serde_json::to_string_pretty(settings).unwrap(),
    )
    .unwrap();
}

impl Running {
    pub fn library(&self, name: &str) -> PathBuf {
        library_in(&self.scratch, name)
    }

    /// Every call the worker was given, in order.
    pub fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.scratch.root.join("calls"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    pub fn calls_to(&self, command: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| call.split(' ').next() == Some(command))
            .collect()
    }

    /// What the next `check-auth` answers.
    pub fn answer_auth(&self, text: &str) {
        fs::write(self.scratch.root.join("auth-answer"), text).unwrap();
    }

    /// Whether `check-auth` fails from now on.
    pub fn fail_auth(&self, fails: bool) {
        let marker = self.scratch.root.join("auth-fails");
        if fails {
            fs::write(marker, "x").unwrap();
        } else {
            let _ = fs::remove_file(marker);
        }
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.scratch.log_path()).unwrap_or_default()
    }

    /// For a Core started with the system's watcher: writes `text` to `path` again and again,
    /// until `seen` holds, so a change the system reports late, or before the watcher was
    /// listening, is not missed. The deadline says the system never answered.
    pub fn write_until(&self, path: &Path, what: &str, seen: impl Fn(&Running) -> bool) {
        let tries = AtomicUsize::new(0);
        let end = Instant::now() + WAIT;
        loop {
            let n = tries.fetch_add(1, Ordering::SeqCst);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("# Change {n}\n")).unwrap();
            if until(Duration::from_millis(400), || seen(self)) {
                return;
            }
            assert!(
                Instant::now() < end,
                "the system never answered: timed out waiting for {what}"
            );
        }
    }

    /// For a Core started with a [`FakeWatch`]: writes the file `relative` under `root` and tells
    /// the watch of `root` that it changed.
    pub fn write_and_report(&self, root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        self.watch.file_changed(root, relative);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // A test that failed with a stand-in commit or sync still waiting: the shutdown below
            // waits for such a child up to the ceiling, which a test may have set to an hour, and a
            // program killed in the meantime would leave the child behind. The fleet signals only
            // the groups it started itself.
            self.core.fleet().kill_all();
        }
        self.core.shutdown();
        // A setup that was left waiting would otherwise outlive the test.
        self.watch.release();
    }
}

/// A folder that git takes for a repository, with `email` as its `user.email` when given.
pub fn make_repository(root: &Path, email: Option<&str>) {
    let git = root.join(".git");
    fs::create_dir_all(git.join("objects")).unwrap();
    fs::create_dir_all(git.join("refs")).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    set_email(root, email);
}

/// Gives the library a sync remote in the scratch folder and the remote-tracking branch
/// `arbor/main`, which a conflict that a sync left names.
pub fn add_sync_branch(scratch: &Scratch, root: &Path) {
    let git = |args: &[&str]| {
        let out = test_git(scratch).run(Some(root), args, &[]).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
        out.stdout_lossy().trim().to_string()
    };
    let address = scratch.root.join("remote.git").display().to_string();
    git(&["remote", "add", "arbor", &address]);
    // The branch only has to be there: an empty tree stands in for its commit.
    let tree = git(&["mktree"]);
    git(&["update-ref", "refs/remotes/arbor/main", &tree]);
}

/// Sets the library's own `user.email`, or leaves it without one.
pub fn set_email(root: &Path, email: Option<&str>) {
    let text = match email {
        Some(email) => {
            format!("[core]\n\trepositoryformatversion = 0\n[user]\n\temail = {email}\n")
        }
        None => "[core]\n\trepositoryformatversion = 0\n".to_string(),
    } + crate::common::NO_BACKGROUND_GIT;
    fs::write(root.join(".git").join("config"), text).unwrap();
}

/// Holds the watch thread of `root` inside the sink, as an event for it is told, until the
/// returned sender is used (or dropped): the thread can't end before.
pub fn hold_the_watch_thread_of(run: &Running, root: &Path) -> std::sync::mpsc::Sender<()> {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (entered_tx, release_rx) = (Mutex::new(entered_tx), Mutex::new(release_rx));
    let root_held = root.to_path_buf();
    run.events.on_event(move |event| {
        if files_changed(event, &root_held) {
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv_timeout(WAIT);
        }
    });
    run.watch.file_changed(root, "held.pdf");
    entered_rx
        .recv_timeout(WAIT)
        .expect("the watch thread never reported");
    release_tx
}

/// Loads the settings, changes them and saves, as a screen does.
pub fn edit(core: &Core, change: impl FnOnce(&mut Settings)) -> Result<Saved, ApiError> {
    let loaded = core.settings()?;
    let mut edited = loaded.clone();
    change(&mut edited);
    core.save_settings(&SaveSettingsArgs { loaded, edited })
}

/// Makes `root` the active library of the settings and saves.
pub fn switch_to(core: &Core, root: &Path) -> Result<Saved, ApiError> {
    let path = root.to_string_lossy().into_owned();
    edit(core, |settings| settings.active_root = Some(path))
}

/// An Update job of class `class` in the library `root`, handed to Core's runner. Returns its id.
pub fn submit_update(core: &Core, root: &Path, class: &str, at: u128) -> String {
    let root_text = root.to_string_lossy().into_owned();
    let plan = json!({"selections": [], "courses": [class]}).to_string();
    let id = core
        .runner()
        .hub()
        .rows()
        .create(
            root,
            JobTrigger::Manual,
            "m",
            &plan,
            arbor_core::job_rows::RowStatus::Queued,
        )
        .unwrap();
    let ticket = JobTicket {
        id: id.0,
        scope: JobScope::Class {
            root: root_text.clone(),
            course: class.to_string(),
        },
        selected_at: at,
        kind: JobKind::Update,
        trigger: JobTrigger::Manual,
    };
    let id = ticket.id.clone();
    let spec = LaunchSpec::Update {
        root: root_text,
        model: "m".to_string(),
        provider: "claude".to_string(),
        selections: vec![Selection {
            path: format!("{class}/a.pdf"),
            ranges: None,
        }],
        courses: vec![class.to_string()],
        trigger: JobTrigger::Manual,
    };
    core.runner().submit(ticket, spec, class);
    id
}

/// Whether the job `id` has ended.
pub fn job_ended(events: &[CoreEvent], id: &str) -> bool {
    events
        .iter()
        .any(|event| matches!(event, CoreEvent::JobFinished { job, .. } if job.as_str() == id))
}
