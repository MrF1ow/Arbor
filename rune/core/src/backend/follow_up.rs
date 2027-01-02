//! What Core does by itself when a job ends, files appear or a library goes quiet: the study jobs
//! that follow an Update, the auto-update of the active library, and the naming of sources after
//! their lectures. All run with or without a window.
//!
//! # One thread, one event at a time
//!
//! The sink's events pass through [`Tap`], which hands the ones it needs (a job started, a job
//! ended, a library's sync state, a watch report) to one Core thread, [`Worker::run`], and then to
//! the app. Handing over never blocks: it is a send on an unbounded channel. The settings and an
//! import hand it theirs the same way. The thread takes the events in the order they arrive and is
//! the only writer of the state behind them: the quizzes that wait for their flashcards
//! ([`QuizWait`]), the plans the auto-update wants ([`Plans`]) and the auto-naming of each library
//! ([`Names`]).
//!
//! The thread looks at no library folder. It knows a library by the name the settings or the event
//! gave and compares names; whatever has to be resolved (is this folder listed, is it the active
//! one) is resolved on a helper thread, as part of the work the helper does. So a library on a drive
//! that does not answer holds its own helper. What else it holds depends on the helper: the
//! thread does not wait for a naming or a plan helper, so that one holds nothing else. It does
//! wait for the helper that handles a finished job, up to the limit, so that one holds the thread
//! for the whole limit, and every library's follow-ups wait behind it: once for each finished job
//! of the library that hangs (an Update that succeeded, a flashcards job a quiz waits for). It
//! does write log lines itself (the limit's line, a refused name), and the log file is written on
//! the calling thread under the log's lock, so a log disk that hangs holds the thread too.
//!
//! Because it knows libraries by name only, one folder under two names (itself and a link to it) is
//! two libraries in the state here, each with its own naming claim, its own waits and its own plan.
//! A second naming call that finds nothing is all that costs; a call is never doubled within one
//! name, and what the api's own start refuses (a library that is held by a job, a sync or a
//! conflict) it refuses for both.
//!
//! The thread does no slow work itself. A sign-in check, a read of a library file and a worker call
//! all run on a helper thread, and the thread goes on once the helper has answered, or, for the
//! handling of a finished job, once the limit has passed.
//!
//! # A finished job
//!
//! After a successful Update of the active library, for its class: flashcards when the library's
//! `auto_generate.flashcards` is on, then the quiz once that flashcards job has succeeded (at
//! once when flashcards is off and the quiz is on). A study job of the class that waits or runs
//! already is not started twice: the quiz waits for that one. A flashcards job that fails or is
//! cancelled starts no quiz and says so. One wait for each class: a newer chain replaces an older
//! one. A viewer of a shared library gets none, and nothing is said. A start goes through
//! [`start_study_job_if`], so the viewer's refusal, the sign-in check, the provider (the library's
//! own override, the shared library's, the settings') and the file checks are the api's own.
//! Nothing is started while Arbor quits, or for a library that has left the settings.
//!
//! Just before the row of a study job is made, the start asks once more ([`last_look`]) whether the
//! library is still the active one and whether the setting of the skill it is about to start (the
//! flashcards' or the quiz's, the quiz that waited for its flashcards included) is still on, read
//! afresh from the library's file. A setting that can't be read at that moment starts nothing. A
//! start that is withdrawn says nothing in the activity log. This is a deliberate difference from
//! v0.6.3, which did not look again after its sign-in check: a library the user switched away
//! from, or a setting the user turned off, while a start waits for its check is honoured. A start
//! the user makes is not asked.
//!
//! What the user still wants still happens, judged once more: when the flashcards' start is
//! withdrawn (not when it failed), the library is still the active one and its settings, read
//! afresh, have flashcards off and the quiz on, the quiz follows at once with a last look of its
//! own, as when flashcards were off from the start. With flashcards still on, another library,
//! settings that can't be read or a handling that was given up, nothing follows.
//!
//! The handling of one finished job runs on a helper thread and may take [`Timings::follow_up_limit`]
//! (60 s in the app). Past it the thread logs "Follow-up after a job ended took too long; later
//! jobs go ahead without it." and takes the next event. What the helper answers later is dropped,
//! and the start it was making, which asks [`Go`] just before the job's row is made, makes nothing.
//! A start already past that look (its row made) is not undone.
//!
//! # The auto-update
//!
//! A watch report that is not inside the window of Core's own file moves ([`WatchIgnore`], which the
//! tap asks as the report arrives), and an import, each note that a library wants a plan
//! ([`Plans`]). The thread starts the plans when it has nothing else waiting, so the reports that
//! came while it was busy are one plan, and one plan of a library is out at a time. See the
//! [`auto_update`](super::auto_update) module for what a plan does.
//!
//! # Locks
//!
//! The thread holds no lock of Core's while it reads the disk, asks the worker or the hub, or
//! sends an event. Its state is its own and needs none. The settings are read with
//! `SettingsStore::current`, which takes the settings' own lock for the read alone. The two locks
//! of [`Handle`] (the channel's sender and the thread's handle) are each held for one send or one
//! read and never while another lock is taken. A helper thread takes the locks the api call it
//! makes takes, in the order that call has, with none of this module's held. The hub's lock is
//! taken inside `JobHub::live_study_job` for the lookup alone.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::api::jobs::{start_study_job_if, Go, StartStudyJobArgs, WITHDRAWN};
use crate::api::lectures::{apply_auto_names_if_taken, ApplyAutoNamesArgs, AutoNamesResult};
use crate::api::library::{get_knowledge_settings, GetKnowledgeSettingsArgs, KnowledgeSettings};
use crate::error::{ApiError, ErrorKind};
use crate::events::{CoreEvent, EventSink, JobStatus, SyncState};
use crate::guard;
use crate::log::Level;
use crate::provider_choice;
use crate::role::{assert_can_write, VIEWER_WRITE_DENIED};
use crate::{Core, Timings};

