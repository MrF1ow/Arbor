//! P9 state of the Ask screen: chats, drafts, the chat runner, study jobs from answers and
//! dictation (U2.22, U3.5, U5.6, B135).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use arbor_core::api::chat::{
    AppendChatThreadLinesArgs, ChatFocus, CreateChatThreadArgs, DeleteAllChatThreadsArgs,
    DeleteChatThreadArgs, RenameChatThreadArgs, SetChatThreadModeArgs, StartChatArgs, ThreadMeta,
};
use arbor_core::api::dictation::OpenPrivacySettingsArgs;
use arbor_core::api::jobs::StartStudyJobArgs;
use arbor_core::api::providers::CheckAuthArgs;
use arbor_core::events::{ChatLine, DictationEvent};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use chrono::{SecondsFormat, Utc};
use rune::{TextEdit, Tx};
use serde_json::{json, Value};

use crate::ask::{
    cited_lectures, course_of_path, is_library, parse_slash, slash_options, splice_dictation,
    DictationBase,
};
use crate::backend::{provider_and_model, Backend};
use crate::cache::{QueryKey, QueryValue};
use crate::doc::{heading_block_key, note_keys, notes_body, slug};
use crate::route::{AskParams, ChatMode, ClassTab, Route};
use crate::state::{State, ToastAction, ToastVariant};
use crate::state_class::{digests_key, SELECT_MODEL};
use crate::state_jobs::FullRunKind;
use crate::today_model::to_course_digest;

pub const COMPOSER_KEY: &str = "ask-composer-input";
pub const TRANSCRIPT_KEY: &str = "ask-transcript";

/// Where a chat lives. `thread` is `None` for a new chat that has sent nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AskPlace {
    pub root: String,
    /// A class, or `.library` for the whole library.
    pub course: String,
    pub thread: Option<String>,
}

/// The answer a thread is getting, or how its last one ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveAnswer {
    pub root: String,
    pub course: String,
    pub mode: ChatMode,
    pub text: String,
    pub status: String,
    pub failed: bool,
    pub in_flight: bool,
}

pub enum AskDialog {
    Rename {
        thread: String,
        title: Box<TextEdit>,
        busy: bool,
        error: Option<String>,
    },
    Delete {
        thread: String,
    },
    DeleteAll,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Dictation {
    #[default]
    Idle,
    Starting(AskPlace, DictationBase),
    Listening(AskPlace, DictationBase, f64),
    Stopping(AskPlace, DictationBase),
    /// The session was dropped and the microphone is not off yet.
    Cancelling,
}

impl Dictation {
    /// The composer keeps its text while this is on.
    pub fn active(&self) -> bool {
        !matches!(self, Self::Idle | Self::Cancelling)
    }

