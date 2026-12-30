//! Core: the backend the app starts once and runs for as long as it lives.
//!
//! [`Core::start`] makes everything the backend needs from what the app hands it ([`CoreConfig`]):
//! the log file, the settings, the job hub and runner, the folder watch, the caches and the
//! background sign-in refresh. It starts even when a library, its database or the watch is broken:
//! what can't start is logged and, where a window should say so, sent as a
//! [`CoreEvent::WatchError`], and Core runs without that part. Its one error is a settings folder
//! that can't be made.
//!
//! # What `start` does itself, and what it leaves to threads
//!
//! On the caller's thread: make the settings folder, open the log, read the settings (the file is
//! read once, and not again until it changes), make the hub and the runner, begin the folder watch
//! of the active library, set the cap and take a first look at every library the settings list
//! ([`JobHub::startup_library`]: remove a marker a crash left, hold a library with an open sync
//! conflict, run a sync that was owed), and start the threads. A `Next` that look returns is
//! advanced before `start` returns, so no job can start ahead of a conflict hold. A library whose
//! folder is gone is not made, and does not disturb the others. These are file operations on the
//! libraries; a library on a volume that hangs holds `start` up.
//!
//! The watch is begun first, there and not on a thread, under the lock that says a start was made:
//! a save that moves the watch to another library makes that start first when it has not been
//! made, and so moves the watch after it, never before. Beginning it takes no time: its folder is
//! looked at and the system's file-event service asked on the watch's own thread, so `start`
//! returns at once even when that service does not answer (see the [`watch`](self::watch) module).
//!
//! On threads: the folder watch of the active library, the check that its search database opens
//! (it waits up to five seconds for a locked database, and says nothing about a library that is no
//! longer the active one), the start of the Python worker, and the sign-in refresh. None of them
//! is waited for.
//!
//! # What Core does by itself
//!
//! One more thread takes the events of the jobs and the libraries, one at a time, in the order they
//! arrive: it starts the flashcards and the quiz that follow an Update, and names the sources of a
//! library at start, the first time a library is the active one, and each time it goes from busy
//! to idle after a job ran in it (see the [`follow_up`] module). It is the only writer of the
//! state it keeps, and its input is an unbounded channel, so handing it an event never blocks the
//! hub, the watch, the sink's caller or the window's thread. The slow part of each event (a
//! sign-in check, a read of a library file, a call of the worker) runs on a helper thread of its
//! own. This thread is not counted in [`Core::background_threads`]; [`Core::shutdown`] waits for
//! it with the others.
//!
//! # Caches
//!
//! Core keeps three: the settings (re-read when the file's modified time or size changes), the git
//! email of each library, and the titles of digests. See [`caches`](self::caches) for how they are
//! dropped. A value whose reading began before a drop is never kept after it, and a title is kept
//! only while the folder watch of its library runs, which is asked again when the title is put in.
//! A switch of library moves the watch first and drops the titles after, so the titles' lock is
//! always taken before the watch's locks and never after them.
//!
//! # Calls
//!
//! [`Core::call`] runs one api call on a pool of four threads or on a thread of its own, and turns
//! a panic in it into `Io` "Internal error: <message>" (see [`crate::calls`] and
//! [`crate::guard`]). A job's panic fails that job the same way, and a panic on one of Core's own
//! threads is caught for the event it happened in and the thread goes on.
//!
//! # Threads and the end
//!
//! Core's threads hold none of the handles the app holds, so a `Core` that is dropped ends them
//! too, and its children with them (as [`Core::quit_now`] does). [`Core::begin_quit`],
//! [`Core::shutdown`] and `quit_now` are the ends; the [`quit`] module says what each does and how
//! long it may take. The threads' handles stay where they are counted ([`Core::watcher_threads`],
//! [`Core::background_threads`]), so a thread that is still alive when `shutdown` returns (a
//! watcher whose setup never answers, or the thread that asks the jobs to stop, stuck on a lock
//! of a library) is still counted.

mod auto_name;
mod auto_update;
mod caches;
mod chat;
mod follow_up;
mod grades;
mod quit;
mod signin;
mod watch;
mod watch_ignore;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use serde_json::Value;

pub use caches::markdown_title;
pub use quit::{CLOSE_WAIT, JOB_END_WAIT, SAVE_WAIT};
pub use signin::SignInCheck;
pub use watch::{WatchFeed, WatchSetup};

use caches::{DigestTitles, DropTitlesFirst, GitEmails};
use chat::Answers;
pub use grades::GradeHold;
use grades::Grades;
use quit::Quit;
use signin::{effective_provider, SignIn};
use watch::{notify_setup, WatchHub, SETUP_LIMIT};
use watch_ignore::WatchIgnore;
pub(crate) use watch_ignore::Window;

use crate::api::library::{FolderOpener, RefusingOpener, SystemOpener};
use crate::auth_cache::AuthCache;
use crate::calls::{Call, Calls, How, QUITTING};
use crate::clock::Clock;
use crate::config::CoreConfig;
use crate::db::with_connection;
use crate::dictation::{self, Dictation, Waits};
use crate::error::ApiError;
use crate::events::{CoreEvent, EventSink};
use crate::git::Git;
use crate::guard;
use crate::job_hub::JobHub;
use crate::job_lines::Limits;
use crate::job_runner::{JobRunner, RunnerConfig};
use crate::library_paths::{UserArea, UserNames};
use crate::log::{Level, LogWriter};
use crate::pending_writes::{self, PendingWrites};
use crate::process::path::ToolPath;
use crate::process::Fleet;
use crate::provider_choice::override_for;
use crate::python::{Links, PythonBridge};
use crate::secrets::SecretStore;
use crate::settings::{
    normalize_settings, SaveSettingsArgs, Saved, Settings, SettingsStore, DEFAULT_MAX_RUNNING_JOBS,
};
use crate::usage_cache::UsageCache;