use super::auto_name::{Call, Done, Names};
use super::auto_update::{Planner, Plans, Reason};
use super::chat::library_key;
use super::watch_ignore::WatchIgnore;
use super::Inner;

/// What the thread says when a finished job's handling ran past the limit.
pub const TOOK_TOO_LONG: &str =
    "Follow-up after a job ended took too long; later jobs go ahead without it.";

/// What a quiz that will not be made says when its flashcards job did not succeed.
pub const QUIZ_NOT_STARTED: &str = "Quiz not started: the flashcards job failed.";

/// What a refusal of an auto-naming call that means "the library is busy" starts with.
const LIBRARY_BUSY: &str = "The library is busy";

/// One thing that happened, handed to the thread.
pub(super) enum Event {
    JobStarted {
        root: PathBuf,
    },
    JobEnded(JobEnd),
    SyncState {
        root: PathBuf,
        state: SyncState,
        running: usize,
    },
    /// The library is the active one, at start or after a switch.
    Active {
        root: PathBuf,
    },
    /// The library left the settings.
    Removed {
        root: PathBuf,
    },
    /// The folder watch reported a change in the library. `ignored` when it came inside the window
    /// of Core's own file moves: the thread has looked at it and does nothing.
    FilesChanged {
        root: PathBuf,
        ignored: bool,
    },
    /// An Add files import into the library ended.
    Imported {
        root: PathBuf,
    },
    /// The helper that made the library's plan has ended.
    Planned {
        root: PathBuf,
    },
    /// A helper's answer for the finished job numbered `seq`.
    Handled {
        seq: u64,
        outcome: Outcome,
    },
    /// An auto-naming call ended.
    Named {
        root: PathBuf,
        answer: Answer,
    },
    /// Answered once the thread has handled the number of events the tap had counted when the
    /// settling was asked for (the second field) and no auto-naming call or plan is out, or, when
    /// the third field is set, whatever is out. For a test, which needs to know that an event had
    /// no effect and has no other way to tell it from one that has not been looked at yet.
    Settle(Sender<()>, usize, bool),
    Stop,
}

/// A job that ended, as the hub told it.
#[derive(Debug, Clone)]
pub(super) struct JobEnd {
    job: String,
    status: JobStatus,
    root: PathBuf,
    course: Option<String>,
    /// `update` or `generate`.
    operation: String,
}

/// A quiz that waits for the flashcards job its class's Update started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QuizWait {
    root: PathBuf,
    course: String,
    flashcards_job: String,
}

/// What the handling of a finished job changes in the thread's state.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    /// The wait this job's end settled.
    settled: Option<String>,
    /// The wait it made.
    added: Option<QuizWait>,
}

/// How an auto-naming call ended.
pub(super) enum Answer {
    /// The user can only view the library: nothing was asked and nothing is said.
    Viewer,
    /// The library is not one of the settings' now: nothing was asked.
    Gone,
    /// A job, a sync or a conflict kept the call out.
    KeptOut,
    /// The library took the call.
    Taken(AutoNamesResult),
    Refused {
        error: ApiError,
        retry_if_busy: bool,
    },
}

/// What the hub's sink does on the way to the app: it hands the events the thread needs over.
pub(super) struct Tap {
    next: Arc<dyn EventSink>,
    tx: Mutex<Sender<Event>>,
    received: Arc<AtomicUsize>,
    /// Core's own file moves: a report inside a library's window starts no auto-update.
    ignore: Arc<WatchIgnore>,
}