    fn base(&self) -> Option<(&AskPlace, &DictationBase)> {
        match self {
            Self::Starting(at, base) | Self::Listening(at, base, _) | Self::Stopping(at, base) => {
                Some((at, base))
            }
            _ => None,
        }
    }
}

pub struct AskState {
    drafts: HashMap<AskPlace, TextEdit>,
    /// By thread id.
    pub live: HashMap<String, LiveAnswer>,
    /// Why the last send of this place did not start.
    gate: Option<(AskPlace, String)>,
    /// The mode of a chat that has no thread yet.
    new_mode: ChatMode,
    /// Open the newest chat once the list is in.
    auto_select: bool,
    sending: bool,
    /// The open thread's lines, parsed.
    lines: Option<(AskPlace, Vec<ChatLine>)>,
    pub slash_index: usize,
    slash_dismissed: bool,
    pub artifact: FullRunKind,
    pub artifact_hint: Option<String>,
    launching: HashSet<(String, String, &'static str)>,
    pub filter: TextEdit,
    pub row_menu: Option<String>,
    pub course_menu: bool,
    pub dialog: Option<AskDialog>,
    pub dictation: Dictation,
    /// Counts dictation sessions, so a late start answer knows it is late.
    session: u64,
    pub mic: bool,
    focus_composer: bool,
    focus_rename: bool,
    to_bottom: bool,
    /// The class and the heading of its notes a citation opens.
    note: Option<(String, String, Option<String>)>,
}

impl Default for AskState {
    fn default() -> Self {
        Self {
            drafts: HashMap::new(),
            live: HashMap::new(),
            gate: None,
            new_mode: ChatMode::Ask,
            auto_select: false,
            sending: false,
            lines: None,
            slash_index: 0,
            slash_dismissed: false,
            artifact: FullRunKind::Deck,
            artifact_hint: None,
            launching: HashSet::new(),
            filter: TextEdit::new(""),
            row_menu: None,
            course_menu: false,
            dialog: None,
            dictation: Dictation::Idle,
            session: 0,
            mic: cfg!(target_os = "macos"),
            focus_composer: false,
            focus_rename: false,
            to_bottom: false,
            note: None,
        }
    }
}

fn threads_key(root: &str, course: &str) -> QueryKey {
    QueryKey::ChatThreads {
        root: root.into(),
        course: course.into(),
    }
}

fn thread_key(root: &str, course: &str, thread: &str) -> QueryKey {
    QueryKey::ChatThread {
        root: root.into(),
        course: course.into(),
        thread: thread.into(),
    }
}

fn provider_label(id: &str) -> &str {
    match id {
        "codex" => "Codex",
        "claude" => "Claude",
        "grok" => "Grok",
        "ollama" => "Ollama",
        "lmstudio" => "LM Studio",
        "openai_api" => "OpenAI API",
        "anthropic_api" => "Anthropic API",
        other => other,
    }
}

fn signed_out(label: &str, reason: &str) -> String {
    let reason = reason.trim();
    if reason.starts_with("Arbor worker unavailable") {
        reason.to_string()
    } else if reason.is_empty() {
        format!("{label} is not authenticated")
    } else {
        format!("{label} is not authenticated: {reason}")
    }
}

/// A question on its way: what the runner needs once the screen has moved on.
struct Send {
    place: AskPlace,
    question: String,
    mode: ChatMode,
    provider: String,
    model: String,
    history: Vec<Value>,
    digests: Vec<String>,
    focus: Option<ChatFocus>,
}

/// The steps before the worker starts: sign-in, the thread, the question's line. A thread made
/// here is removed again when its first line can't be added (B135).
fn open_question(backend: &dyn Backend, send: &Send, line: &Value) -> Result<ThreadMeta, String> {
    let label = provider_label(&send.provider);
    let auth = backend
        .check_auth(CheckAuthArgs {
            provider: Some(send.provider.clone()),
            force: Some(true),
        })
        .map_err(|e| signed_out(label, &e.message))?;
    if !auth.authenticated {
        return Err(signed_out(label, &auth.reason));
    }
    let (root, course) = (send.place.root.clone(), send.place.course.clone());
    let thread = match &send.place.thread {
        Some(thread) => thread.clone(),
        None => {
            backend
                .create_chat_thread(CreateChatThreadArgs {
                    root: root.clone(),
                    course: course.clone(),
                    mode: send.mode.as_str().into(),
                })
                .map_err(|e| e.message)?
                .id
        }
    };
    let added = backend.append_chat_thread_lines(AppendChatThreadLinesArgs {
        root: root.clone(),
        course: course.clone(),
        thread: thread.clone(),
        lines: vec![line.clone()],
    });
    added.map_err(|e| {
        if send.place.thread.is_none() {
            let _ = backend.delete_chat_thread(DeleteChatThreadArgs {
                root,
                course,
                thread,
            });
        }
        e.message
    })
}

impl State {
    // --- the open chat -------------------------------------------------------------------------

    fn ask_params_mut(&mut self) -> Option<&mut AskParams> {
        match &mut self.route {
            Route::Ask(params)
            | Route::Class {
                tab: ClassTab::Ask(params),
                ..
            } => Some(params),
            _ => None,
        }
    }

    pub fn ask_params(&self) -> Option<&AskParams> {
        match &self.route {
            Route::Ask(params)
            | Route::Class {
                tab: ClassTab::Ask(params),
                ..
            } => Some(params),
            _ => None,
        }
    }

    /// The chat on screen; `None` on other screens and with no library.
    pub fn ask_place(&self) -> Option<AskPlace> {
        let thread = self.ask_params()?.thread.clone();
        let (root, course) = match &self.route {
            Route::Class { root, course, .. } => (root.clone(), course.clone()),
            _ => (self.active_root_path()?, LIBRARY_CHAT_SCOPE.to_string()),
        };
        Some(AskPlace {
            root,
            course,
            thread,
        })
    }

    /// Drops what the chat on screen does not keep: dictation, and the status of a done answer.
    pub fn leave_ask(&mut self) {
        self.cancel_dictation();
        self.ask.live.retain(|_, live| live.in_flight);
        self.ask.gate = None;
        self.ask.row_menu = None;
        self.ask.course_menu = false;
        self.ask.dialog = None;
        self.ask.slash_index = 0;
        self.ask.slash_dismissed = false;
        self.ask.artifact_hint = None;
    }

    pub fn enter_ask(&mut self) {
        let Some(place) = self.ask_place() else {
            return;
        };
        self.ask.filter = TextEdit::new("");
        let params = self.ask_params_mut().map(|p| {
            let all = p.clone();
            p.mode = None;
            p.prompt = None;
            all
        });
        let params = params.unwrap_or_default();
        self.ask.new_mode = params.mode.unwrap_or_default();
        self.ask.auto_select = params == AskParams::default();
        if let Some(prompt) = params.prompt.filter(|_| place.thread.is_none()) {
            self.set_ask_draft(&prompt);
            self.ask_send(&prompt, self.ask.new_mode);
        }
    }