/// How long [`Core::shutdown`] gives, past the quit's ceiling (or past its own call, when that
/// comes later), for everything it waits for after the ceiling: the bridge's stop, the last save of
/// the grade queue, and the watch, the refresh, the start thread and the thread that asks the jobs
/// to stop to end once they have been told to. It is one deadline: each of those waits gets what is
/// left of it.
pub const THREAD_WAIT: Duration = Duration::from_secs(2);

/// The backend. Made by [`Core::start`], ended by [`Core::shutdown`].
pub struct Core {
    inner: Arc<Inner>,
    /// True for the one `start` makes, whose drop ends Core; false for a handle an api call is
    /// given to work with, which ends nothing.
    owner: bool,
}

/// What stands in for the look at the disk that the follow-up thread's helpers take: it runs
/// before each look, with the path asked about.
#[doc(hidden)]
pub type LibraryLook = Arc<dyn Fn(&Path) + Send + Sync>;

struct Inner {
    log: Arc<LogWriter>,
    settings: Arc<SettingsStore>,
    /// Where Core's parts send events: drops the digest titles first when an event makes them
    /// stale, then passes it to the app's sink.
    sink: Arc<dyn EventSink>,
    auth: Arc<AuthCache>,
    bridge: PythonBridge,
    runner: JobRunner,
    git: Git,
    emails: GitEmails,
    titles: Arc<DigestTitles>,
    watch: WatchHub,
    signin: Arc<SignIn>,
    quit_grace: Duration,
    /// How long a quit may take in all, counted from its start.
    quit_ceiling: Duration,
    /// Where the api calls run.
    calls: Calls,
    /// The grade queue's file.
    pending: Arc<PendingWrites>,
    /// The lanes that send what is in it.
    grades: Grades,
    /// Every child Core starts, so that a quit can end them.
    fleet: Fleet,
    /// What the quit has done so far.
    quit: Arc<Quit>,
    /// The chat answers that are going.
    answers: Answers,
    /// The speech-to-text session, one at a time.
    dictation: Dictation,
    /// The thread of the follow-ups after a job, the auto-update and the auto-naming, and where
    /// events for it go.
    follow_ups: follow_up::Handle,
    /// The windows in which Core's own file moves make the folder watch not believed.
    ignore: Arc<WatchIgnore>,
    /// What stands in for the look at the disk the helpers of the follow-up thread take, for a test
    /// that makes it hang.
    library_look: Mutex<Option<LibraryLook>>,
    /// How many saves have landed: each takes the next number under the settings lock, so the
    /// numbers follow the order the saves landed in. The marks of a library that left carry the
    /// number of the save that made them ([`JobRunner::leave`]).
    saves: AtomicU64,
    /// Where API keys are kept.
    secrets: Arc<dyn SecretStore>,
    /// The last usage answer of each provider.
    usage: UsageCache,
    /// What the clock says, for what the api dates.
    clock: Arc<dyn Clock>,
    /// How long the api's waits for a lock are.
    lock_waits: LockWaits,
    /// The folder the files a worker command reads are made in (a list of picked paths).
    job_files: PathBuf,
    /// What opens a folder in the system's file manager.
    opener: Mutex<Arc<dyn FolderOpener>>,
    /// Whether what a start does has been made for the settings: false while the file was
    /// unreadable at start. Held while the watch of the active library is begun, and never while
    /// the sink is called.
    started: Mutex<bool>,
    /// The threads that are not the watch's or a sign-in check's; kept for as long as Core is, so
    /// that they can be counted.
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Set when Core is ending: nothing new is started and nothing more is announced.
    closed: AtomicBool,
    /// Held by a shutdown from its start to its end; true once one has ended.
    shut_down: Mutex<bool>,
}

/// The waits for the locks an api call takes, from [`crate::Timings`].
#[derive(Clone, Copy)]
pub(crate) struct LockWaits {
    pub(crate) import_repo_lock: Duration,
    pub(crate) flags_lock: Duration,
}

/// A start whose watch is begun and whose rest is still to be done ([`Inner::finish_start`]).
struct BegunStart {
    active: Option<PathBuf>,
    /// What the sink must be told when no thread could be made for the watch.
    unwatched: Option<CoreEvent>,
}

/// What a save leaves to be done once the settings lock is let go.
#[derive(Default)]
struct Owed {
    /// The start this save was the first to make.
    start: Option<BegunStart>,
    /// What the sink must be told when no thread could be made for the watch it moved.
    unwatched: Option<CoreEvent>,
    /// The libraries this save dropped from the settings: what belongs to each is ended once the
    /// settings lock is let go, as that waits for the hub and asks the disk
    /// ([`Inner::libraries_left`]).
    removed: Vec<String>,
    /// The number this save took when it landed ([`Inner::saves`]).
    landed: u64,
}

/// Core's answer to what the user's folder in a library is called: the email git has for the
/// library, remembered until a save. See [`Core::user_names`].
pub struct CoreUserNames<'a> {
    emails: &'a GitEmails,
    git: &'a Git,
}

