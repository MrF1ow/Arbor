//! The chat answers Core runs and saves itself, with or without a window.
//!
//! The caller of `start_chat` has made the thread and added the question's line. Core takes the
//! thread's place ([`Core::take_chat_place`]), checks the sign-in, and starts the worker on a
//! thread of its own ([`ChatPlace::start`]). That thread reads the worker's lines, tells the sink
//! (`ChatRetrieved`, `ChatDelta`), and when the worker says `chat_done` adds the answer's line to
//! the thread's file and only then tells the sink `ChatDone`. Exactly one of `ChatDone` and
//! `ChatFailed` ends each answer that got as far as a worker.
//!
//! # One answer to a thread, and who may end it
//!
//! A thread has one answer at a time: a second send is `Busy` "This chat is still answering.".
//! Two sends are for one thread when the library and the thread are the same and the class is the
//! same name or the same folder on the disk ([`Class::is`]). The place is taken before the slow
//! sign-in check and given back when the answer concludes (before its last event, so a window that
//! sends again at once is not refused), when the call fails, and when the thread panics. A delete,
//! or a settings save that drops the library, sets the answer's `cancelled` flag and kills its
//! worker; what is saved afterwards is nothing: every save looks at the flag with the answer's
//! state locked. The answer then ends with `ChatFailed` "Chat cancelled." (the window made the
//! delete, or the library is gone, so nothing shows it).
//!
//! # What is saved, and when
//!
//! * `chat_done` while the answer is live: the line is added. If that fails, the answer ends with
//!   `ChatFailed` carrying the system's error, the file as it was (the add cuts back what it
//!   wrote), and nothing is tried again.
//! * A quit ([`Inner::save_chat_answers_cut_short`]) adds, before it waits for anything, a line
//!   with the text so far, a blank line and [`CUT_SHORT_NOTE`] (the note alone with no text),
//!   `supported` false and no citations. That line is the answer's *cut line*. An answer that
//!   ends within the grace replaces the cut line where it is ([`ChatThreads::replace_answer`]),
//!   under the chat lock. One still going when the grace ends has its cut line rewritten with the
//!   text it has by then ([`Inner::save_late_chat_answers`]) and is closed: the worker is killed
//!   after, and what it says later is not saved. A save that fails at a quit ends the answer with
//!   `ChatFailed`, as at any other time, and is not tried again.
//! * The thread's folder is known before the worker starts (the library's user, from git, which a
//!   quit can no longer ask), so a save never starts `git`.
//!
//! A worker that exits with a code that is not 0 after `chat_done` leaves the saved answer as it
//! is: the exit is a line in the log with the code, and the window had its `ChatDone`.
//!
//! # Where the reader waits
//!
//! The worker's lines are read on the answer's thread, which only queues events to the sink (it
//! never blocks) and, at `chat_done`, writes one line to one file. Nothing there waits for the
//! window.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::calls::QUITTING;
use crate::chat_threads::{ChatThreads, SavedLine};
use crate::clock::Clock;
use crate::error::{ApiError, ErrorKind};
use crate::events::{ChatLine, CoreEvent, ThreadId};
use crate::guard;
use crate::library_paths::{UserArea, UserNames};
use crate::log::{Level, LogWriter};
use crate::process::CancelToken;
use crate::redact::redact_keys;
use crate::settings::provider_label;

use super::quit::SAVE_WAIT;
use super::signin::signed_out_job_message;
use super::{Core, Inner};

/// What a second send to an answering thread is told.
const STILL_ANSWERING: &str = "This chat is still answering.";

/// The note that ends an answer a quit cut short.
const CUT_SHORT_NOTE: &str = "(cut short when Arbor quit)";

/// What an answer that a delete or a dropped library ended says, to a window that is no longer
/// looking at the thread.
const CANCELLED_TEXT: &str = "Chat cancelled.";

/// What a worker that ended with no answer and no word of its own says: v0.6.3's own text for an
/// error line that has no message.
const FAILED_TEXT: &str = "Chat failed.";

/// How long a delete waits for an answer's worker to end. The answer's place is the thing waited
/// for; a worker that does not end in time is left, and nothing it does is saved.
const CANCEL_WAIT: Duration = Duration::from_secs(10);

/// What the disk says a folder is: the device and the file number. Two names that reach one
/// folder give one of these, however they are spelled.
type FolderId = (u64, u64);