    /// Fetches what the open chat shows.
    pub fn ensure_ask_data(&mut self) {
        let Some(place) = self.ask_place() else {
            return;
        };
        if is_library(&place.course) {
            self.fetch(QueryKey::CourseMeta {
                root: place.root.clone(),
            });
            self.fetch(QueryKey::Library {
                root: place.root.clone(),
            });
            for course in self.cached_courses_for_root(&place.root) {
                self.fetch(digests_key(&place.root, &course));
            }
        }
        self.fetch(threads_key(&place.root, &place.course));
        self.open_newest_chat();
        if let Some(AskPlace {
            root,
            course,
            thread: Some(thread),
        }) = self.ask_place()
        {
            self.fetch(thread_key(&root, &course, &thread));
        }
        self.sync_ask_lines();
    }

    pub fn ask_landed(&mut self, key: &QueryKey) {
        if let QueryKey::ChatThreads { .. } = key {
            self.ensure_ask_data();
        }
        self.sync_ask_lines();
    }

    /// Opens the newest chat on an Ask that named nothing. Ticked lectures scope a new question,
    /// so they start a new chat.
    fn open_newest_chat(&mut self) {
        let Some(place) = self.ask_place().filter(|_| self.ask.auto_select) else {
            return;
        };
        let Some(threads) = self.chat_threads(&place) else {
            return;
        };
        let newest = threads.first().map(|t| t.id.clone());
        self.ask.auto_select = false;
        if self.ask_ticked(&place).is_empty() {
            if let (Some(params), Some(id)) = (self.ask_params_mut(), newest) {
                params.thread = Some(id);
            }
        }
    }

    fn sync_ask_lines(&mut self) {
        let Some(place) = self.ask_place() else {
            self.ask.lines = None;
            return;
        };
        let Some(thread) = &place.thread else {
            self.ask.lines = None;
            return;
        };
        let lines = match self
            .cache
            .get(&thread_key(&place.root, &place.course, thread))
        {
            Some(Ok(QueryValue::ChatThread(values))) => values
                .iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect(),
            _ => Vec::new(),
        };
        self.ask.lines = Some((place, lines));
    }

    pub fn ask_lines(&self) -> &[ChatLine] {
        match &self.ask.lines {
            Some((at, lines)) if self.ask_place().as_ref() == Some(at) => lines,
            _ => &[],
        }
    }

    /// Why the open chat can't be read.
    pub fn ask_read_error(&self) -> Option<String> {
        let place = self.ask_place()?;
        let key = thread_key(&place.root, &place.course, place.thread.as_deref()?);
        match self.cache.get(&key)? {
            Err(err) => Some(err.message.clone()),
            Ok(_) => None,
        }
    }

    /// `None` while the list is on its way.
    pub fn chat_threads(&self, place: &AskPlace) -> Option<&[ThreadMeta]> {
        match self.cache.get(&threads_key(&place.root, &place.course))? {
            Ok(QueryValue::ChatThreads(threads)) => Some(threads),
            _ => Some(&[]),
        }
    }

    fn change_chat(&mut self, thread: Option<String>) {
        if self.ask_params().is_none_or(|p| p.thread == thread) {
            self.ask.auto_select = false;
            return;
        }
        self.leave_ask();
        self.ask.auto_select = false;
        self.ask.new_mode = ChatMode::Ask;
        if let Some(params) = self.ask_params_mut() {
            params.thread = thread;
        }
        self.ensure_ask_data();
    }

    pub fn open_chat(&mut self, thread: &str) {
        self.change_chat(Some(thread.into()));
    }

    pub fn new_chat(&mut self) {
        self.change_chat(None);
    }

    pub fn open_ask_scope(&mut self, course: &str) {
        let Some(place) = self.ask_place() else {
            return;
        };
        self.ask.course_menu = false;
        if place.course == course {
            return;
        }
        if is_library(course) {
            self.navigate(Route::Ask(AskParams::default()));
        } else {
            self.open_class_ask(&place.root, course);
        }
    }

    pub fn set_chats_open(&mut self, open: bool) {
        self.ui_state.state.threads_open = open;
        self.ui_state.mark_dirty(self.clock);
    }

    /// The ticked lectures the next question is about.
    pub fn ask_ticked(&self, place: &AskPlace) -> Vec<String> {
        if is_library(&place.course) {
            Vec::new()
        } else {
            self.ticked(&place.root, &place.course)
        }
    }

    /// Opens the Overview at a heading of the course notes, or at their start.
    pub fn open_course_notes(&mut self, root: &str, course: &str, heading: Option<&str>) {
        self.open_class_tab(root, course, ClassTab::Overview);
        self.workspace.notes_closed = false;
        let heading = heading.map(str::to_string);
        self.ask.note = Some((root.into(), course.into(), heading));
    }

    /// Where a citation of the course notes scrolls, once they are in: the heading it names, or
    /// the notes' card when they have no such heading.
    pub fn take_note_key(&mut self) -> Option<String> {
        let (root, course, heading) = self.ask.note.take()?;
        let here = matches!(&self.route, Route::Class { root: r, course: c, tab: ClassTab::Overview, .. } if *r == root && *c == course);
        if !here {
            return None;
        }
        let Some(notes) = self.course_notes(&root, &course) else {
            self.ask.note = Some((root, course, heading));
            return None;
        };
        let wanted = heading.map(|h| heading_block_key(&slug(&h)));
        let found = note_keys(notes_body(notes))
            .into_iter()
            .map(|(_, key)| key)
            .find(|key| Some(key) == wanted.as_ref());
        Some(found.unwrap_or_else(|| "overview-course-notes".into()))
    }