impl EventSink for Tap {
    fn send(&self, event: CoreEvent) {
        let handed = match &event {
            CoreEvent::JobStarted(start) => Some(Event::JobStarted {
                root: start.root.clone(),
            }),
            CoreEvent::JobFinished {
                job,
                status,
                root,
                course,
                operation,
                ..
            } => Some(Event::JobEnded(JobEnd {
                job: job.as_str().to_string(),
                status: *status,
                root: root.clone(),
                course: course.clone(),
                operation: operation.clone(),
            })),
            CoreEvent::SyncState(row) => Some(Event::SyncState {
                root: row.root.clone(),
                state: row.state,
                running: row.running,
            }),
            // Asked here, as the report arrives: the thread may come to it much later, and the
            // window would have ended by then. The report goes on to the app either way.
            CoreEvent::FilesChanged { root } => Some(Event::FilesChanged {
                ignored: self.ignore.is_open(root),
                root: root.clone(),
            }),
            _ => None,
        };
        if handed.is_some() {
            self.received.fetch_add(1, Ordering::SeqCst);
        }
        // The app first: what the thread does about an event comes after the app has it.
        self.next.send(event);
        if let Some(event) = handed {
            let _ = self
                .tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(event);
        }
    }
}

/// The thread's handle: where events are handed over, and the thread itself.
pub(super) struct Handle {
    tx: Mutex<Sender<Event>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// How many events the tap has taken to hand over. Counted before the app is told, so a
    /// reader who has seen an event in the app has it counted.
    received: Arc<AtomicUsize>,
}

impl Handle {
    pub(super) fn new() -> (Handle, Receiver<Event>) {
        let (tx, rx) = channel();
        (
            Handle {
                tx: Mutex::new(tx),
                thread: Mutex::new(None),
                received: Arc::new(AtomicUsize::new(0)),
            },
            rx,
        )
    }

    /// The sink the app's is wrapped in.
    pub(super) fn tap(
        &self,
        next: Arc<dyn EventSink>,
        ignore: Arc<WatchIgnore>,
    ) -> Arc<dyn EventSink> {
        Arc::new(Tap {
            next,
            tx: Mutex::new(self.sender()),
            received: self.received.clone(),
            ignore,
        })
    }

    fn sender(&self) -> Sender<Event> {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Hands an event over. Never blocks; an event after the thread's end is dropped.
    pub(super) fn send(&self, event: Event) {
        let _ = self
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(event);
    }

    /// Tells the thread to end.
    pub(super) fn stop(&self) {
        self.send(Event::Stop);
    }

    /// Waits, up to `limit`, until the thread has handled everything handed over before this call
    /// and no auto-naming call is out. False when the limit passed first.
    pub(super) fn settled(&self, limit: Duration) -> bool {
        let (tx, rx) = channel();
        self.send(Event::Settle(
            tx,
            self.received.load(Ordering::SeqCst),
            false,
        ));
        rx.recv_timeout(limit).is_ok()
    }

    /// Waits, up to `limit`, until the thread has handled everything handed over before this call,
    /// whatever call or plan is out. False when the limit passed first.
    pub(super) fn looked_at(&self, limit: Duration) -> bool {
        let (tx, rx) = channel();
        self.send(Event::Settle(
            tx,
            self.received.load(Ordering::SeqCst),
            true,
        ));
        rx.recv_timeout(limit).is_ok()
    }

    /// Whether the thread has not ended.
    pub(super) fn alive(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }

    pub(super) fn active(&self, root: &Path) {
        self.send(Event::Active {
            root: root.to_path_buf(),
        });
    }

    pub(super) fn removed(&self, root: &Path) {
        self.send(Event::Removed {
            root: root.to_path_buf(),
        });
    }

    /// An Add files import into the library at `root` ended.
    pub(super) fn imported(&self, root: &Path) {
        self.send(Event::Imported {
            root: root.to_path_buf(),
        });
    }
}

impl Inner {
    /// Starts the thread. It holds `Inner` only for as long as one event takes.
    pub(super) fn start_follow_ups(self: &Arc<Self>, rx: Receiver<Event>, timings: &Timings) {
        let worker = Worker {
            inner: Arc::downgrade(self),
            rx,
            tx: self.follow_ups.sender(),
            limit: timings.follow_up_limit,
            waits: Vec::new(),
            plans: Plans::default(),
            names: Names::new(timings.auto_name_retry),
            seq: 0,
            backlog: VecDeque::new(),
            settlers: Vec::new(),
            handled: 0,
        };
        let started = std::thread::Builder::new()
            .name("arbor-follow-up".to_string())
            .spawn(move || worker.run());
        match started {
            Ok(thread) => {
                *self
                    .follow_ups
                    .thread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(thread);
            }
            Err(error) => self.log.log(
                Level::Error,
                "core",
                &format!("could not start the thread of the follow-ups: {error}"),
            ),
        }
    }