/// A class as an answer knows it: the name the call gave and, when the class's chat folder is
/// there, which folder that is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Class {
    name: String,
    folder: Option<FolderId>,
}

impl Class {
    /// Looks at the disk for the chat folder of `name`. It is asked before any lock is taken: a
    /// disk that is slow must not hold the answers up.
    fn look(area: &UserArea, name: &str) -> Class {
        Class::at(&area.root().join(area.relative("chat")).join(name), name)
    }

    /// Looks at the disk for `folder`, which is the class `name`'s folder of some kind (its chat
    /// folder, its own folder in the library). The grade queue's lanes and the hold of a Replace
    /// know a class the same way a chat answer does, through this one rule.
    pub(super) fn at(folder: &Path, name: &str) -> Class {
        let folder = fs::metadata(folder)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()));
        Class {
            name: name.to_string(),
            folder,
        }
    }

    /// The one rule for two classes being one: the same name, or the same folder on the disk. A
    /// volume that does not tell `Bio` from `bio` (or a composed letter from a taken-apart one)
    /// has one folder for both, and so one class. A class with no folder is known by its name.
    pub(super) fn is(&self, other: &Class) -> bool {
        self.name == other.name || self.folder.is_some() && self.folder == other.folder
    }
}

/// One answer: where it is, in what library and class, for which thread.
#[derive(Clone, Debug)]
struct Key {
    /// The library's own folder, links resolved when they can be.
    library: PathBuf,
    class: Class,
    thread: String,
}

/// The library's own folder, with its links resolved when they can be, so two spellings of one
/// library are one key.
pub(super) fn library_key(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Says the library's user folder is a name known already, so a save never starts `git`.
struct FixedNames(String);

impl UserNames for FixedNames {
    fn dirname(&self, _root: &Path) -> Result<String, ApiError> {
        Ok(self.0.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// The answer is going: nothing of it is in the file.
    Live,
    /// A quit saved the cut line; the answer may still replace it.
    Cut,
    /// Nothing more is saved.
    Closed,
}

/// What an answer ends with.
#[derive(Clone, Debug)]
enum Outcome {
    /// The line that is in the file.
    Done(Value),
    Failed(String),
    Cancelled,
}

/// The cut line a quit saved, and the text it was made from.
struct Cut {
    saved: SavedLine,
    line: Value,
    text_len: usize,
}

struct State {
    phase: Phase,
    /// The text the worker has sent so far, as it said it: a key that came in two pieces is whole
    /// here, so every place that stores or gives the text hides `keys` first.
    text: String,
    /// The forms of the keys the answer's call carries.
    keys: Vec<String>,
    cut: Option<Cut>,
    /// Set when the phase turns `Closed`, for whoever ends the answer.
    outcome: Option<Outcome>,
    /// Whether the sink has had the answer's last event.
    told: bool,
}

pub(super) struct Answer {
    key: Key,
    /// The library as the call gave it, which is where the writes go.
    root: PathBuf,
    course: String,
    thread: String,
    mode: String,
    names: FixedNames,
    clock: Arc<dyn Clock>,
    /// Set by a delete or a dropped library, without any lock.
    cancelled: AtomicBool,
    /// Kills the worker's group.
    kill: CancelToken,
    state: Mutex<State>,
}

impl Answer {
    /// The state, with a cancel that has come since the last look applied.
    fn state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::SeqCst) && state.phase != Phase::Closed {
            state.phase = Phase::Closed;
            state.outcome = Some(Outcome::Cancelled);
        }
        state
    }

    fn threads(&self) -> ChatThreads<'_> {
        ChatThreads {
            names: &self.names,
            clock: self.clock.as_ref(),
        }
    }

    /// Ends the answer for good: no more is saved, and the worker is killed.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.kill.cancel();
    }

    fn stamp(&self) -> String {
        self.clock
            .now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    /// The assistant's line as the window builds it: the keys are put in order when it is written.
    fn assistant_line(&self, content: &str, supported: bool, citations: Value) -> Value {
        json!({
            "ts": self.stamp(),
            "role": "assistant",
            "mode": self.mode,
            "content": content,
            "supported": supported,
            "citations": citations,
        })
    }

    /// The line a quit saves: what the answer has with the keys hidden, a blank line, the note.
    /// The keys are hidden in the joined text, not piece by piece, so one that came in two pieces
    /// is hidden too. (The pieces sent to the window stay as the worker said them: a key that has
    /// begun can't be known at the first piece.) Only keys are hidden, so the text of the answer
    /// is otherwise as the model wrote it.
    fn cut_line(&self, state: &State) -> Value {
        let hidden = redact_keys(&state.text, &state.keys);
        let text = hidden.trim_end();
        let content = if text.is_empty() {
            CUT_SHORT_NOTE.to_string()
        } else {
            format!("{text}\n\n{CUT_SHORT_NOTE}")
        };
        self.assistant_line(&content, false, json!([]))
    }

    /// Adds the cut line when the answer is live. A failed add closes the answer as failed: the
    /// file is as it was.
    fn write_cut_line(&self, state: &mut State, log: &LogWriter) {
        if state.phase != Phase::Live {
            return;
        }
        let line = self.cut_line(state);
        match self
            .threads()
            .append_answer(&self.root, &self.course, &self.thread, &line)
        {
            Ok((_, saved)) => {
                state.cut = Some(Cut {
                    saved,
                    line,
                    text_len: state.text.len(),
                });
                state.phase = Phase::Cut;
            }
            Err(error) => {
                log.log(
                    Level::Warn,
                    "chat",
                    &format!(
                        "could not save a chat answer at the quit: {}",
                        error.message
                    ),
                );
                state.phase = Phase::Closed;
                state.outcome = Some(Outcome::Failed(error.message));
            }
        }
    }

    /// Rewrites the cut line with the text the answer has now, when it has more than the line
    /// holds. A failed rewrite leaves the file as it was.
    fn refresh_cut_line(&self, state: &mut State, log: &LogWriter) {
        let Some(cut) = &state.cut else { return };
        if cut.text_len == state.text.len() {
            return;
        }
        let line = self.cut_line(state);
        match self.threads().replace_answer(
            &self.root,
            &self.course,
            &self.thread,
            &cut.saved,
            &line,
        ) {
            Ok(saved) => {
                state.cut = Some(Cut {
                    saved,
                    line,
                    text_len: state.text.len(),
                });
            }
            Err(error) => log.log(
                Level::Warn,
                "chat",
                &format!(
                    "could not rewrite the cut line of a chat answer: {}",
                    error.message
                ),
            ),
        }
    }
}