    pub fn drop_ask_focus(&mut self) {
        if let Some(params) = self.ask_params_mut() {
            params.focus = None;
        }
    }

    // --- the composer --------------------------------------------------------------------------

    pub fn ask_draft(&self) -> TextEdit {
        self.ask_place()
            .and_then(|p| self.ask.drafts.get(&p).cloned())
            .unwrap_or_else(|| TextEdit::new(""))
    }

    /// "Codex gpt-5.4".
    pub fn provider_line(&self, root: &str) -> String {
        let chosen = provider_and_model(&self.settings.clone().unwrap_or_default(), root);
        let model = chosen.model.unwrap_or_default();
        format!("{} {model}", provider_label(&chosen.provider))
            .trim_end()
            .to_string()
    }

    pub fn ask_draft_mut(&mut self) -> &mut TextEdit {
        match self.ask_place() {
            Some(place) => self
                .ask
                .drafts
                .entry(place)
                .or_insert_with(|| TextEdit::new("")),
            None => &mut self.scratch_edit,
        }
    }

    pub fn set_ask_draft(&mut self, text: &str) {
        *self.ask_draft_mut() = TextEdit::new(text);
        self.ask_draft_changed();
    }

    pub fn ask_draft_changed(&mut self) {
        self.ask.slash_index = 0;
        self.ask.slash_dismissed = false;
    }

    pub fn ask_slash_options(&self) -> Vec<(&'static str, &'static str)> {
        if self.ask.slash_dismissed || self.ask_busy() {
            return Vec::new();
        }
        slash_options(&self.ask_draft().text)
    }

    pub fn ask_move_slash(&mut self, down: bool) {
        let n = self.ask_slash_options().len().max(1);
        let step = if down { 1 } else { n - 1 };
        self.ask.slash_index = (self.ask.slash_index + step) % n;
    }

    pub fn ask_pick_slash(&mut self, index: usize) {
        if let Some((command, _)) = self.ask_slash_options().get(index) {
            self.set_ask_draft(&format!("{command} "));
            self.ask.focus_composer = true;
        }
    }

    pub fn ask_dismiss_slash(&mut self) {
        self.ask.slash_dismissed = true;
    }

    pub fn ask_mode(&self) -> ChatMode {
        let Some(place) = self.ask_place() else {
            return ChatMode::Ask;
        };
        let meta = place.thread.as_ref().and_then(|id| {
            self.chat_threads(&place)?
                .iter()
                .find(|meta| meta.id == *id)
        });
        meta.and_then(|m| ChatMode::parse(&m.mode))
            .unwrap_or(self.ask.new_mode)
    }

    pub fn set_ask_mode(&mut self, mode: ChatMode) {
        let Some(place) = self.ask_place() else {
            return;
        };
        let Some(thread) = place.thread else {
            self.ask.new_mode = mode;
            return;
        };
        if self.ask_mode() == mode {
            return;
        }
        let (root, course) = (place.root, place.course);
        let args = SetChatThreadModeArgs {
            root: root.clone(),
            course: course.clone(),
            thread,
            mode: mode.as_str().into(),
        };
        self.background(
            move |backend| backend.set_chat_thread_mode(args),
            move |s, result| match result {
                Ok(meta) => s.put_chat_meta(&root, &course, meta),
                Err(err) => {
                    s.push_toast(ToastVariant::Error, err.message, None);
                }
            },
        );
    }

    pub fn toggle_ask_mode(&mut self) {
        if !self.ask_busy() && !self.ask.dictation.active() {
            self.set_ask_mode(self.ask_mode().other());
        }
    }

    /// The open chat is being answered.
    pub fn ask_busy(&self) -> bool {
        self.ask_live().is_some_and(|live| live.in_flight)
    }

    pub fn ask_live(&self) -> Option<&LiveAnswer> {
        self.ask.live.get(self.ask_params()?.thread.as_deref()?)
    }

    /// The line over the composer, and whether it is an error.
    pub fn ask_status(&self) -> (String, bool) {
        let live = self.ask_live();
        if !live.is_some_and(|l| l.in_flight) {
            if let Some((at, text)) = &self.ask.gate {
                if self.ask_place().as_ref() == Some(at) {
                    return (text.clone(), true);
                }
            }
        }
        live.map_or_else(Default::default, |l| (l.status.clone(), l.failed))
    }

    pub fn can_submit_ask(&self) -> bool {
        !self.ask.sending
            && !self.ask_busy()
            && !self.ask.dictation.active()
            && !self.ask_draft().text.trim().is_empty()
    }