    /// The folder `root` is, links resolved when they can be. Asks the disk, so only a helper
    /// thread or a saving call calls it, none with a lock of Core's held; a test can put a look of
    /// its own in its place.
    pub(super) fn resolve(&self, root: &Path) -> PathBuf {
        let hook = self
            .library_look
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(root);
        }
        library_key(root)
    }

    /// Whether the library at `root` is still one of the settings' libraries, by its name or as
    /// the same folder under another. Asks the disk only for a name that is not listed as it is.
    pub(super) fn is_listed(&self, root: &Path) -> bool {
        let settings = self.settings.current();
        settings
            .knowledge_roots
            .iter()
            .any(|library| Path::new(&library.path) == root)
            || {
                let key = self.resolve(root);
                settings
                    .knowledge_roots
                    .iter()
                    .any(|library| self.resolve(Path::new(&library.path)) == key)
            }
    }

    /// Whether `root` is the active library of the settings now, by name or as the same folder.
    pub(super) fn is_active_library(&self, root: &Path) -> bool {
        let settings = self.settings.current();
        let Some(active) = settings.active_root.as_deref() else {
            return false;
        };
        Path::new(active) == root || self.resolve(Path::new(active)) == self.resolve(root)
    }
}

/// What the thread holds.
struct Worker {
    inner: Weak<Inner>,
    rx: Receiver<Event>,
    /// For a helper's answer.
    tx: Sender<Event>,
    limit: Duration,
    waits: Vec<QuizWait>,
    plans: Plans,
    names: Names,
    /// The number of the last finished job handed to a helper.
    seq: u64,
    /// What came while the thread waited for a helper, in the order it came.
    backlog: VecDeque<Event>,
    /// Who waits for the thread to have caught up ([`Event::Settle`]), and how many events of the
    /// tap each needs handled first.
    settlers: Vec<(Sender<()>, usize, bool)>,
    /// How many of the events of the tap the thread has handled.
    handled: usize,
}

/// Whether the thread goes on.
#[derive(PartialEq, Eq)]
enum Flow {
    On,
    Stop,
}

impl Worker {
    fn run(mut self) {
        loop {
            let event = match self.next() {
                Some(event) => event,
                None => return,
            };
            let Some(inner) = self.inner.upgrade() else {
                return;
            };
            let from_tap = matches!(
                event,
                Event::JobStarted { .. }
                    | Event::JobEnded(_)
                    | Event::SyncState { .. }
                    | Event::FilesChanged { .. }
            );
            let mut flow = Flow::On;
            guard::catch_event(&inner.log, "handling an event of the follow-ups", || {
                flow = self.handle(&inner, event);
            });
            if from_tap {
                self.handled += 1;
            }
            if flow == Flow::Stop {
                return;
            }
        }
    }