/// Every answer that is going, and whether a quit has closed the door on new ones.
#[derive(Default)]
struct Live {
    going: Vec<Arc<Answer>>,
    closed: bool,
}

/// The answers of one Core.
#[derive(Default)]
pub(super) struct Answers {
    live: Mutex<Live>,
    changed: Condvar,
}

impl Answers {
    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the thread's place for `answer`.
    fn begin(&self, answer: &Arc<Answer>) -> Result<(), ApiError> {
        let mut live = self.live();
        if live.closed {
            return Err(ApiError::busy(QUITTING));
        }
        let key = &answer.key;
        if live.going.iter().any(|held| {
            held.key.library == key.library
                && held.key.thread == key.thread
                && held.key.class.is(&key.class)
        }) {
            return Err(ApiError::busy(STILL_ANSWERING));
        }
        live.going.push(answer.clone());
        Ok(())
    }

    /// Gives the place back. Does nothing when it is not `answer`'s: the answer itself is what
    /// holds a place, whatever the other answers are called.
    fn release(&self, answer: &Arc<Answer>) {
        let mut live = self.live();
        live.going.retain(|held| !Arc::ptr_eq(held, answer));
        drop(live);
        self.changed.notify_all();
    }

    /// The answers of `class` in the library `root`, those of one `thread` when it is given.
    fn matching(&self, root: &Path, class: &Class, thread: Option<&str>) -> Vec<Arc<Answer>> {
        let library = library_key(root);
        self.live()
            .going
            .iter()
            .filter(|a| {
                (a.key.library == library || a.root == root)
                    && a.key.class.is(class)
                    && thread.is_none_or(|t| a.key.thread == t)
            })
            .cloned()
            .collect()
    }

    /// The answers that are going now. From the first call on, no new answer begins: a quit has
    /// the ones that are going saved, and a later one would have no line.
    fn close_and_list(&self) -> Vec<Arc<Answer>> {
        let mut live = self.live();
        live.closed = true;
        live.going.clone()
    }

    fn list(&self) -> Vec<Arc<Answer>> {
        self.live().going.clone()
    }