    pub fn submit_ask(&mut self) {
        if !self.can_submit_ask() {
            return;
        }
        let text = self.ask_draft().text.clone();
        let (command, rest) = parse_slash(&text);
        let question = rest.trim();
        let mode = command.unwrap_or_else(|| self.ask_mode());
        if let Some(mode) = command {
            self.set_ask_mode(mode);
        }
        if question.is_empty() {
            self.set_ask_draft("");
            return;
        }
        self.ask_send(question, mode);
    }

    // --- the chat runner -----------------------------------------------------------------------

    fn ask_send(&mut self, question: &str, mode: ChatMode) {
        let question = question.trim().to_string();
        let Some(place) = self.ask_place() else {
            return;
        };
        if question.is_empty() || self.ask.sending || self.ask_busy() {
            return;
        }
        let chosen = provider_and_model(&self.settings.clone().unwrap_or_default(), &place.root);
        let Some(model) = chosen.model.filter(|m| !m.trim().is_empty()) else {
            self.ask.gate = Some((place, SELECT_MODEL.into()));
            return;
        };
        self.ask.gate = None;
        self.ask.sending = true;
        let history = self
            .ask_lines()
            .iter()
            .filter(|l| l.role == "user" || l.role == "assistant")
            .map(|l| json!({"role": l.role, "content": l.content.clone().unwrap_or_default()}))
            .collect();
        let send = Send {
            digests: self.ask_ticked(&place),
            focus: self.ask_params().and_then(|p| p.focus.clone()),
            place,
            mode,
            provider: chosen.provider,
            model: model.trim().into(),
            history,
            question,
        };
        let line = json!({
            "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "role": "user",
            "mode": mode.as_str(),
            "content": send.question,
        });
        let sent = self.ask_draft().text.clone();
        self.background(
            move |backend| {
                let opened = open_question(backend, &send, &line);
                (send, line, opened)
            },
            move |s, (send, line, opened)| {
                s.ask.sending = false;
                match opened {
                    Ok(meta) => s.question_opened(send, line, meta, &sent),
                    Err(message) => {
                        s.push_log(message.clone());
                        s.ask.gate = Some((send.place, message));
                    }
                }
            },
        );
    }

    /// The question is in its thread: shows it there and starts the answer.
    fn question_opened(&mut self, send: Send, line: Value, meta: ThreadMeta, sent: &str) {
        let (root, course) = (send.place.root.clone(), send.place.course.clone());
        let thread = meta.id.clone();
        // text typed while the send was on its way stays
        if let Some(draft) = self.ask.drafts.remove(&send.place) {
            if draft.text != sent {
                let place = AskPlace {
                    thread: Some(thread.clone()),
                    ..send.place.clone()
                };
                self.ask.drafts.insert(place, draft);
            }
        }
        self.ask.live.insert(
            thread.clone(),
            LiveAnswer {
                root: root.clone(),
                course: course.clone(),
                mode: send.mode,
                status: "Retrieving".into(),
                in_flight: true,
                ..LiveAnswer::default()
            },
        );
        self.put_chat_meta(&root, &course, meta);
        self.add_chat_line(&root, &course, &thread, line);
        if self.ask_place().as_ref() == Some(&send.place) {
            self.ask.auto_select = false;
            self.ask.to_bottom = true;
            if let Some(params) = self.ask_params_mut() {
                params.thread = Some(thread.clone());
                if params.focus == send.focus {
                    params.focus = None;
                }
            }
        }
        self.ensure_ask_data();
        let label = provider_label(&send.provider).to_string();
        let args = StartChatArgs {
            root,
            course,
            thread: thread.clone(),
            question: send.question,
            mode: send.mode.as_str().into(),
            provider: Some(send.provider),
            model: send.model,
            history: send.history,
            digests: Some(send.digests).filter(|d| !d.is_empty()),
            focus: send.focus,
        };
        self.background(
            move |backend| backend.start_chat(args),
            move |s, result| {
                if let Err(err) = result {
                    let message = if err.message.is_empty() {
                        signed_out(&label, "")
                    } else {
                        err.message
                    };
                    s.chat_failed(&thread, message);
                }
            },
        );
    }

    /// Puts `meta` first in the cached list and asks for the list again.
    fn put_chat_meta(&mut self, root: &str, course: &str, meta: ThreadMeta) {
        let key = threads_key(root, course);
        if let Some(Ok(QueryValue::ChatThreads(threads))) = self.cache.get(&key) {
            let mut threads = threads.clone();
            threads.retain(|t| t.id != meta.id);
            threads.insert(0, meta);
            self.patch_query(&key, QueryValue::ChatThreads(threads));
        } else {
            self.cache.invalidate(&key);
        }
        self.ensure_ask_data();
    }

    fn add_chat_line(&mut self, root: &str, course: &str, thread: &str, line: Value) {
        let key = thread_key(root, course, thread);
        let mut lines = match self.cache.get(&key) {
            Some(Ok(QueryValue::ChatThread(lines))) => lines.clone(),
            _ => Vec::new(),
        };
        lines.push(line);
        self.patch_query(&key, QueryValue::ChatThread(lines));
        self.sync_ask_lines();
    }