    /// The next event; what a pause that ended asks is done on the way. `None` when the thread is to
    /// end.
    fn next(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.backlog.pop_front() {
                return Some(event);
            }
            // What is already in the channel comes first: the plans are made when nothing waits,
            // so the reports that came together are one plan.
            match self.rx.try_recv() {
                Ok(event) => return Some(event),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => {}
            }
            self.start_plans();
            // About to wait with nothing queued: whoever asked to be told is told.
            let idle = !self.names.in_flight() && !self.plans.busy();
            let handled = self.handled;
            self.settlers.retain(|(settler, needs, whatever_is_out)| {
                if *needs > handled || !(idle || *whatever_is_out) {
                    return true;
                }
                let _ = settler.send(());
                false
            });
            let now = Instant::now();
            // Once a quit has begun a retry is not made, so it is not waited for: a retry that
            // stays due would end the wait at once, every time.
            let due = match self.inner.upgrade() {
                Some(inner) if ending(&inner) => None,
                Some(_) => self.names.next_due(),
                None => return None,
            };
            let event = match due {
                Some(at) if at <= now => {
                    self.retry_due(now);
                    continue;
                }
                Some(at) => match self.rx.recv_timeout(at - now) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return None,
                },
                None => self.rx.recv().ok()?,
            };
            return Some(event);
        }
    }

    fn retry_due(&mut self, now: Instant) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        for call in self.names.due(now) {
            self.make_call(&inner, call);
        }
    }

    fn handle(&mut self, inner: &Arc<Inner>, event: Event) -> Flow {
        match event {
            Event::Stop => return Flow::Stop,
            Event::Settle(settler, needs, whatever_is_out) => {
                self.settlers.push((settler, needs, whatever_is_out));
                return Flow::On;
            }
            _ => {}
        }
        // Nothing of this starts once a quit has begun.
        if ending(inner) {
            return Flow::On;
        }
        match event {
            Event::Stop | Event::Settle(..) | Event::Handled { .. } => {}
            Event::JobStarted { root } => {
                self.names.job_started(&root);
            }
            Event::SyncState {
                root,
                state,
                running,
            } => {
                let call = self.names.sync_state(&root, state, running);
                self.ask(inner, call);
            }
            Event::Active { root } => {
                let call = self.names.active(&root);
                self.ask(inner, call);
            }
            Event::Removed { root } => {
                self.names.remove(&root);
                self.plans.remove(&root);
                self.waits.retain(|wait| wait.root != root);
            }
            Event::FilesChanged { root, ignored } => {
                if !ignored {
                    self.plans.want(&root, Reason::Watch);
                }
            }
            Event::Imported { root } => self.plans.want(&root, Reason::Import),
            Event::Planned { root } => self.plans.done(&root),
            Event::Named { root, answer } => self.named(inner, &root, answer),
            Event::JobEnded(end) => return self.job_ended(inner, end),
        }
        Flow::On
    }

    // --- the naming of sources -------------------------------------------------------------

    /// Makes `call`, when there is one and its library is still there.
    fn ask(&mut self, inner: &Arc<Inner>, call: Option<Call>) {
        if let Some(call) = call {
            self.make_call(inner, call);
        }
    }

    fn make_call(&mut self, inner: &Arc<Inner>, call: Call) {
        let key = call.root.clone();
        let tx = self.tx.clone();
        let helper = inner.clone();
        let started = std::thread::Builder::new()
            .name("arbor-auto-name".to_string())
            .spawn(move || {
                let core = helper.handle();
                let answer = guard::catch(&helper.log, "naming sources", || {
                    name_sources(&core, &helper, &call.root, call.retry_if_busy)
                })
                .unwrap_or_else(|panicked| Answer::Refused {
                    error: panicked.into_error(),
                    retry_if_busy: false,
                });
                let _ = tx.send(Event::Named {
                    root: call.root,
                    answer,
                });
            });
        if let Err(error) = started {
            inner.log.log(
                Level::Error,
                "core",
                &format!("could not start the thread that names sources: {error}"),
            );
            self.names.done(&key, Done::Ran, Instant::now());
        }
    }

    // --- the plans of the auto-update ---------------------------------------------------------

    /// Starts the plans that are wanted, each on a helper thread. Called when the thread has
    /// nothing else to do, so the reports that came together are one plan.
    fn start_plans(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.quit.refusing() || inner.closed.load(Ordering::SeqCst) {
            return;
        }
        for (root, reason) in self.plans.take_due() {
            let tx = self.tx.clone();
            let helper = inner.clone();
            let for_helper = root.clone();
            let started = std::thread::Builder::new()
                .name("arbor-auto-update".to_string())
                .spawn(move || {
                    let core = helper.handle();
                    let go: Go = {
                        let helper = helper.clone();
                        let root = for_helper.clone();
                        Arc::new(move || {
                            !helper.quit.refusing()
                                && !helper.closed.load(Ordering::SeqCst)
                                && helper.is_listed(&root)
                        })
                    };
                    let _ = guard::catch(&helper.log, "planning an update", || {
                        Planner {
                            core: &core,
                            inner: &helper,
                            root: &for_helper,
                            reason,
                            go: &go,
                        }
                        .run()
                    });
                    let _ = tx.send(Event::Planned { root: for_helper });
                });
            if let Err(error) = started {
                inner.log.log(
                    Level::Error,
                    "core",
                    &format!("could not start the thread that plans an update: {error}"),
                );
                self.plans.done(&root);
            }
        }
    }

    fn named(&mut self, inner: &Arc<Inner>, root: &Path, answer: Answer) {
        let how = match answer {
            Answer::Viewer => Done::Ran,
            Answer::Gone => {
                // Not one of the settings' libraries when the call looked (it left, or is not
                // listed yet). The call has returned, so it is not out any more.
                let call = self.names.returned_unlisted(root);
                self.ask(inner, call);
                return;
            }
            Answer::KeptOut => Done::KeptOut,
            Answer::Taken(result) => {
                self.announce_names(inner, root, result);
                Done::Ran
            }
            Answer::Refused {
                error,
                retry_if_busy,
            } => {
                let busy = error.message.starts_with(LIBRARY_BUSY);
                inner.log.log(
                    Level::Warn,
                    "auto-name",
                    // The text can name a source file: the log keeps the kind only.
                    &format!("naming sources was refused ({:?})", error.kind),
                );
                inner.sink.send(CoreEvent::AutoNamed {
                    root: root.to_path_buf(),
                    moves: Vec::new(),
                    failures: vec![error.message],
                });
                // A refusal that is not "busy" ran the call: the next job asks again.
                if busy && retry_if_busy {
                    Done::Busy
                } else if busy {
                    Done::KeptOut
                } else {
                    Done::Ran
                }
            }
        };
        let call = self.names.done(root, how, Instant::now());
        self.ask(inner, call);
    }

    /// Tells the app what a call named and what it failed on. Nothing is sent for an empty answer.
    fn announce_names(&self, inner: &Arc<Inner>, root: &Path, result: AutoNamesResult) {
        if result.moves.is_empty() && result.failures.is_empty() {
            return;
        }
        inner.log.log(
            Level::Debug,
            "auto-name",
            &format!(
                "named {} source(s); {} could not be named",
                result.moves.len(),
                result.failures.len()
            ),
        );
        inner.sink.send(CoreEvent::AutoNamed {
            root: root.to_path_buf(),
            moves: result
                .moves
                .into_iter()
                .map(|m| (PathBuf::from(m.from), PathBuf::from(m.to)))
                .collect(),
            failures: result.failures,
        });
    }

    // --- the follow-ups of a finished job --------------------------------------------------

    /// Hands a finished job to a helper and waits for its answer, up to the limit. The events that
    /// come meanwhile are kept, in order, for after.
    fn job_ended(&mut self, inner: &Arc<Inner>, end: JobEnd) -> Flow {
        self.seq += 1;
        let seq = self.seq;
        let wait = self
            .waits
            .iter()
            .find(|wait| wait.flashcards_job == end.job)
            .cloned();
        let abandoned = Arc::new(AtomicBool::new(false));
        let tx = self.tx.clone();
        let helper = inner.clone();
        let (for_helper, flag) = (end.clone(), abandoned.clone());
        let started = std::thread::Builder::new()
            .name("arbor-follow-up-job".to_string())
            .spawn(move || {
                let core = helper.handle();
                let go: Go = {
                    let flag = flag.clone();
                    let helper = helper.clone();
                    let root = for_helper.root.clone();
                    Arc::new(move || {
                        !flag.load(Ordering::SeqCst)
                            && !helper.quit.refusing()
                            && !helper.closed.load(Ordering::SeqCst)
                            && helper.is_listed(&root)
                    })
                };
                let outcome = guard::catch(&helper.log, "following up a job", || {
                    Follow {
                        core: &core,
                        inner: &helper,
                        end: &for_helper,
                        go: &go,
                        flag: &flag,
                    }
                    .run(wait)
                })
                .unwrap_or_default();
                let _ = tx.send(Event::Handled { seq, outcome });
            });
        if let Err(error) = started {
            inner.log.log(
                Level::Error,
                "core",
                &format!("could not start the thread that follows a job up: {error}"),
            );
            return Flow::On;
        }
        let deadline = Instant::now() + self.limit;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(left) {
                Ok(Event::Handled { seq: got, outcome }) if got == seq => {
                    self.apply(outcome);
                    return Flow::On;
                }
                // The answer of a helper that was given up on.
                Ok(Event::Handled { .. }) => {}
                Ok(Event::Stop) => return Flow::Stop,
                Ok(other) => self.backlog.push_back(other),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Flow::Stop,
            }
        }
        abandoned.store(true, Ordering::SeqCst);
        say(
            inner,
            &end.root,
            end.course.as_deref().unwrap_or_default(),
            Level::Warn,
            TOOK_TOO_LONG,
        );
        Flow::On
    }

    fn apply(&mut self, outcome: Outcome) {
        if let Some(job) = outcome.settled {
            self.waits.retain(|wait| wait.flashcards_job != job);
        }
        if let Some(added) = outcome.added {
            // One wait for each class: a newer chain replaces an older one.
            self.waits
                .retain(|wait| !(wait.root == added.root && wait.course == added.course));
            self.waits.push(added);
        }
    }
}