impl UserNames for CoreUserNames<'_> {
    fn dirname(&self, root: &Path) -> Result<String, ApiError> {
        self.emails.dirname(self.git, root)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Core {
    /// Starts the backend. See the module's text for what happens here and what on threads.
    ///
    /// Errors: `Io` when the settings folder can't be made. Everything else that goes wrong is
    /// logged, sent as an event where a window should say so, and leaves Core running without
    /// that part.
    pub fn start(config: CoreConfig) -> Result<Arc<Core>, ApiError> {
        Core::start_with(
            config,
            notify_setup(),
            SETUP_LIMIT,
            dictation::system_parts(),
        )
    }

    /// Starts the backend as [`Core::start`] does, with `setup` in place of the system's file
    /// watcher, and `setup_limit` as the time a watcher may take to start before the window is
    /// told it is slow. For a test of Core that must not depend on the system's file-event
    /// service: the test hands `setup` the events its watch should see.
    #[doc(hidden)]
    pub fn start_with_watch(
        config: CoreConfig,
        setup: WatchSetup,
        setup_limit: Duration,
    ) -> Result<Arc<Core>, ApiError> {
        Core::start_with(config, setup, setup_limit, dictation::system_parts())
    }

    /// Starts the backend as [`Core::start_with_watch`] does, with `dictation` in place of the
    /// system's speech recogniser, microphone and timers. For a test of dictation: the system's
    /// own looks at its program's bundle before it asks anything (see [`dictation::Platform`]),
    /// and a test program has none.
    #[doc(hidden)]
    pub fn start_with_dictation(
        config: CoreConfig,
        setup: WatchSetup,
        setup_limit: Duration,
        dictation: dictation::Parts,
    ) -> Result<Arc<Core>, ApiError> {
        Core::start_with(config, setup, setup_limit, dictation)
    }

    fn start_with(
        config: CoreConfig,
        setup: WatchSetup,
        setup_limit: Duration,
        dictation_parts: dictation::Parts,
    ) -> Result<Arc<Core>, ApiError> {
        let CoreConfig {
            dirs,
            secrets,
            sink,
            notifier,
            main,
            python,
            quit_grace,
            timings,
            clock,
            block_remote_api,
        } = config;

        let folder = dirs.config();
        fs::create_dir_all(folder).map_err(|e| {
            ApiError::io(format!(
                "could not make the settings folder {}: {e}",
                folder.display()
            ))
        })?;
        let app_clock = clock.clone();
        let app_secrets = secrets.clone();
        // A program that was given a test bridge is a test, and no test opens a folder.
        let opener: Arc<dyn FolderOpener> = if python.test_home().is_some() {
            Arc::new(RefusingOpener)
        } else {
            Arc::new(SystemOpener)
        };
        let log = LogWriter::open(&dirs, Level::from_environment(), clock.clone());
        let pending = PendingWrites::open(folder.join(pending_writes::FILE), log.clone());
        let left_by_the_last_run = pending.snapshot();
        let fleet = Fleet::new();
        python.connect_fleet(fleet.clone());
        let settings = Arc::new(SettingsStore::new(&dirs, log.clone()));
        let first = settings.get();
        let cap = first
            .as_ref()
            .map_or(DEFAULT_MAX_RUNNING_JOBS, |s| s.max_running_jobs);

        let titles = Arc::new(DigestTitles::new());
        let (follow_ups, follow_up_events) = follow_up::Handle::new();
        let ignore = WatchIgnore::new(timings.watch_ignore);
        let sink: Arc<dyn EventSink> = follow_ups.tap(
            Arc::new(DropTitlesFirst::new(sink, titles.clone())),
            ignore.clone(),
        );
        let auth = Arc::new(AuthCache::new());
        let hub = Arc::new(JobHub::new(
            usize::from(cap),
            sink.clone(),
            log.clone(),
            clock.clone(),
        ));
        python.connect(Links {
            secrets,
            log: log.clone(),
            settings: {
                let settings = settings.clone();
                Arc::new(move || settings.current())
            },
            clock,
            block_remote_api,
        });
        let runner = JobRunner::new(RunnerConfig {
            hub,
            bridge: python.clone(),
            notifier,
            log: log.clone(),
            auth: auth.clone(),
            files: dirs.cache().join("job-files"),
            lines: Limits::default(),
        });
        let git = match python.test_home() {
            Some(home) => Git::for_test(home, timings.git_deadline),
            // The login shell's `PATH`: Core looks for no home folder of its own.
            None => Git::new(timings.git_deadline, ToolPath::app(None)),
        }
        .with_fleet(fleet.clone());
        let signin = Arc::new(SignIn::new(
            auth.clone(),
            python.clone(),
            sink.clone(),
            log.clone(),
        ));
        let dictation = Dictation::new(
            main,
            sink.clone(),
            log.clone(),
            dictation_parts,
            Waits {
                auto_stop: timings.dictation_auto_stop,
                final_wait: timings.dictation_final_wait,
            },
        );
        let calls = Calls::new(log.clone());
        let inner = Arc::new(Inner {
            watch: WatchHub::new(
                sink.clone(),
                titles.clone(),
                log.clone(),
                timings.watch_debounce,
                timings.watch_expiry,
                setup,
                setup_limit,
            ),
            log,
            settings: settings.clone(),
            sink,
            auth,
            bridge: python,
            runner,
            git,
            emails: GitEmails::new(),
            titles,
            signin: signin.clone(),
            quit_grace,
            quit_ceiling: timings.quit_ceiling,
            calls,
            pending,
            grades: Grades::new(timings.grade_retry, &left_by_the_last_run),
            fleet,
            quit: Arc::new(Quit::new()),
            answers: Answers::default(),
            dictation,
            follow_ups,
            ignore,
            library_look: Mutex::new(None),
            saves: AtomicU64::new(0),
            secrets: app_secrets,
            usage: UsageCache::new(),
            clock: app_clock,
            lock_waits: LockWaits {
                import_repo_lock: timings.import_repo_lock,
                flags_lock: timings.flags_lock,
            },
            job_files: dirs.cache().join("job-files"),
            opener: Mutex::new(opener),
            started: Mutex::new(false),
            threads: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            shut_down: Mutex::new(false),
        });

        inner.start_follow_ups(follow_up_events, &timings);
        match first {
            Ok(settings) => inner.ensure_started(&settings),
            Err(error) => inner.log.log(
                Level::Warn,
                "core",
                &format!("started without the settings: {error}"),
            ),
        }
        inner.spawn("arbor-signin", {
            let every = timings.auth_refresh;
            move || signin.refresh_loop(&settings, every)
        });
        Ok(Arc::new(Core { inner, owner: true }))
    }

    /// A handle to this Core for a body an api call runs on another thread. Dropping it ends
    /// nothing: only the `Core` that `start` made ends Core when it is dropped.
    pub(crate) fn share(&self) -> Core {
        Core {
            inner: self.inner.clone(),
            owner: false,
        }
    }

    /// The log file's writer, which the app uses for its own lines and for its panic hook.
    pub fn log(&self) -> &Arc<LogWriter> {
        &self.inner.log
    }

    /// Waits, up to `limit`, until the thread of the follow-ups and the auto-naming has handled
    /// every event the hub and the settings handed it so far and no auto-naming call is out. For a
    /// test that must show an event had no effect: the answer says the thread has looked at it.
    #[doc(hidden)]
    pub fn wait_follow_ups_settled(&self, limit: Duration) -> bool {
        self.inner.follow_ups.settled(limit)
    }

    /// Waits, up to `limit`, until the thread of the follow-ups has handled every event handed to
    /// it so far, whatever auto-naming call or plan is out. For a test that must show what the
    /// thread did with an event while a call it started is still out.
    #[doc(hidden)]
    pub fn wait_follow_ups_looked_at(&self, limit: Duration) -> bool {
        self.inner.follow_ups.looked_at(limit)
    }

    /// Puts `look` in place of the look at the disk that the helpers of the follow-up thread take
    /// to tell one folder from another (it runs before each look, with the path asked about). For
    /// a test that makes a library's look hang, as a drive that does not answer does.
    #[doc(hidden)]
    pub fn set_library_look_hook(&self, look: Option<LibraryLook>) {
        *lock(&self.inner.library_look) = look;
    }

    /// Opens the window of the library at `root` in which its folder watch is not believed, for a
    /// call of the api that may move files. The window is renewed when the value is dropped (the
    /// reports that follow the call's last move are covered) or given back with
    /// [`Window::lift`] (the call moved nothing).
    pub(crate) fn watch_window(&self, root: &Path) -> Window {
        let mut names = vec![root.to_path_buf()];
        let resolved = chat::library_key(root);
        if resolved != root {
            names.push(resolved);
        }
        self.inner.ignore.open(names)
    }

    /// Whether the folder watch of the library named `root` is not believed now. For a test.
    #[doc(hidden)]
    pub fn watch_window_open(&self, root: &Path) -> bool {
        self.inner.ignore.is_open(root)
    }

    /// An Add files import into the library at `root` ended: the library wants a plan.
    pub(crate) fn imported(&self, root: &Path) {
        self.inner.follow_ups.imported(root);
    }

    /// Whether the thread of the follow-ups and the auto-naming has not ended. It is not one of
    /// [`Core::background_threads`], and [`Core::shutdown`] waits for it.
    #[doc(hidden)]
    pub fn follow_up_thread_running(&self) -> bool {
        self.inner.follow_ups.alive()
    }

    /// The job runner, and through it the hub and the job rows.
    pub fn runner(&self) -> &JobRunner {
        &self.inner.runner
    }

    /// The settings, read again only when the file has changed. A file that could not be read when
    /// Core started and now can be gets its start (the watch and the first look at the libraries),
    /// as a start would have made it, unless a quit has begun or Core has ended: then it gets none.
    /// The grades a past run left are sent only by that start, so an app that starts with settings
    /// it cannot read has to read them again.
    pub fn settings(&self) -> Result<Settings, ApiError> {
        let settings = self.inner.settings.get()?;
        self.inner.ensure_started(&settings);
        Ok(settings)
    }

    /// Saves the settings a screen edited, and does what must follow. What has to happen together
    /// with the save happens in the order the saves landed, before another save starts:
    ///
    /// * the git emails are dropped;
    /// * when this save changed the active library in the file (its value before and after the
    ///   save), or the screen itself edited it (`args.edited` against `args.loaded`), the watch
    ///   moves to the library now active, or stops when there is none, and then the digest titles
    ///   are dropped. A change another app makes to the file, with neither, takes effect at the
    ///   next start;
    /// * a change of the settings' provider or of the active library's override of it drops what
    ///   is known of the providers' sign-in and has the refresh look at once; when only the
    ///   library changed, and with it the provider, the refresh looks at once and nothing is
    ///   dropped.
    ///
    /// Then, with no lock held, comes what may wait for the hub or tells the app's sink: the cap of
    /// running jobs is set to what the settings say now, and what it frees is started. When the
    /// settings file could not be read at start and this save is the first to find it readable, the
    /// rest of the start is made here too. A second save, made while the first is on its way, waits
    /// only for the first part of the first, which is quick; it does not wait for the hub, which a
    /// reconcile of a library's jobs can hold for up to the database's busy timeout.
    pub fn save_settings(&self, args: &SaveSettingsArgs) -> Result<Saved, ApiError> {
        let inner = &self.inner;
        let mut owed = Owed::default();
        let saved = inner
            .settings
            .save(args, |saved| owed = inner.after_save(args, saved))?;
        if let Some(event) = owed.unwatched {
            inner.sink.send(event);
        }
        inner.libraries_left(&owed.removed, owed.landed);
        inner.libraries_added(&saved, owed.landed);
        match owed.start {
            Some(begun) => inner.finish_start(&saved.settings, begun),
            None => inner.apply_cap(),
        }
        Ok(saved)
    }

    /// The key of `provider` was saved or cleared: what is known of its sign-in is dropped, and
    /// the refresh looks at once.
    pub fn key_changed(&self, provider: &str) {
        self.inner.auth.key_changed(provider);
        self.inner.signin.changed(&[provider]);
    }

    /// Runs one sign-in check of `provider`. `None` when a background check was skipped; see
    /// [`SignInCheck`].
    pub fn check_sign_in(
        &self,
        provider: &str,
        how: SignInCheck,
    ) -> Option<Result<Value, ApiError>> {
        self.inner.signin.check(provider, how)
    }

    /// The forced sign-in check every job, chat and study plan makes before it starts anything:
    /// `Ok` when `provider` is signed in. See [`SignIn::require`](signin::SignIn::require) for the
    /// errors.
    pub fn require_sign_in(&self, provider: &str) -> Result<(), ApiError> {
        if self.is_quitting() {
            return Err(ApiError::busy(crate::calls::QUITTING));
        }
        self.inner.signin.require(provider)
    }

    /// The library's own provider changed (Core wrote it, or its watch saw the file change): the
    /// refresh looks at once.
    pub fn library_provider_changed(&self) {
        self.inner.signin.nudge();
    }

    /// The library at `root` and this user's folder in it, whose name is git's `user.email` there.
    /// Git is asked once for each library until the cache is dropped (see [`Core::save_settings`]).
    ///
    /// Errors: `Io` when git can't be run or takes too long; nothing is kept then.
    pub fn user_area(&self, root: &Path) -> Result<UserArea, ApiError> {
        UserArea::open(&self.user_names(), root)
    }

    /// Where the name of the user's folder in a library comes from: git's `user.email`, asked once
    /// for each library until a save drops it. The chat threads, the reading state and the usage
    /// summary take it as their `names`, so none of them starts `git` for every call.
    pub fn user_names(&self) -> CoreUserNames<'_> {
        CoreUserNames {
            emails: &self.inner.emails,
            git: &self.inner.git,
        }
    }

    /// The title of the digest file `digest` of the library at `root`, or `None` when it has none
    /// or can't be read. Kept only while the folder watch of that library runs, since nothing
    /// else would notice the file change: whether it runs is asked again when the title is put in
    /// (see [`caches`](self::caches) for the order of the locks), and a switch of library moves
    /// the watch before it drops the titles.
    pub fn digest_title(&self, root: &Path, digest: &Path) -> Option<String> {
        self.inner
            .titles
            .title(digest, || self.inner.watch.is_watching(root))
    }

    /// The library whose folder is watched, once the watcher is set up.
    pub fn watched_root(&self) -> Option<PathBuf> {
        self.inner.watch.watched()
    }

    /// How many folder-watch threads have not ended: one for the library watched, and for a moment
    /// two when the watch has just moved.
    pub fn watcher_threads(&self) -> usize {
        self.inner.watch.threads_running()
    }

    /// How many of Core's other threads have not ended: the sign-in refresh, the start thread, the
    /// thread that asks the jobs to stop when Arbor quits, the sign-in checks and the chat answers.
    pub fn background_threads(&self) -> usize {
        self.inner.background_running()
    }

    /// Starts listening to the microphone and turning speech into [`CoreEvent::Dictation`]s:
    /// `Listening`, then `Partial`s, then one terminal `Final` or `Error`. See [`Dictation`].
    ///
    /// Errors: `Busy` "Dictation is already running." while a session is, and `Busy` "Arbor is
    /// quitting." once Core is ending.
    pub fn start_dictation(&self) -> Result<(), ApiError> {
        if self.inner.quit.refusing() {
            return Err(ApiError::busy(QUITTING));
        }
        self.inner.dictation.start()
    }

    /// Asks the session for its final text. Does nothing when none runs.
    pub fn stop_dictation(&self) {
        self.inner.dictation.stop();
    }

    /// Ends the session and sends nothing. Does nothing when none runs.
    pub fn cancel_dictation(&self) {
        self.inner.dictation.cancel();
    }

    /// Opens the System Settings pane named `pane` (`microphone`, `speech` or `dictation`).
    ///
    /// Errors: `Invalid` for any other name, `Busy` once Core is ending, `Io` when the pane can't
    /// be opened.
    pub fn open_privacy_settings(&self, pane: &str) -> Result<(), ApiError> {
        if self.inner.quit.refusing() {
            return Err(ApiError::busy(QUITTING));
        }
        self.inner.dictation.open_privacy_settings(pane)
    }

    /// Whether a dictation session is running.
    pub fn dictation_running(&self) -> bool {
        self.inner.dictation.running()
    }

    /// Runs one api call, `name` for the log, on the thread `how` says, and returns at once with
    /// the call to wait on ([`Call::wait`]). A panic in `f` fails only this call, as `Io`
    /// "Internal error: <message>". A call on the pool never waits for another call on the pool
    /// (the pool's four threads could all be waiting, with what they wait for still queued): `f`
    /// calls the function the other call runs, or the call is made `How::own`. Once Arbor is
    /// quitting, a call that does not answer while quitting (see
    /// [`How::answering_while_quitting`]) is refused as `Busy` "Arbor is quitting." without
    /// running: one made after the quit began at once, and one that was made before it and still
    /// waits for a thread when its turn comes, which is looked at again just before its work
    /// begins, on the pool and on a thread of its own alike.
    pub fn call<T: Send + 'static>(
        &self,
        name: &str,
        how: How,
        f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
    ) -> Call<T> {
        let quit = self.inner.quit.clone();
        let refused = move || !how.answers_while_quitting && quit.refusing();
        if refused() {
            return Call::ready(Err(ApiError::busy(QUITTING)));
        }
        let calls = self.inner.calls.clone();
        self.inner.calls.run(how.thread, name, move || {
            // A quit gives a call at work its grace, as it does a job.
            let _under_way = (!how.answers_while_quitting).then(|| calls.under_way());
            if refused() {
                return Err(ApiError::busy(QUITTING));
            }
            f()
        })
    }

    /// The sign-in answer kept for `provider`, when one is fresh enough (see [`AuthCache::get`]).
    /// Starts nothing.
    pub(crate) fn cached_sign_in(&self, provider: &str) -> Option<Value> {
        self.inner
            .auth
            .get(provider, std::time::Instant::now(), false)
    }

    /// Starts watching the library at `root` for file changes, and stops watching the one before.
    /// Tells the app's sink when no thread could be made for it (see [`CoreEvent::WatchError`]).
    pub(crate) fn start_watch(&self, root: &Path) {
        if let Some(event) = self.inner.watch.start(root) {
            self.inner.sink.send(event);
        }
    }

    /// Where API keys are kept.
    pub(crate) fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.inner.secrets
    }

    /// The usage answers kept for the providers.
    pub(crate) fn usage_cache(&self) -> &UsageCache {
        &self.inner.usage
    }

    /// The clock the api dates what it writes and reads by.
    pub(crate) fn clock(&self) -> &dyn Clock {
        self.inner.clock.as_ref()
    }

    /// The runner of `git` Core uses, which a quit ends.
    pub(crate) fn git(&self) -> &Git {
        &self.inner.git
    }

    /// The Python worker's bridge.
    pub(crate) fn bridge(&self) -> &PythonBridge {
        &self.inner.bridge
    }

    /// How long an import waits for the repo lock and for the flags lock.
    pub(crate) fn lock_waits(&self) -> LockWaits {
        self.inner.lock_waits
    }

    /// The folder a worker command's own input files are made in.
    pub(crate) fn job_files(&self) -> &Path {
        &self.inner.job_files
    }

    /// What opens a folder: the system's, unless a test has put its own in place.
    pub(crate) fn folder_opener(&self) -> Arc<dyn FolderOpener> {
        lock(&self.inner.opener).clone()
    }

    /// Puts `opener` in place of what opens a folder. For a test, which gives it a recorder.
    #[doc(hidden)]
    pub fn set_folder_opener(&self, opener: Arc<dyn FolderOpener>) {
        *lock(&self.inner.opener) = opener;
    }

    /// The grade queue's file. The queue's lanes change it through [`PendingWrites::change`]; the
    /// quit and the shutdown save it.
    pub fn pending_writes(&self) -> &Arc<PendingWrites> {
        &self.inner.pending
    }

    /// The children Core has started. For a test that holds a start open or looks at what is
    /// running.
    #[doc(hidden)]
    pub fn fleet(&self) -> &Fleet {
        &self.inner.fleet
    }

    /// Whether Arbor is quitting: new work is refused.
    pub fn is_quitting(&self) -> bool {
        self.inner.quit.refusing()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        if !self.owner {
            return;
        }
        // A Core that goes without a shutdown ends as a `quit_now` ends it: its children are
        // killed (a worker would otherwise run on for as long as it likes), its queue saved. Core's
        // threads end by themselves once told; nothing here waits for them.
        self.inner.quit_now();
        self.inner.dictation.end_for_quit();
        self.inner.stop_background();
        self.inner.watch.close();
        self.inner.calls.close();
    }
}