    /// Shows `value` at once; the next `ensure` still asks for the stored one.
    fn patch_query(&mut self, key: &QueryKey, value: QueryValue) {
        self.cache.invalidate(key);
        if let Some(generation) = self.cache.ensure(key) {
            self.cache.land(key, generation, Ok(value));
        }
        self.cache.invalidate(key);
    }

    pub fn chat_retrieved(&mut self, thread: &str) {
        if let Some(live) = self.ask.live.get_mut(thread) {
            live.status = "Answering".into();
        }
    }

    pub fn chat_delta(&mut self, thread: &str, text: &str) {
        if let Some(live) = self.ask.live.get_mut(thread) {
            live.text.push_str(text);
        }
    }

    /// Core has saved the answer by now.
    pub fn chat_done(&mut self, thread: &str, answer: ChatLine) {
        if let Some((root, course)) = self.end_live(thread, "Done".into(), false) {
            if let Ok(line) = serde_json::to_value(answer) {
                self.add_chat_line(&root, &course, thread, line);
            }
            self.cache.invalidate(&threads_key(&root, &course));
            self.ensure_ask_data();
        }
    }

    pub fn chat_failed(&mut self, thread: &str, message: String) {
        self.push_log(format!("Chat failed: {message}"));
        if let Some((root, course)) = self.end_live(thread, message, true) {
            self.cache.invalidate(&thread_key(&root, &course, thread));
            self.ensure_ask_data();
        }
    }

    fn end_live(&mut self, thread: &str, status: String, failed: bool) -> Option<(String, String)> {
        let live = self.ask.live.get_mut(thread)?;
        live.in_flight = false;
        live.text.clear();
        live.status = status;
        live.failed = failed;
        let at = (live.root.clone(), live.course.clone());
        if self.ask_params().and_then(|p| p.thread.as_deref()) != Some(thread) {
            self.ask.live.remove(thread);
        }
        Some(at)
    }

    // --- chats ---------------------------------------------------------------------------------

    pub fn open_rename_chat(&mut self, thread: &str, title: &str) {
        self.ask.row_menu = None;
        self.ask.focus_rename = true;
        self.ask.dialog = Some(AskDialog::Rename {
            thread: thread.into(),
            title: Box::new(TextEdit::new(title)),
            busy: false,
            error: None,
        });
    }

    pub fn save_rename_chat(&mut self) {
        let Some(place) = self.ask_place() else {
            return;
        };
        let Some(AskDialog::Rename {
            thread,
            title,
            busy,
            ..
        }) = self.ask.dialog.as_mut()
        else {
            return;
        };
        let text = title.text.trim().to_string();
        if *busy || text.is_empty() {
            return;
        }
        *busy = true;
        let args = RenameChatThreadArgs {
            root: place.root.clone(),
            course: place.course.clone(),
            thread: thread.clone(),
            title: text,
        };
        self.background(
            move |backend| backend.rename_chat_thread(args),
            move |s, result| match result {
                Ok(_) => {
                    if matches!(s.ask.dialog, Some(AskDialog::Rename { .. })) {
                        s.ask.dialog = None;
                    }
                    s.cache.invalidate(&threads_key(&place.root, &place.course));
                    s.ensure_ask_data();
                }
                Err(err) => {
                    if let Some(AskDialog::Rename { busy, error, .. }) = s.ask.dialog.as_mut() {
                        *busy = false;
                        *error = Some(err.message);
                    }
                }
            },
        );
    }

    /// Runs the open Delete or Delete all dialog.
    pub fn confirm_delete_chats(&mut self) {
        let Some(place) = self.ask_place() else {
            return;
        };
        let thread = match self.ask.dialog.take() {
            Some(AskDialog::Delete { thread }) => Some(thread),
            Some(AskDialog::DeleteAll) => None,
            other => {
                self.ask.dialog = other;
                return;
            }
        };
        let (root, course) = (place.root.clone(), place.course.clone());
        let gone = thread.clone();
        self.background(
            move |backend| match thread {
                Some(thread) => backend.delete_chat_thread(DeleteChatThreadArgs {
                    root,
                    course,
                    thread,
                }),
                None => backend.delete_all_chat_threads(DeleteAllChatThreadsArgs { root, course }),
            },
            move |s, result| s.chats_deleted(&place, gone.as_deref(), result.err()),
        );
    }

    fn chats_deleted(
        &mut self,
        place: &AskPlace,
        gone: Option<&str>,
        err: Option<arbor_core::ApiError>,
    ) {
        if let Some(err) = err {
            self.push_toast(ToastVariant::Error, err.message, None);
        } else {
            let hit = |id: &str| gone.is_none_or(|g| g == id);
            self.ask.drafts.retain(|at, _| {
                at.root != place.root
                    || at.course != place.course
                    || !at.thread.as_deref().is_some_and(hit)
            });
            self.ask.live.retain(|id, live| {
                live.root != place.root || live.course != place.course || !hit(id)
            });
            let here = self.ask_place();
            if here.is_some_and(|h| {
                h.root == place.root
                    && h.course == place.course
                    && h.thread.as_deref().is_some_and(hit)
            }) {
                self.new_chat();
            }
        }
        self.cache
            .invalidate(&threads_key(&place.root, &place.course));
        self.ensure_ask_data();
    }