/// The look a start of Core's own makes just before its job's row is made: `base` (Core is not
/// ending, the thread has not given up, the library is listed), that `root` is still the active
/// library, and that the library's settings, read afresh, still want the start (`wanted`). Settings
/// that can't be read want nothing. One look, on the helper thread, the cheap questions first.
/// What a `false` leaves undone is for the caller to judge once more, with a look of its own.
pub(super) fn last_look(
    base: &Go,
    inner: &Arc<Inner>,
    root: &Path,
    wanted: impl Fn(&KnowledgeSettings) -> bool + Send + Sync + 'static,
) -> Go {
    let (base, inner, root) = (base.clone(), inner.clone(), root.to_path_buf());
    Arc::new(move || {
        base()
            && inner.is_active_library(&root)
            && get_knowledge_settings(
                &inner.handle(),
                GetKnowledgeSettingsArgs {
                    root: root.to_string_lossy().into_owned(),
                },
            )
            .is_ok_and(|settings| wanted(&settings))
    })
}

/// Whether a quit has begun or Core has ended: nothing of this starts then.
fn ending(inner: &Inner) -> bool {
    inner.quit.refusing() || inner.closed.load(Ordering::SeqCst)
}

/// Whether the quiz alone is the follow-up the settings want: flashcards off, the quiz on.
fn quiz_alone_wanted(settings: &KnowledgeSettings) -> bool {
    !settings.auto_generate.flashcards && settings.auto_generate.quiz
}