impl Inner {
    /// Starts a thread of Core's and keeps its handle, so that it is counted until it ends. The
    /// error, when the system could not make the thread, is the caller's to tell.
    fn try_spawn(&self, name: &str, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let thread = Builder::new().name(name.to_string()).spawn(body)?;
        let mut threads = lock(&self.threads);
        // The handle of a thread that has ended counts for nothing, and one is made for each
        // answer.
        threads.retain(|kept| !kept.is_finished());
        threads.push(thread);
        Ok(())
    }

    /// [`Inner::try_spawn`], with the error in the log.
    fn spawn(&self, name: &str, body: impl FnOnce() + Send + 'static) {
        if let Err(error) = self.try_spawn(name, body) {
            self.log.log(
                Level::Error,
                "core",
                &format!("could not start the thread {name}: {error}"),
            );
        }
    }

    fn stop_background(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.follow_ups.stop();
        self.signin.stop();
    }

    /// How many of the threads that are not the watch's have not ended, the sign-in checks
    /// included.
    fn background_running(&self) -> usize {
        let running = lock(&self.threads)
            .iter()
            .filter(|thread| !thread.is_finished())
            .count();
        running + self.signin.checks_running()
    }

    /// Whether any thread of Core's, the watch's included, has not ended.
    fn threads_alive(&self) -> bool {
        self.watch.threads_running() > 0 || self.background_running() > 0 || self.follow_ups.alive()
    }