    /// Closes the top dialog, menu or slash list of Ask, or stops dictation.
    pub fn escape_ask_layers(&mut self) -> bool {
        if self.search.open {
            return false;
        }
        if self.ask.dialog.take().is_some()
            || std::mem::take(&mut self.ask.course_menu)
            || self.ask.row_menu.take().is_some()
        {
            return true;
        }
        // capture sees Esc before the composer does
        if !self.ask_slash_options().is_empty() {
            self.ask_dismiss_slash();
            return true;
        }
        let on = self.ask.dictation.active();
        self.cancel_dictation();
        on
    }

    // --- study jobs ----------------------------------------------------------------------------

    /// The lectures an answer's cards come from (those it cites, else the ticked ones) and their
    /// class. `None` when there are none, or they are of more than one class.
    fn answer_scope(&self, place: &AskPlace, line: &ChatLine) -> Option<(String, Vec<String>)> {
        let courses = if is_library(&place.course) {
            self.cached_courses_for_root(&place.root)
        } else {
            vec![place.course.clone()]
        };
        let known: Vec<String> = courses
            .iter()
            .flat_map(|c| {
                self.cached_digests(&place.root, c)
                    .into_iter()
                    .map(|d| to_course_digest(c, &d.path))
            })
            .collect();
        let mut digests = cited_lectures(
            line,
            &place.course,
            (!known.is_empty()).then_some(&known[..]),
        );
        if digests.is_empty() {
            digests = self.ask_ticked(place);
        }
        let course = course_of_path(digests.first()?);
        digests
            .iter()
            .all(|d| course_of_path(d) == course)
            .then_some((course, digests))
    }

    /// The class has a study job going, or one is about to start.
    fn study_busy(&self, root: &str, course: &str) -> bool {
        self.live_jobs
            .iter()
            .any(|j| j.root == root && j.course.as_deref() == Some(course) && j.kind != "update")
            || self
                .ask
                .launching
                .iter()
                .any(|(r, c, _)| r == root && c == course)
    }

    pub fn can_study_answer(&self, line: &ChatLine) -> bool {
        let Some(place) = self.ask_place() else {
            return false;
        };
        !self.read_is_viewer(&place.root)
            && line
                .content
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            && self
                .answer_scope(&place, line)
                .is_some_and(|(course, _)| !self.study_busy(&place.root, &course))
    }

    pub fn study_answer(&mut self, kind: FullRunKind, line: &ChatLine) {
        let Some(place) = self.ask_place().filter(|_| self.can_study_answer(line)) else {
            return;
        };
        if let Some((course, digests)) = self.answer_scope(&place, line) {
            self.ask_start_study(&place.root, &course, kind, digests, line.content.clone());
        }
    }

    pub fn can_generate_artifact(&self) -> bool {
        self.ask_place().is_some_and(|p| {
            !is_library(&p.course)
                && !self.read_is_viewer(&p.root)
                && !self.study_busy(&p.root, &p.course)
        })
    }

    pub fn generate_artifact(&mut self) {
        if let Some(place) = self.ask_place().filter(|_| self.can_generate_artifact()) {
            let digests = self.ask_ticked(&place);
            self.ask_start_study(&place.root, &place.course, self.ask.artifact, digests, None);
        }
    }

    fn ask_start_study(
        &mut self,
        root: &str,
        course: &str,
        kind: FullRunKind,
        digests: Vec<String>,
        from_text: Option<String>,
    ) {
        let chosen = provider_and_model(&self.settings.clone().unwrap_or_default(), root);
        let Some(model) = chosen.model.filter(|m| !m.trim().is_empty()) else {
            // the library has no artifact row to say it in
            match self.ask_place().filter(|p| is_library(&p.course)) {
                Some(place) => self.ask.gate = Some((place, SELECT_MODEL.into())),
                None => self.ask.artifact_hint = Some(SELECT_MODEL.into()),
            }
            return;
        };
        self.ask.artifact_hint = None;
        let (skill, name) = match kind {
            FullRunKind::Deck => ("flashcards", "Flashcard"),
            FullRunKind::Quiz => ("quiz", "Quiz"),
        };
        let place = (root.to_string(), course.to_string(), skill);
        self.ask.launching.insert(place.clone());
        let args = StartStudyJobArgs {
            root: root.into(),
            course: course.into(),
            skill: skill.into(),
            force: Some(false),
            model: Some(model),
            provider: Some(chosen.provider),
            digests: Some(digests).filter(|d| !d.is_empty()),
            from_text,
            thorough: None,
        };
        self.background(
            move |backend| backend.start_study_job(args),
            move |s, result| {
                s.ask.launching.remove(&place);
                match result {
                    Ok(job) => s.push_log(format!("{name} job {job} started.")),
                    Err(err) => {
                        s.push_log(format!(
                            "{name} generation failed to start: {}",
                            err.message
                        ));
                        let log = Some(ToastAction::ViewLog);
                        s.push_toast(ToastVariant::Error, err.message, log);
                    }
                }
            },
        );
    }