/// A line for the activity log and the same one for the log file.
fn say(inner: &Inner, root: &Path, course: &str, level: Level, message: &str) {
    say_as(inner, root, course, level, message, message);
}

/// A line for the activity log, and `logged` for the log file.
fn say_as(inner: &Inner, root: &Path, course: &str, level: Level, message: &str, logged: &str) {
    inner.log.log(level, "follow-up", logged);
    inner.sink.send(CoreEvent::FollowUpLog {
        root: root.to_path_buf(),
        course: course.to_string(),
        message: message.to_string(),
    });
}

/// Names the flagged sources of the library at `root`, unless the user can only view it.
fn name_sources(core: &Core, inner: &Arc<Inner>, root: &Path, retry_if_busy: bool) -> Answer {
    if !inner.is_listed(root) {
        return Answer::Gone;
    }
    if let Err(error) = assert_can_write(core.git(), root) {
        if error.message == VIEWER_WRITE_DENIED {
            return Answer::Viewer;
        }
        // A role that can't be found out is for the call to refuse, with its own text.
    }
    let args = ApplyAutoNamesArgs {
        root: root.to_string_lossy().into_owned(),
    };
    match apply_auto_names_if_taken(core, args) {
        Ok(Some(result)) => Answer::Taken(result),
        Ok(None) => Answer::KeptOut,
        Err(error) => Answer::Refused {
            error,
            retry_if_busy,
        },
    }
}

/// How the start of a study job ended.
enum Start {
    /// The job was made: its id.
    Made(String),
    /// The last look withdrew the start, and nothing was made.
    Withdrawn,
    /// Nothing was made and the last look was not the reason: no model, a refusal or a failure.
    Not,
}

/// The handling of one finished job, on a helper thread.
struct Follow<'a> {
    core: &'a Core,
    inner: &'a Arc<Inner>,
    end: &'a JobEnd,
    go: &'a Go,
    /// Set when the thread gave up: nothing more is said.
    flag: &'a AtomicBool,
}