    /// A handle to Core for work Core's own threads do through the api: it ends nothing when it is
    /// dropped.
    pub(super) fn handle(self: &Arc<Self>) -> Core {
        Core {
            inner: self.clone(),
            owner: false,
        }
    }

    /// Does what a start does for `settings`, once: whichever of `start`, a read of the settings
    /// or a save finds the file readable first. Once a quit has begun, or Core has ended, none is
    /// made.
    fn ensure_started(self: &Arc<Self>, settings: &Settings) {
        if let Some(begun) = self.begin_start(settings) {
            self.finish_start(settings, begun);
        }
    }

    /// The part of a start that has its place among the saves: the watch of the active library.
    /// It is begun with the lock held that says the start was made, so whoever finds it made has
    /// the watch in place. `None` when the start was made before, and when a quit has begun or Core
    /// has ended, asked with that lock held: nothing new starts then, and the start is left to be
    /// made by a run that is not ending. Tells the sink nothing and waits for nothing slow; the
    /// caller owes [`Inner::finish_start`], with no lock held.
    fn begin_start(&self, settings: &Settings) -> Option<BegunStart> {
        let active = settings.active_root.clone().map(PathBuf::from);
        let mut started = lock(&self.started);
        if *started || self.quit.refusing() || self.closed.load(Ordering::SeqCst) {
            return None;
        }
        *started = true;
        let unwatched = active.as_deref().and_then(|root| self.watch.start(root));
        Some(BegunStart { active, unwatched })
    }