    // --- dictation -----------------------------------------------------------------------------

    pub fn press_mic(&mut self) {
        match std::mem::take(&mut self.ask.dictation) {
            Dictation::Listening(at, base, _) => {
                self.ask.dictation = Dictation::Stopping(at, base);
                self.background(|b| b.stop_dictation(), |_, _| {});
            }
            Dictation::Idle if !self.ask_busy() => self.start_dictation(),
            other => self.ask.dictation = other,
        }
    }

    fn start_dictation(&mut self) {
        let Some(place) = self.ask_place() else {
            return;
        };
        let draft = self.ask_draft();
        let (start, end) = draft.range();
        let base = DictationBase {
            text: draft.text.clone(),
            start,
            end,
        };
        self.ask.session += 1;
        let session = self.ask.session;
        self.ask.focus_composer = true;
        self.ask.dictation = Dictation::Starting(place, base);
        self.background(
            |b| b.start_dictation(),
            move |s, result| {
                let current = s.ask.session == session && s.ask.dictation.active();
                match result {
                    Err(err) if current => s.fail_dictation(None, err.message),
                    // cancelled before it had begun: the cancel may have run first
                    Ok(())
                        if s.ask.session == session && s.ask.dictation == Dictation::Cancelling =>
                    {
                        s.background(|b| b.cancel_dictation(), |_, _| {});
                    }
                    _ => {}
                }
            },
        );
    }

    /// Drops the session and puts the text back as it was before it.
    pub fn cancel_dictation(&mut self) {
        if !self.ask.dictation.active() {
            return;
        }
        self.restore_dictation_base();
        self.ask.dictation = Dictation::Cancelling;
        self.background(
            |b| b.cancel_dictation(),
            |s, _| {
                if s.ask.dictation == Dictation::Cancelling {
                    s.ask.dictation = Dictation::Idle;
                }
            },
        );
    }

    fn restore_dictation_base(&mut self) {
        if let Some((at, base)) = self.ask.dictation.base() {
            let mut edit = TextEdit::new(&base.text);
            edit.set_selection(base.start, base.end);
            self.ask.drafts.insert(at.clone(), edit);
        }
    }

    pub fn dictation_event(&mut self, event: DictationEvent) {
        match (event, std::mem::take(&mut self.ask.dictation)) {
            (DictationEvent::Listening, Dictation::Starting(at, base)) => {
                self.ask.dictation = Dictation::Listening(at, base, self.clock);
            }
            (DictationEvent::Partial { text }, on) if on.active() => {
                self.write_dictation(&on, &text);
                self.ask.dictation = on;
            }
            (DictationEvent::Final { text }, on) if on.active() => {
                self.write_dictation(&on, &text);
                self.ask.focus_composer = true;
            }
            (DictationEvent::Error { code, message }, on) if on.active() => {
                self.ask.dictation = on;
                self.fail_dictation(Some(&code), message);
            }
            (_, on) => self.ask.dictation = on,
        }
    }

    fn write_dictation(&mut self, on: &Dictation, spoken: &str) {
        if let Some((at, base)) = on.base() {
            let (text, caret) = splice_dictation(base, spoken);
            let mut edit = TextEdit::new(&text);
            edit.set_caret(caret);
            self.ask.drafts.insert(at.clone(), edit);
        }
    }

    fn fail_dictation(&mut self, code: Option<&str>, message: String) {
        self.restore_dictation_base();
        self.ask.dictation = Dictation::Idle;
        let pane = match code {
            Some("microphone_denied") => Some("microphone"),
            Some("speech_denied") => Some("speech"),
            Some("dictation_disabled" | "assets_missing") => Some("dictation"),
            _ => None,
        };
        self.push_toast(
            ToastVariant::Error,
            message,
            pane.map(ToastAction::OpenPrivacy),
        );
    }

    pub fn open_privacy_pane(&mut self, pane: &str) {
        let args = OpenPrivacySettingsArgs { pane: pane.into() };
        self.background(
            move |b| b.open_privacy_settings(args),
            |s, result| {
                if let Err(err) = result {
                    s.push_toast(ToastVariant::Error, err.message, None);
                }
            },
        );
    }

    /// Focus and scroll requests, and the dictation clock.
    pub fn poll_ask(&mut self, tx: &mut Tx) -> bool {
        if std::mem::take(&mut self.ask.focus_composer) {
            tx.focus_when_shown(COMPOSER_KEY, false);
        }
        if std::mem::take(&mut self.ask.focus_rename) {
            tx.focus_when_shown("rename-chat-input", false);
        }
        if std::mem::take(&mut self.ask.to_bottom) {
            tx.scroll_to_bottom_instant(TRANSCRIPT_KEY);
        }
        if let Some(key) = self.take_note_key() {
            tx.scroll_center(key);
        }
        let listening = matches!(self.ask.dictation, Dictation::Listening(..));
        if listening {
            tx.wake_after(Duration::from_millis(500));
        }
        listening
    }
}
