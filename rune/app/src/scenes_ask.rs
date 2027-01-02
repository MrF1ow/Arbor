//! Scenes of P9 Ask: a class's chat, the library's, an answer on its way, the slash list,
//! dictation and the rename dialog.

use arbor_core::api::chat::ThreadMeta;
use arbor_core::events::{CoreEvent, DictationEvent, ThreadId};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use arbor_core::settings::Appearance;
use chrono::{Duration, Utc};
use serde_json::{json, Value};

use crate::backend::Answers;
use crate::route::{AskParams, ClassTab, Route};
use crate::scenes::seeded_with;
use crate::state::State;

pub const ROOT: &str = "/demo/Knowledge";
pub const COURSE: &str = "Biology 101";
pub const THREAD: &str = "t-20261106T200000Z-aaaaaa";

pub fn threads() -> Vec<ThreadMeta> {
    let meta = |id: &str, title: &str, mode: &str, at: String| ThreadMeta {
        id: id.into(),
        title: title.into(),
        mode: mode.into(),
        created_at: at.clone(),
        updated_at: at,
    };
    vec![
        meta(
            THREAD,
            "Where does most of the ATP come from?",
            "ask",
            (Utc::now() - Duration::seconds(5)).to_rfc3339(),
        ),
        meta(
            "t-20261001T100000Z-bbbbbb",
            "Walk me through competitive inhibition",
            "explain",
            "2026-10-01T12:00:00.000Z".into(),
        ),
        meta(
            "t-20260928T100000Z-cccccc",
            "Km and Vmax in one line",
            "ask",
            "2026-09-28T12:00:00.000Z".into(),
        ),
    ]
}

pub fn lines(library: bool) -> Vec<Value> {
    let path = |rest: &str| {
        if library {
            format!("{COURSE}/{rest}")
        } else {
            rest.to_string()
        }
    };
    vec![
        json!({"ts": "2026-11-06T20:00:00Z", "role": "user", "mode": "ask",
            "content": "Where does most of the ATP come from?"}),
        json!({"ts": "2026-11-06T20:00:09Z", "role": "assistant", "mode": "ask", "supported": true,
        "content": "Most ATP comes from **oxidative phosphorylation**, not glycolysis:\n\n- Glycolysis nets 2 ATP per glucose.\n- The Krebs cycle adds 2 more.\n- The electron transport chain drives ATP synthase, for about 26 to 28.",
        "citations": [
            {"digest_path": path("digests/cell-respiration.md"), "heading_id": "Oxidative phosphorylation", "page_range": "3-4"},
            {"digest_path": path("course.md"), "heading_id": "Metabolism"}
        ]}),
        json!({"ts": "2026-11-06T20:01:00Z", "role": "user", "mode": "ask",
            "content": "Who won the 1998 World Cup?"}),
        json!({"ts": "2026-11-06T20:01:05Z", "role": "assistant", "mode": "ask", "supported": false,
            "content": "Your notes do not cover that.", "citations": []}),
    ]
}

/// The answers of a library with three chats, the first of them open.
pub fn chats(a: &mut Answers, library: bool) {
    a.list_chat_threads.returns(Ok(threads()));
    a.read_chat_thread.answers(move |args| {
        Ok(if args.thread == THREAD {
            lines(library)
        } else {
            Vec::new()
        })
    });
}

pub fn class_ask() -> Route {
    Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Ask(AskParams::default()),
        tick: Vec::new(),
    }
}

fn open(state: &mut State, appearance: Appearance, library: bool, more: impl FnOnce(&mut Answers)) {
    *state = seeded_with(appearance, |a| {
        chats(a, library);
        a.check_auth.returns(Ok(signed_in()));
        a.append_chat_thread_lines
            .returns(Ok(threads().swap_remove(0)));
        a.start_chat.returns(Ok(()));
        a.start_dictation.returns(Ok(()));
        a.cancel_dictation.returns(Ok(()));
        more(a);
    });
    state.system_dark = appearance == Appearance::Dark;
    state.ask.mic = true;
    state.navigate(if library {
        Route::Ask(AskParams::default())
    } else {
        class_ask()
    });
    debug_assert_eq!(
        state.ask_place().map(|p| p.course),
        Some(if library { LIBRARY_CHAT_SCOPE } else { COURSE }.to_string())
    );
}

pub fn signed_in() -> arbor_core::api::providers::AuthStatus {
    arbor_core::api::providers::AuthStatus {
        authenticated: true,
        reason: String::new(),
        docs_url: String::new(),
    }
}

fn streaming(state: &mut State, appearance: Appearance) {
    const QUESTION: &str = "How does ATP synthase work?";
    open(state, appearance, false, |a| {
        let mut list = threads();
        list[0].mode = "explain".into();
        a.append_chat_thread_lines.returns(Ok(list[0].clone()));
        a.list_chat_threads.returns(Ok(list));
        let mut all = lines(false);
        all.push(json!({"role": "user", "mode": "explain", "content": QUESTION}));
        a.read_chat_thread.returns(Ok(all));
    });
    state.set_ask_draft(QUESTION);
    state.submit_ask();
    let thread = || ThreadId::from(THREAD);
    state.apply_event(CoreEvent::ChatRetrieved { thread: thread() });
    state.apply_event(CoreEvent::ChatDelta {
        thread: thread(),
        text: "1. Protons flow back through the enzyme's **rotor**.\n2. The turning shaft".into(),
    });
}

pub fn ask(state: &mut State) {
    open(state, Appearance::Light, false, |_| {});
    let lecture = format!("{COURSE}/digests/cell-respiration.md");
    state.set_ticked(ROOT, COURSE, vec![lecture]);
}

pub fn ask_dark(state: &mut State) {
    open(state, Appearance::Dark, false, |_| {});
}

pub fn ask_library(state: &mut State) {
    open(state, Appearance::Light, true, |_| {});
}

pub fn ask_library_dark(state: &mut State) {
    open(state, Appearance::Dark, true, |_| {});
}

pub fn ask_streaming(state: &mut State) {
    streaming(state, Appearance::Light);
}

pub fn ask_streaming_dark(state: &mut State) {
    streaming(state, Appearance::Dark);
}

pub fn ask_slash(state: &mut State) {
    open(state, Appearance::Light, false, |_| {});
    state.new_chat();
    state.set_ask_draft("/");
}

pub fn ask_dictation(state: &mut State) {
    open(state, Appearance::Light, false, |_| {});
    state.press_mic();
    state.apply_event(CoreEvent::Dictation(DictationEvent::Listening));
    state.apply_event(CoreEvent::Dictation(DictationEvent::Partial {
        text: "what does the Krebs cycle".into(),
    }));
}

pub fn ask_rename(state: &mut State) {
    open(state, Appearance::Light, false, |_| {});
    state.open_rename_chat(THREAD, "Where does most of the ATP come from?");
}