    /// The rest of a start: the cap, the first look at the libraries and the work of the start
    /// thread. It tells the sink and may wait for the hub, so no lock is held.
    fn finish_start(self: &Arc<Self>, settings: &Settings, begun: BegunStart) {
        // The library the app opens on is named once, as every library is the first time it is the
        // active one.
        if let Some(root) = &begun.active {
            self.follow_ups.active(root);
        }
        if let Some(event) = begun.unwatched {
            self.sink.send(event);
        }
        self.apply_cap();
        for library in &settings.knowledge_roots {
            self.runner
                .advance(self.runner.hub().startup_library(&library.path));
        }
        self.start_grades(
            settings
                .knowledge_roots
                .iter()
                .map(|library| PathBuf::from(&library.path))
                .collect(),
        );
        let inner = self.clone();
        self.spawn("arbor-start", move || {
            guard::catch_event(&inner.log, "making the start's slow parts", || {
                inner.start_slow_parts(begun.active)
            });
        });
    }

    /// What a start leaves to a thread: the Python worker and the check that the search database
    /// of the active library opens. A database that fails is logged and sent as a `WatchError`,
    /// unless that library is no longer the active one by then.
    fn start_slow_parts(&self, active: Option<PathBuf>) {
        self.bridge.prewarm();
        let Some(root) = active else { return };
        // A folder that is gone is the watch's to report.
        if !root.is_dir() {
            return;
        }
        if let Err(error) = with_connection(&root, &self.log, |_| Ok(())) {
            self.log.log(
                Level::Warn,
                "core",
                &format!(
                    "the search database of {} can't be opened: {error}",
                    root.display()
                ),
            );
            if self.is_active(&root) {
                self.sink.send(CoreEvent::WatchError {
                    root,
                    message: error.message,
                });
            }
        }
    }