impl Follow<'_> {
    fn run(&self, wait: Option<QuizWait>) -> Outcome {
        let mut outcome = Outcome::default();
        let root = self.end.root.as_path();
        if let Some(wait) = wait {
            // The flashcards job this quiz waited for has ended: the wait is over either way.
            outcome.settled = Some(wait.flashcards_job.clone());
            if self.end.status == JobStatus::Succeeded {
                if self.inner.is_active_library(root) {
                    self.quiz(&wait.course);
                }
            } else {
                self.say(&wait.course, QUIZ_NOT_STARTED);
            }
            return outcome;
        }
        let Some(course) = self.end.course.as_deref() else {
            return outcome;
        };
        if self.end.operation != "update"
            || self.end.status != JobStatus::Succeeded
            || !self.inner.is_active_library(root)
            || !self.inner.is_listed(root)
        {
            return outcome;
        }
        // A viewer gets none, before any sign-in check.
        if let Err(error) = assert_can_write(self.core.git(), root) {
            if error.message != VIEWER_WRITE_DENIED {
                self.failed(course, &error);
            }
            return outcome;
        }
        let settings = match get_knowledge_settings(
            self.core,
            GetKnowledgeSettingsArgs {
                root: root.to_string_lossy().into_owned(),
            },
        ) {
            Ok(settings) => settings,
            Err(error) => {
                self.failed(course, &error);
                return outcome;
            }
        };
        let flashcards = settings.auto_generate.flashcards;
        let quiz = settings.auto_generate.quiz;
        if flashcards {
            let flashcards_job = match self.live("flashcards", course) {
                Some(job) => Start::Made(job),
                None => self.start("flashcards", course),
            };
            match flashcards_job {
                Start::Made(flashcards_job) if quiz => {
                    outcome.added = Some(QuizWait {
                        root: root.to_path_buf(),
                        course: course.to_string(),
                        flashcards_job,
                    });
                }
                Start::Withdrawn => self.quiz_after_withdrawn_flashcards(course),
                Start::Made(_) | Start::Not => {}
            }
        } else if quiz {
            self.quiz(course);
        }
        outcome
    }

    fn quiz(&self, course: &str) {
        if self.live("quiz", course).is_none() {
            self.start("quiz", course);
        }
    }

    /// The flashcards' start was withdrawn. Judged once more by the settings as they are now: with
    /// the library still the active one, flashcards off and the quiz on, the quiz follows at once,
    /// as when flashcards were off from the start (and has a last look of its own). Anything else
    /// (another library, flashcards still on, settings that can't be read, a handling given up)
    /// starts nothing.
    fn quiz_after_withdrawn_flashcards(&self, course: &str) {
        let still_wanted = last_look(self.go, self.inner, &self.end.root, quiz_alone_wanted);
        if still_wanted() {
            self.quiz(course);
        }
    }

    /// A study job of the class that waits or runs.
    fn live(&self, skill: &str, course: &str) -> Option<String> {
        self.core
            .runner()
            .hub()
            .live_study_job(&self.end.root.to_string_lossy(), course, skill)
    }

    /// Starts a study job for the class with the model the library's provider goes with. Without
    /// a model nothing is started, as in v0.6.3.
    fn start(&self, skill: &str, course: &str) -> Start {
        let root = self.end.root.as_path();
        let settings = match self.core.settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.failed(course, &error);
                return Start::Not;
            }
        };
        let Some(model) = provider_choice::choose(&settings, root)
            .model_id
            .filter(|model| !model.trim().is_empty())
        else {
            return Start::Not;
        };
        let args = StartStudyJobArgs {
            root: root.to_string_lossy().into_owned(),
            course: course.to_string(),
            skill: skill.to_string(),
            force: Some(false),
            model: Some(model),
            provider: None,
            digests: None,
            from_text: None,
            thorough: None,
        };
        let flashcards = skill == "flashcards";
        let go = last_look(self.go, self.inner, root, move |settings| {
            if flashcards {
                settings.auto_generate.flashcards
            } else {
                settings.auto_generate.quiz
            }
        });
        match start_study_job_if(self.core, args, go) {
            Ok(job) => Start::Made(job),
            Err(error) if error.kind == ErrorKind::Busy => {
                if error.message == WITHDRAWN {
                    // The last look withdrew the start (the thread gave up on this handling, or
                    // the library or the setting changed while it waited): only the log file says
                    // so, and nothing was started.
                    self.inner.log.log(
                        Level::Warn,
                        "follow-up",
                        "a follow-up that was given up on started nothing",
                    );
                    return Start::Withdrawn;
                }
                if !self.inner.quit.refusing() {
                    self.failed(course, &error);
                }
                Start::Not
            }
            Err(error) => {
                self.failed(course, &error);
                Start::Not
            }
        }
    }

    /// A start that failed: a signed-out provider says v0.6.3's own text, anything else that the
    /// follow-up failed. The activity log has the error's text; the log file has its kind only,
    /// as the text can name a file.
    fn failed(&self, course: &str, error: &ApiError) {
        if error.kind == ErrorKind::Auth {
            self.say(course, &error.message);
        } else {
            self.say_as(
                course,
                &format!("Follow-up after a job ended failed: {}", error.message),
                &format!("a follow-up after a job ended failed ({:?})", error.kind),
            );
        }
    }

    /// A line, unless the thread has given up on this handling.
    fn say(&self, course: &str, message: &str) {
        self.say_as(course, message, message);
    }

    /// A line for the activity log, and `logged` for the log file, unless the thread has given up
    /// on this handling.
    fn say_as(&self, course: &str, message: &str, logged: &str) {
        if !self.flag.load(Ordering::SeqCst) {
            say_as(
                self.inner,
                &self.end.root,
                course,
                Level::Warn,
                message,
                logged,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::library::AutoGenerate;

    #[test]
    fn the_quiz_alone_follows_withdrawn_flashcards_only_when_flashcards_are_off_and_the_quiz_is_on()
    {
        let wanted = |flashcards, quiz| {
            quiz_alone_wanted(&KnowledgeSettings {
                auto_generate: AutoGenerate { flashcards, quiz },
                ..KnowledgeSettings::default()
            })
        };
        assert!(wanted(false, true));
        assert!(
            !wanted(true, true),
            "flashcards are on again: no quiz alone"
        );
        assert!(!wanted(false, false), "the quiz is off");
        assert!(!wanted(true, false));
    }
}