    /// Waits until every one of `answers` has given its place back, or `limit` has passed.
    fn wait_gone(&self, answers: &[Arc<Answer>], limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut live = self.live();
        loop {
            let going = answers
                .iter()
                .any(|answer| live.going.iter().any(|held| Arc::ptr_eq(held, answer)));
            if !going {
                return true;
            }
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return false;
            };
            live = self
                .changed
                .wait_timeout(live, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Waits until no answer is going, or `until`. True when none is.
    pub(super) fn wait_idle(&self, until: Instant) -> bool {
        let mut live = self.live();
        while !live.going.is_empty() {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return false;
            };
            live = self
                .changed
                .wait_timeout(live, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Cancels every answer of the library `root`, which `resolved` is the folder of, once its
    /// entry has left the settings. The answers are told to end and nothing more of them is saved;
    /// nothing is waited for. The caller has looked at the disk for `resolved`, and has seen that
    /// no other entry of the settings is that folder.
    pub(super) fn cancel_library(&self, root: &Path, resolved: &Path) {
        let mut answers = self.list();
        answers.retain(|a| a.root == root || a.key.library == root || a.key.library == resolved);
        for answer in answers {
            answer.cancel();
        }
    }

    /// How many answers are going now.
    pub(super) fn count(&self) -> usize {
        self.live().going.len()
    }

    /// How many of the answers going now have been told to end.
    pub(super) fn count_cancelled(&self) -> usize {
        self.live()
            .going
            .iter()
            .filter(|answer| answer.cancelled.load(Ordering::SeqCst))
            .count()
    }
}

/// A thread's place for one answer, until the answer ends or the call that took it fails. Dropped,
/// it gives the place back.
pub(crate) struct ChatPlace {
    inner: Arc<Inner>,
    answer: Arc<Answer>,
}

impl Drop for ChatPlace {
    fn drop(&mut self) {
        self.inner.answers.release(&self.answer);
    }
}

impl ChatPlace {
    /// Fails when the answer was ended while the call waited (a delete, a dropped library), and
    /// when Arbor is quitting: no worker starts for either.
    ///
    /// Errors: `Cancelled` "Chat cancelled."; `Busy` "Arbor is quitting.".
    pub(crate) fn checkpoint(&self) -> Result<(), ApiError> {
        if self.answer.cancelled.load(Ordering::SeqCst) {
            return Err(ApiError::cancelled(CANCELLED_TEXT));
        }
        if self.inner.quit.refusing() {
            return Err(ApiError::busy(QUITTING));
        }
        Ok(())
    }

    /// Starts the worker for `provider` with `request` on its standard input, and answers once it
    /// is about to start. Everything after is events, and the saved line. The place goes with the
    /// thread, and comes back when it ends.
    ///
    /// Errors: those of [`ChatPlace::checkpoint`]; `Io` when the thread can't be made.
    pub(crate) fn start(self, provider: &str, request: String) -> Result<(), ApiError> {
        self.checkpoint()?;
        let inner = self.inner.clone();
        let answer = self.answer.clone();
        let provider = provider.to_string();
        let body = {
            let inner = inner.clone();
            move || {
                let _place = self;
                inner.run_answer(&answer, &provider, request);
            }
        };
        inner
            .try_spawn("arbor-chat", body)
            .map_err(|error| ApiError::io(format!("could not start the chat answer: {error}")))
    }
}

impl Core {
    /// Takes the place of the answer to `thread` of `course` in the library `root`, whose folder
    /// for this user is found now (from git, which a quit would refuse), so that no save asks
    /// for it.
    ///
    /// Errors: `Busy` "This chat is still answering." when the thread has an answer going, and
    /// `Busy` "Arbor is quitting."; `Io` when git can't say who the user is.
    pub(crate) fn take_chat_place(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        mode: &str,
    ) -> Result<ChatPlace, ApiError> {
        let area = self.user_area(root)?;
        let class = Class::look(&area, course);
        let inner = &self.inner;
        let answer = Arc::new(Answer {
            key: Key {
                library: library_key(root),
                class,
                thread: thread.to_string(),
            },
            root: root.to_path_buf(),
            course: course.to_string(),
            thread: thread.to_string(),
            mode: mode.to_string(),
            names: FixedNames(area.dirname().to_string()),
            clock: inner.clock.clone(),
            cancelled: AtomicBool::new(false),
            kill: CancelToken::new(),
            state: Mutex::new(State {
                phase: Phase::Live,
                text: String::new(),
                keys: Vec::new(),
                cut: None,
                outcome: None,
                told: false,
            }),
        });
        inner.answers.begin(&answer)?;
        Ok(ChatPlace {
            inner: inner.clone(),
            answer,
        })
    }

    /// Ends the answers a delete would write into: those of `thread`, or of the whole class when
    /// there is none. Each one's worker is killed and nothing more of it is saved; the call waits
    /// (up to [`CANCEL_WAIT`]) for each to give its place back, so the delete that follows has no
    /// answer left to race.
    pub(crate) fn end_chat_answers(&self, root: &Path, course: &str, thread: Option<&str>) {
        let class = match self.user_area(root) {
            Ok(area) => Class::look(&area, course),
            Err(_) => Class {
                name: course.to_string(),
                folder: None,
            },
        };
        let answers = self.inner.answers.matching(root, &class, thread);
        for answer in &answers {
            answer.cancel();
        }
        self.inner.answers.wait_gone(&answers, CANCEL_WAIT);
    }

    /// How many chat answers are going: for a test that must know one has begun.
    #[doc(hidden)]
    pub fn chat_answers_going(&self) -> usize {
        self.inner.answers.count()
    }

    /// How many of those have been told to end: for a test that must know a delete has asked.
    #[doc(hidden)]
    pub fn chat_answers_cancelled(&self) -> usize {
        self.inner.answers.count_cancelled()
    }
}

/// What the worker said that decides how an answer ends.
#[derive(Default)]
struct Said {
    /// The text of an `auth_failed` or an `error` line.
    failure: Option<String>,
}

impl Inner {
    /// The thread of one answer: the worker, its lines, and the end.
    fn run_answer(self: &Arc<Self>, answer: &Arc<Answer>, provider: &str, request: String) {
        let label = provider_label(provider);
        let mut said = Said::default();
        let ran = guard::catch_event(&self.log, "answering a chat", || {
            let mut on_line = |line: &str, keys: &[String]| {
                self.answer_line(answer, &label, line, keys, &mut said)
            };
            let result =
                self.bridge
                    .run_chat(provider, request.as_bytes(), &answer.kill, &mut on_line);
            match result {
                Ok(Some(code)) if code != 0 => self.log.log(
                    Level::Info,
                    "chat",
                    &format!("the chat worker ended with exit code {code}"),
                ),
                Ok(_) => {}
                // The cancelled flag says why.
                Err(error) if error.kind == ErrorKind::Cancelled => {}
                // A quit ended the worker.
                Err(error) if error.kind == ErrorKind::Busy => {
                    said.failure.get_or_insert_with(|| QUITTING.to_string());
                }
                Err(error) => {
                    said.failure.get_or_insert(error.message);
                }
            }
        });
        if !ran {
            said.failure = Some(FAILED_TEXT.to_string());
        }
        self.end_answer(answer, said.failure);
    }

    /// One line the worker printed, with the keys of the call hidden from it, and the forms of those
    /// keys.
    fn answer_line(
        &self,
        answer: &Arc<Answer>,
        label: &str,
        line: &str,
        keys: &[String],
        said: &mut Said,
    ) {
        // A line that is not JSON is passed over, as it was.
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let thread = || ThreadId(answer.thread.clone());
        match value.get("type").and_then(Value::as_str) {
            Some("chat_retrieved") => {
                if answer.state().phase != Phase::Closed {
                    self.sink
                        .send(CoreEvent::ChatRetrieved { thread: thread() });
                }
            }
            Some("chat_delta") => {
                let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
                if delta.is_empty() {
                    return;
                }
                {
                    let mut state = answer.state();
                    if state.phase == Phase::Closed {
                        return;
                    }
                    state.text.push_str(delta);
                    if state.keys.is_empty() {
                        state.keys = keys.to_vec();
                    }
                }
                self.sink.send(CoreEvent::ChatDelta {
                    thread: thread(),
                    text: delta.to_string(),
                });
            }
            Some("chat_done") => self.answer_done(answer, &value),
            Some("auth_failed") => {
                let reason = value.get("reason").and_then(Value::as_str).unwrap_or("");
                said.failure = Some(signed_out_job_message(label, reason));
            }
            Some("error") => {
                let message = value.get("message").and_then(Value::as_str);
                said.failure = Some(message.unwrap_or(FAILED_TEXT).to_string());
            }
            _ => {}
        }
    }

    /// The worker has the answer: it is saved, and then the window is told. A live answer gets a
    /// new line, one a quit has cut short has its cut line replaced, and one that is closed is
    /// left.
    fn answer_done(&self, answer: &Arc<Answer>, event: &Value) {
        let markdown = event.get("markdown").and_then(Value::as_str).unwrap_or("");
        let supported = event.get("supported").and_then(Value::as_bool) == Some(true);
        let citations = match event.get("citations") {
            Some(list @ Value::Array(_)) => list.clone(),
            _ => json!([]),
        };
        let line = answer.assistant_line(markdown, supported, citations);
        let outcome = {
            let mut state = answer.state();
            let saved = match state.phase {
                Phase::Closed => return,
                Phase::Live => answer
                    .threads()
                    .append_answer(&answer.root, &answer.course, &answer.thread, &line)
                    .map(drop),
                Phase::Cut => {
                    let cut = state.cut.as_ref().map(|cut| cut.saved.clone());
                    match cut {
                        Some(cut) => answer
                            .threads()
                            .replace_answer(
                                &answer.root,
                                &answer.course,
                                &answer.thread,
                                &cut,
                                &line,
                            )
                            .map(drop),
                        None => Ok(()),
                    }
                }
            };
            let outcome = match saved {
                Ok(()) => Outcome::Done(line),
                Err(error) => {
                    self.log.log(
                        Level::Warn,
                        "chat",
                        &format!("could not save a chat answer: {}", error.message),
                    );
                    Outcome::Failed(error.message)
                }
            };
            state.phase = Phase::Closed;
            state.outcome = Some(outcome.clone());
            outcome
        };
        self.conclude(answer, outcome);
    }

    /// The worker has ended. An answer that has not been told ends now: with what the quit or a
    /// cancel decided, or with what the worker said, or with the text for an answer that never
    /// came.
    fn end_answer(&self, answer: &Arc<Answer>, failure: Option<String>) {
        let outcome = {
            let mut state = answer.state();
            if state.told {
                return;
            }
            let outcome = match state.phase {
                Phase::Closed => state.outcome.clone().unwrap_or(Outcome::Cancelled),
                Phase::Cut => {
                    answer.refresh_cut_line(&mut state, &self.log);
                    match (&failure, &state.cut) {
                        (Some(message), _) if message != QUITTING => {
                            Outcome::Failed(message.clone())
                        }
                        (_, Some(cut)) => Outcome::Done(cut.line.clone()),
                        (_, None) => Outcome::Failed(FAILED_TEXT.to_string()),
                    }
                }
                Phase::Live => Outcome::Failed(failure.unwrap_or_else(|| FAILED_TEXT.to_string())),
            };
            state.phase = Phase::Closed;
            state.outcome = Some(outcome.clone());
            outcome
        };
        self.conclude(answer, outcome);
    }

    /// Gives the thread's place back and tells the sink how the answer ended, once.
    fn conclude(&self, answer: &Arc<Answer>, outcome: Outcome) {
        {
            let mut state = answer.state();
            if state.told {
                return;
            }
            state.told = true;
        }
        self.answers.release(answer);
        let thread = ThreadId(answer.thread.clone());
        let event = match outcome {
            Outcome::Done(line) => CoreEvent::ChatDone {
                thread,
                answer: chat_line(&line),
            },
            Outcome::Failed(message) => CoreEvent::ChatFailed { thread, message },
            Outcome::Cancelled => CoreEvent::ChatFailed {
                thread,
                message: CANCELLED_TEXT.to_string(),
            },
        };
        self.sink.send(event);
    }

    /// The first save of a quit, before anything waits: each answer that is going gets its cut
    /// line. The saves run on a helper thread that the caller waits for no longer than
    /// [`SAVE_WAIT`], so a file system that does not answer holds the quit up for that and no more
    /// (a save that is late is made when it can be).
    pub(super) fn save_chat_answers_cut_short(&self) {
        let answers = self.answers.close_and_list();
        if answers.is_empty() {
            return;
        }
        let log = self.log.clone();
        bounded(SAVE_WAIT, &self.log, move || {
            for answer in answers {
                let mut state = answer.state();
                answer.write_cut_line(&mut state, &log);
            }
        });
    }

    /// The grace is over: every answer still going has its cut line rewritten with the text it has
    /// now, and is closed, so that the worker's kill that follows loses nothing and a late
    /// `chat_done` is not saved. Bounded as the first save is.
    pub(super) fn save_late_chat_answers(&self) {
        let answers = self.answers.list();
        if answers.is_empty() {
            return;
        }
        let log = self.log.clone();
        bounded(SAVE_WAIT, &self.log, move || {
            for answer in answers {
                let mut state = answer.state();
                answer.write_cut_line(&mut state, &log);
                if state.phase == Phase::Cut {
                    answer.refresh_cut_line(&mut state, &log);
                    state.outcome = state
                        .cut
                        .as_ref()
                        .map(|cut| Outcome::Done(cut.line.clone()));
                    state.phase = Phase::Closed;
                }
            }
        });
    }

    /// Waits for the answers that are going, until `until`. True when none is.
    pub(super) fn wait_for_chat_answers(&self, until: Instant) -> bool {
        self.answers.wait_idle(until)
    }
}

/// Runs `work` on a thread of its own and waits for it at most `wait`. A panic in it is logged.
/// When no thread can be made, the work is done here.
fn bounded(wait: Duration, log: &Arc<LogWriter>, work: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel::<()>();
    let work = Arc::new(Mutex::new(Some(work)));
    let thread_work = work.clone();
    let thread_log = log.clone();
    let started = std::thread::Builder::new()
        .name("arbor-chat-save".to_string())
        .spawn(move || {
            let work = thread_work.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                guard::catch_event(&thread_log, "saving chat answers", work);
            }
            let _ = done.send(());
        });
    match started {
        Ok(_) => {
            let _ = finished.recv_timeout(wait);
        }
        Err(_) => {
            let work = work.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                guard::catch_event(log, "saving chat answers", work);
            }
        }
    }
}

/// The answer's line as the sink gets it. A line whose citations aren't the shape the sink's type
/// has is sent without them: the file has them.
fn chat_line(line: &Value) -> ChatLine {
    serde_json::from_value(line.clone()).unwrap_or_else(|_| {
        let text = |key: &str| line.get(key).and_then(Value::as_str).map(str::to_string);
        ChatLine {
            ts: text("ts"),
            role: text("role").unwrap_or_else(|| "assistant".to_string()),
            mode: text("mode"),
            content: text("content"),
            supported: line.get("supported").and_then(Value::as_bool),
            citations: None,
            extra: Map::new(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(name: &str, folder: Option<FolderId>) -> Class {
        Class {
            name: name.to_string(),
            folder,
        }
    }

    #[test]
    fn two_folders_whose_names_differ_only_by_case_are_two_classes() {
        let bio = class("Bio", Some((1, 10)));
        let lower = class("bio", Some((1, 11)));
        assert!(!bio.is(&lower));
        assert!(!lower.is(&bio));
    }

    #[test]
    fn one_folder_under_two_spellings_is_one_class_and_the_same_name_always_is() {
        let composed = class("Caf\u{e9}", Some((1, 12)));
        let apart = class("Cafe\u{301}", Some((1, 12)));
        assert!(composed.is(&apart));
        assert!(class("Bio", Some((1, 10))).is(&class("Bio", Some((1, 11)))));
        // The same inode on another device is another folder.
        assert!(!class("Bio", Some((1, 10))).is(&class("bio", Some((2, 10)))));
    }

    #[test]
    fn a_class_with_no_folder_is_known_by_its_name_alone() {
        assert!(class("Bio", None).is(&class("Bio", None)));
        assert!(!class("Bio", None).is(&class("bio", None)));
        assert!(!class("Bio", None).is(&class("bio", Some((1, 10)))));
        assert!(!class("Bio", Some((1, 10))).is(&class("bio", None)));
    }

    #[test]
    fn a_class_looked_up_on_the_disk_has_the_folder_of_its_chat_directory() {
        let dir = tempfile::tempdir().unwrap();
        let area = UserArea::open(&FixedNames("me@example.com".into()), dir.path()).unwrap();
        let chat = dir.path().join(".arbor/users/me@example.com/chat");
        fs::create_dir_all(chat.join("Bio")).unwrap();
        fs::create_dir_all(chat.join("Chem")).unwrap();
        let bio = Class::look(&area, "Bio");
        let meta = fs::metadata(chat.join("Bio")).unwrap();
        assert_eq!(bio.folder, Some((meta.dev(), meta.ino())));
        assert_ne!(bio.folder, Class::look(&area, "Chem").folder);
        assert_eq!(Class::look(&area, "Missing").folder, None);
    }
}