    /// Whether `root` is still the active library, and Core is not ending.
    fn is_active(&self, root: &Path) -> bool {
        !self.closed.load(Ordering::SeqCst)
            && self
                .settings
                .current()
                .active_root
                .as_deref()
                .map(Path::new)
                == Some(root)
    }

    /// What follows a save, with the settings lock held: what must be done in the order the saves
    /// landed. A second save waits for all of this, so nothing here waits for a job, the hub or a
    /// library, and the app's sink is not called: it may save settings itself. What it returns is
    /// for the save to do once the lock is let go.
    fn after_save(&self, args: &SaveSettingsArgs, saved: &Saved) -> Owed {
        let landed = self.saves.fetch_add(1, Ordering::SeqCst) + 1;
        self.emails.drop_all();
        // A file that was unreadable at start and has now been replaced gets its start, before the
        // watch moves: a read that is making that start has put its watch in place by then.
        let start = self.begin_start(&saved.settings);
        let mut unwatched = None;
        // The save moved the active library when the file's value differs before and after it, or
        // when the screen itself edited it: the user may have picked the library that another app
        // had already put in the file, and the watch is not there yet. A change only another app
        // made to the file, with neither, takes effect at the next start.
        let moved = saved.previous.active_root != saved.settings.active_root
            || normalize_settings(args.loaded.clone()).active_root
                != normalize_settings(args.edited.clone()).active_root;
        if moved {
            match saved.settings.active_root.as_deref() {
                Some(root) => unwatched = self.watch.start(Path::new(root)),
                None => self.watch.stop(),
            }
            // After the watch has moved: a title read before the move is dropped here, and one
            // read after it is not kept, as the library is no longer watched.
            self.titles.drop_all();
            if let Some(root) = saved.settings.active_root.as_deref() {
                // A library is named the first time it is the active one, so after a switch too.
                self.follow_ups.active(Path::new(root));
            }
        }
        // What is known of a provider that was replaced is dropped also when the active library's
        // override hides the change: a later switch of library shows it.
        let (was, is) = (
            saved.previous.provider_id.trim(),
            saved.settings.provider_id.trim(),
        );
        self.auth.provider_changed(was, is);
        let (from, to) = (
            effective_provider(&saved.previous),
            effective_provider(&saved.settings),
        );
        let active = saved.settings.active_root.as_deref().unwrap_or_default();
        let override_of = |settings| {
            override_for(settings, Path::new(active)).map(|entry| entry.provider_id.clone())
        };
        let overridden = override_of(&saved.previous) != override_of(&saved.settings);
        if from != to {
            if was != is || overridden {
                self.auth.provider_changed(&from, &to);
                self.signin.changed(&[&from, &to]);
            } else {
                // Only the library changed, and with it the provider: the refresh looks at once.
                // What is known of either provider stays, and so does a refused Keychain read,
                // or every switch of library would bring the prompt back.
                self.signin.nudge();
            }
        } else if overridden || saved.previous.active_root != saved.settings.active_root {
            // The settings choose the same provider before and after, but the library's own file may
            // name another, which an override hides, and the new library may name its own: the
            // refresh looks at once, as for any other change of library.
            self.signin.nudge();
        }
        // A library that is listed is not one that left: what an earlier save marked as gone is
        // given back (a library removed and added back at once). This save is the newest to have
        // landed, so every mark there is now is an older save's, and all of them are taken back;
        // an older save that marks after this checks the settings itself ([`Inner::mark_left`]).
        for library in &saved.settings.knowledge_roots {
            self.runner.rejoin(Path::new(&library.path), landed);
        }
        // The libraries in `saved.removed_roots` are no longer listed. What is ended for them
        // waits for the hub and asks the disk, so it is [`Inner::libraries_left`]'s, once the lock
        // is let go. Here only what costs neither: the grade lanes of a library are marked, so
        // that nothing is sent from them from now on, and the follow-up thread is told, so that it
        // keeps nothing of it and starts nothing for it.
        for root in &saved.removed_roots {
            self.grades.library_removed(root);
            self.follow_ups.removed(Path::new(root));
        }
        Owed {
            start,
            unwatched,
            removed: saved.removed_roots.clone(),
            landed,
        }
    }

    /// What ends for the libraries a save dropped from the settings, in this order, with no lock of
    /// Core's held (it waits for the hub and looks at the disk): the library is marked as left
    /// (see [`Inner::mark_left`]); its jobs, waiting ones too, are cancelled; its chat answers are
    /// told to end and save nothing more; its search connection is closed (there is none to close:
    /// a search or a reindex opens its own connection and closes it with the call, so once the
    /// jobs and answers have ended no descriptor to the library is open); its queued and held
    /// grades are dropped, and a grade already being sent finishes. Nothing of the library starts
    /// afterwards: the hub's release of a job or an owed sync for it ends or does not run (see
    /// [`JobRunner::leave`]), and a follow-up, auto-name or auto-update already on its way finds
    /// the library gone when it asks.
    ///
    /// A folder that is still listed under another name (itself and a link to it) has not left:
    /// none of this is done for it, and its grades are kept. A library listed again by a save that
    /// came after (looked for on the disk just before each cancel) keeps what it started since.
    ///
    /// A running job is told to stop as `cancel_job` tells it: its worker looks between sources, so
    /// a job in its commit finishes the commit and then ends cancelled. A library whose drive does
    /// not answer holds the saving call here and not the settings lock: until it answers the
    /// library's jobs and answers run on.
    fn libraries_left(self: &Arc<Self>, removed: &[String], landed: u64) {
        if removed.is_empty() {
            return;
        }
        let gone = self.mark_left(removed, landed);
        // The name the settings gave the library a job's folder belongs to, and the name the disk
        // gives the folder, when that left.
        let is_gone = |name: &Path| {
            gone.iter()
                .find(|(root, resolved)| name == root || chat::library_key(name) == *resolved)
                .map(|(root, resolved)| (root.clone(), resolved.clone()))
        };
        // A library listed again by a later save is not touched.
        let still_gone = |library: &Path| self.still_gone(library);
        if !gone.is_empty() {
            self.runner.cancel_left(&is_gone, &still_gone, landed);
            for (root, resolved) in &gone {
                if self.still_gone(root) {
                    self.answers.cancel_library(root, resolved);
                }
            }
        }
        self.drop_grades_of(removed);
    }

    /// Marks each library of `removed` that has left as left, for the save numbered `landed`,
    /// under the name the settings gave it and under the name the disk gives its folder, and gives
    /// back the libraries it marked, each with that second name. A folder still listed under
    /// another name has not left and gets no mark.
    ///
    /// The marks are made before the runner lists the tickets of the jobs to cancel, and that order
    /// is what leaves no start unaccounted for: a start that has passed its last look but has no
    /// ticket yet when the list is read is not in it, and its job, made after the marks, meets
    /// them when it is released; a ticket made before the marks is in the list.
    fn mark_left(&self, removed: &[String], landed: u64) -> Vec<(PathBuf, PathBuf)> {
        let gone: Vec<(PathBuf, PathBuf)> = removed
            .iter()
            .map(PathBuf::from)
            .filter(|root| !self.is_listed(root))
            .map(|root| {
                let resolved = chat::library_key(&root);
                (root, resolved)
            })
            .collect();
        for (root, resolved) in &gone {
            self.runner.leave(root, root, resolved, landed);
            self.runner.leave(resolved, root, resolved, landed);
            // Asked after the marks, as `cancel_left` asks it after each of its own: a save that
            // listed the folder, under any name, since the look above has made its `rejoin` before
            // there was a mark to take back, so this save takes back its own. One that lists it
            // after this look finds the marks and takes them back itself. The marks of a newer
            // save, which dropped the library again, are not this save's to take back.
            if !self.still_gone(root) {
                self.runner.rejoin(root, landed);
            }
        }
        gone
    }

    /// What follows a save that listed libraries the settings did not list before, with no lock of
    /// Core's held. A folder that was removed under one name and is listed again under another
    /// (itself, then a link to it, or the other way) has marks that [`JobRunner::rejoin`], which
    /// compares names only while the settings are locked, did not match; the marks that carry the
    /// name the disk gives its folder are taken back here, those of the saves before this one
    /// (`landed` is this save's number). The disk is asked only for the libraries this save added,
    /// and only while a mark exists, so a drive that does not answer holds no save that has
    /// nothing to do with it.
    ///
    /// A save that drops the library again has a higher number: its marks are not taken back, whether
    /// it marks before or after this, so nothing is read or marked again here.
    fn libraries_added(&self, saved: &Saved, landed: u64) {
        let listed_before = |path: &str| {
            saved
                .previous
                .knowledge_roots
                .iter()
                .any(|library| library.path == path)
        };
        for library in &saved.settings.knowledge_roots {
            if listed_before(&library.path) {
                continue;
            }
            if !self.runner.has_left() {
                return;
            }
            let name = self.resolve(Path::new(&library.path));
            self.runner.rejoin(&name, landed - 1);
        }
    }

    /// Whether the settings list no library that is this folder now, under this name or another.
    /// Asks the disk, so no lock of Core's may be held.
    fn still_gone(&self, library: &Path) -> bool {
        !self.is_listed(library)
    }

    /// Sets the cap of running jobs to what the settings say, and starts what it frees. The
    /// settings are read once the hub is held (see [`JobHub::set_cap_to`]): a save that waits for
    /// the hub, which a reconcile of a library's jobs can hold for up to the database's busy
    /// timeout, sets the cap of the settings as they are when it gets the hub, so a save made
    /// meanwhile is never undone by it. Done with no lock of Core's held, because what the cap
    /// starts is announced to the app's sink on this thread.
    fn apply_cap(&self) {
        let hub = self.runner.hub();
        self.runner.advance(hub.set_cap_to(|| {
            self.settings
                .get()
                .ok()
                .map(|settings| usize::from(settings.max_running_jobs))
        }));
    }
}
