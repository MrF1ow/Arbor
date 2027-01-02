//! P9 tests for Ask (U1.3, U1.7, U2.22), the composer keys (U3.5) and the chat runner (U5.6).

use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::api::chat::{ChatFocus, ThreadMeta};
use arbor_core::events::{ChatLine, CoreEvent, DictationEvent, ThreadId};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use arbor_core::settings::Appearance;
use arbor_core::ApiError;
use rune::{Key, KeyEvent, Mods};

use crate::backend::{Answers, Backend, CoreBackend, FakeBackend};
use crate::route::{AskParams, ChatMode, ClassTab, Route};
use crate::runtime::{AppEventSink, UiMainThread};
use crate::scenes_ask::{chats, class_ask, signed_in, threads, COURSE, ROOT, THREAD};
use crate::state::State;
use crate::state_ask::{AskDialog, Dictation};
use crate::state_jobs::FullRunKind;
use crate::ui::ask::composer_key;
use crate::ui_state::{UiState, UiStateStore};

fn meta(id: &str) -> ThreadMeta {
    ThreadMeta {
        id: id.into(),
        title: "New chat".into(),
        mode: "ask".into(),
        created_at: "2026-11-06T20:00:00.000Z".into(),
        updated_at: "2026-11-06T20:00:00.000Z".into(),
    }
}

/// A class Ask that has no chats, signed in, whose runner always succeeds.
fn empty_ask(more: impl FnOnce(&mut Answers)) -> (State, Arc<FakeBackend>) {
    let (mut s, fake) = crate::scenes::seeded_parts(Appearance::Light, |a| {
        a.list_chat_threads.returns(Ok(Vec::new()));
        a.read_chat_thread.returns(Ok(Vec::new()));
        a.check_auth.returns(Ok(signed_in()));
        a.create_chat_thread.returns(Ok(meta(THREAD)));
        a.append_chat_thread_lines.returns(Ok(meta(THREAD)));
        a.set_chat_thread_mode.returns(Ok(meta(THREAD)));
        a.delete_chat_thread.returns(Ok(()));
        a.start_chat.returns(Ok(()));
        a.start_dictation.returns(Ok(()));
        a.stop_dictation.returns(Ok(()));
        a.cancel_dictation.returns(Ok(()));
        more(a);
    });
    s.navigate(class_ask());
    (s, fake)
}

/// The same class with the demo chats, the newest open.
fn full_ask(more: impl FnOnce(&mut Answers)) -> (State, Arc<FakeBackend>) {
    let (s, fake) = empty_ask(|a| {
        chats(a, false);
        more(a);
    });
    assert_eq!(open_thread(&s).as_deref(), Some(THREAD));
    (s, fake)
}

fn open_thread(s: &State) -> Option<String> {
    s.ask_params().and_then(|p| p.thread.clone())
}

fn names(fake: &FakeBackend, from: usize) -> Vec<&'static str> {
    fake.calls()[from..]
        .iter()
        .map(|c| c.function)
        .filter(|f| {
            [
                "check_auth",
                "create_chat_thread",
                "append_chat_thread_lines",
                "start_chat",
                "delete_chat_thread",
            ]
            .contains(f)
        })
        .collect()
}

fn answer(text: &str) -> ChatLine {
    serde_json::from_value(serde_json::json!({
        "ts": "2026-11-06T20:00:09Z", "role": "assistant", "mode": "ask",
        "supported": true, "content": text, "citations": []
    }))
    .unwrap()
}

fn key(key: Key, shift: bool) -> KeyEvent {
    KeyEvent {
        key,
        mods: Mods {
            shift,
            ..Mods::default()
        },
    }
}

#[test]
fn u5_6_the_runner_checks_sign_in_and_model_makes_the_thread_and_streams() {
    let (mut s, fake) = empty_ask(|a| {
        let asked = serde_json::json!({"role": "user", "content": "What is it?"});
        a.read_chat_thread.returns(Ok(vec![asked]));
    });
    assert_eq!(open_thread(&s), None);
    let before = fake.calls().len();
    s.set_ask_draft("  What is it? ");
    s.submit_ask();
    assert_eq!(
        names(&fake, before),
        [
            "check_auth",
            "create_chat_thread",
            "append_chat_thread_lines",
            "start_chat"
        ]
    );
    let sent = &fake.calls_to("start_chat")[0].args;
    assert!(sent.contains("question: \"What is it?\""), "{sent}");
    assert!(sent.contains("history: []"), "{sent}");
    assert_eq!(open_thread(&s).as_deref(), Some(THREAD));
    assert_eq!(s.ask_draft().text, "");
    assert_eq!(s.ask_lines()[0].content.as_deref(), Some("What is it?"));
    assert_eq!(s.ask_status(), ("Retrieving".into(), false));

    // A second question waits for the answer.
    s.set_ask_draft("More?");
    assert!(!s.can_submit_ask());

    let thread = || ThreadId::from(THREAD);
    s.apply_event(CoreEvent::ChatRetrieved { thread: thread() });
    assert_eq!(s.ask_status().0, "Answering");
    for text in ["Hello ", "world"] {
        s.apply_event(CoreEvent::ChatDelta {
            thread: thread(),
            text: text.into(),
        });
    }
    assert_eq!(s.ask_live().unwrap().text, "Hello world");
    fake.given(|a| {
        let lines = ["What is it?", "Hello world"];
        let roles = ["user", "assistant"];
        let stored = (0..2)
            .map(|i| serde_json::json!({"role": roles[i], "content": lines[i]}))
            .collect();
        a.read_chat_thread.returns(Ok(stored));
    });
    s.apply_event(CoreEvent::ChatDone {
        thread: thread(),
        answer: answer("Hello world"),
    });
    assert_eq!(s.ask_status(), ("Done".into(), false));
    assert_eq!(s.ask_lines().len(), 2);
    // Core stored the answer: the app adds no line of its own.
    assert_eq!(fake.calls_to("append_chat_thread_lines").len(), 1);
    assert!(s.can_submit_ask());

    // The next question carries what was said.
    s.submit_ask();
    let sent = &fake.calls_to("start_chat")[1].args;
    assert!(sent.contains("Hello world"), "{sent}");
    s.apply_event(CoreEvent::ChatFailed {
        thread: thread(),
        message: "The worker stopped.".into(),
    });
    assert_eq!(s.ask_status(), ("The worker stopped.".into(), true));
    assert!(!s.ask_busy());
}

#[test]
fn u5_6_a_send_that_cannot_start_says_why_and_keeps_the_draft() {
    let (mut s, fake) = empty_ask(|a| {
        let mut out = signed_in();
        out.authenticated = false;
        out.reason = "Not logged in".into();
        a.check_auth.returns(Ok(out));
    });
    s.set_ask_draft("Why?");
    s.submit_ask();
    assert_eq!(
        s.ask_status(),
        ("Codex is not authenticated: Not logged in".into(), true)
    );
    assert_eq!(s.ask_draft().text, "Why?");
    assert!(fake.calls_to("create_chat_thread").is_empty());

    s.settings.as_mut().unwrap().model_id = None;
    let checks = fake.calls_to("check_auth").len();
    s.submit_ask();
    assert_eq!(s.ask_status(), ("Select a model in Settings.".into(), true));
    assert_eq!(fake.calls_to("check_auth").len(), checks);
}

#[test]
fn u5_6_a_thread_made_for_a_line_that_fails_is_removed() {
    let (mut s, fake) = empty_ask(|a| {
        a.append_chat_thread_lines
            .returns(Err(ApiError::io("disk full")));
    });
    let before = fake.calls().len();
    s.set_ask_draft("Why?");
    s.submit_ask();
    assert_eq!(
        names(&fake, before),
        [
            "check_auth",
            "create_chat_thread",
            "append_chat_thread_lines",
            "delete_chat_thread"
        ]
    );
    assert_eq!(s.ask_status(), ("disk full".into(), true));
    assert_eq!(s.ask_draft().text, "Why?");
    assert_eq!(open_thread(&s), None);

    // A thread that was there before stays.
    let (mut s, fake) = full_ask(|a| {
        a.append_chat_thread_lines
            .returns(Err(ApiError::io("disk full")));
    });
    s.set_ask_draft("Why?");
    s.submit_ask();
    assert!(fake.calls_to("delete_chat_thread").is_empty());
}

#[test]
fn u5_6_an_answer_goes_on_while_another_screen_is_open() {
    let (mut s, _fake) = empty_ask(|_| {});
    s.set_ask_draft("Why?");
    s.submit_ask();
    s.navigate(Route::Today);
    s.apply_event(CoreEvent::ChatDelta {
        thread: ThreadId::from(THREAD),
        text: "Because".into(),
    });
    assert_eq!(s.ask.live[THREAD].text, "Because");
    s.apply_event(CoreEvent::ChatDone {
        thread: ThreadId::from(THREAD),
        answer: answer("Because"),
    });
    assert!(s.ask.live.is_empty());
}

#[test]
fn u1_3_library_ask_opens_the_newest_chat_and_cites_across_classes() {
    let (mut s, fake) = crate::scenes::seeded_parts(Appearance::Light, |a| {
        chats(a, true);
        a.start_study_job.returns(Ok("job-1".into()));
    });
    s.navigate(Route::Ask(AskParams::default()));
    let place = s.ask_place().unwrap();
    assert_eq!(place.course, LIBRARY_CHAT_SCOPE);
    assert_eq!(place.thread.as_deref(), Some(THREAD));
    assert!(!s.can_generate_artifact());

    // The answer cites one class's lecture, so its cards are made in that class.
    let line = s.ask_lines()[1].clone();
    assert!(s.can_study_answer(&line));
    s.study_answer(FullRunKind::Deck, &line);
    let sent = &fake.calls_to("start_study_job")[0].args;
    assert!(sent.contains("course: \"Biology 101\""), "{sent}");
    assert!(
        sent.contains("Biology 101/digests/cell-respiration.md"),
        "{sent}"
    );

    // With no model the status line says why no job starts.
    s.settings.as_mut().unwrap().model_id = None;
    s.study_answer(FullRunKind::Deck, &line);
    assert_eq!(fake.calls_to("start_study_job").len(), 1);
    assert_eq!(s.ask_status(), ("Select a model in Settings.".into(), true));

    s.open_ask_scope(COURSE);
    assert_eq!(s.ask_place().unwrap().course, COURSE);
    s.open_ask_scope(LIBRARY_CHAT_SCOPE);
    assert!(matches!(s.route, Route::Ask(_)));
}

#[test]
fn u1_7_a_prompt_is_sent_once_on_arrival() {
    let (mut s, fake) = empty_ask(|_| {});
    s.navigate(Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Ask(AskParams {
            mode: Some(ChatMode::Explain),
            prompt: Some("Osmosis?".into()),
            ..AskParams::default()
        }),
        tick: Vec::new(),
    });
    let sent = fake.calls_to("start_chat");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].args.contains("Osmosis?"), "{}", sent[0].args);
    assert!(
        sent[0].args.contains("mode: \"explain\""),
        "{}",
        sent[0].args
    );
    assert_eq!(s.ask_params().unwrap().prompt, None);
    s.ensure_ask_data();
    assert_eq!(fake.calls_to("start_chat").len(), 1);
}

#[test]
fn u2_22_chats_are_renamed_deleted_and_hidden() {
    let (mut s, fake) = full_ask(|a| {
        a.rename_chat_thread.returns(Ok(meta(THREAD)));
        a.delete_all_chat_threads.returns(Ok(()));
    });
    s.open_rename_chat(THREAD, "Old");
    assert!(s.modal_open());
    if let Some(AskDialog::Rename { title, .. }) = s.ask.dialog.as_mut() {
        **title = rune::TextEdit::new("  ");
    }
    s.save_rename_chat();
    assert!(fake.calls_to("rename_chat_thread").is_empty());
    if let Some(AskDialog::Rename { title, .. }) = s.ask.dialog.as_mut() {
        **title = rune::TextEdit::new(" ATP ");
    }
    s.save_rename_chat();
    let sent = &fake.calls_to("rename_chat_thread")[0].args;
    assert!(sent.contains("title: \"ATP\""), "{sent}");
    assert!(s.ask.dialog.is_none());

    // Deleting another chat leaves the open one; deleting the open one starts a new chat.
    let other = threads()[1].id.clone();
    s.ask.dialog = Some(AskDialog::Delete { thread: other });
    s.confirm_delete_chats();
    assert_eq!(open_thread(&s).as_deref(), Some(THREAD));
    s.ask.dialog = Some(AskDialog::Delete {
        thread: THREAD.into(),
    });
    s.confirm_delete_chats();
    assert_eq!(open_thread(&s), None);
    assert_eq!(fake.calls_to("delete_chat_thread").len(), 2);

    s.open_chat(THREAD);
    s.ask.dialog = Some(AskDialog::DeleteAll);
    s.confirm_delete_chats();
    assert_eq!(fake.calls_to("delete_all_chat_threads").len(), 1);
    assert_eq!(open_thread(&s), None);

    s.set_chats_open(false);
    assert!(!s.ui_state.state.threads_open);
}

#[test]
fn u2_22_answers_cite_make_study_jobs_and_drop_the_scope() {
    let (mut s, fake) = full_ask(|a| {
        a.start_study_job.returns(Ok("job-1".into()));
    });
    let (cited, bare) = (s.ask_lines()[1].clone(), s.ask_lines()[3].clone());
    assert!(s.can_study_answer(&cited));
    // No lecture cited and none ticked.
    assert!(!s.can_study_answer(&bare));
    let ticked = format!("{COURSE}/digests/enzyme-kinetics.md");
    s.set_ticked(ROOT, COURSE, vec![ticked.clone()]);
    assert!(s.can_study_answer(&bare));
    s.study_answer(FullRunKind::Quiz, &bare);
    let sent = &fake.calls_to("start_study_job")[0].args;
    assert!(sent.contains("skill: \"quiz\""), "{sent}");
    assert!(sent.contains(&ticked), "{sent}");
    assert!(sent.contains("from_text: Some"), "{sent}");

    s.generate_artifact();
    let sent = &fake.calls_to("start_study_job")[1].args;
    assert!(sent.contains("skill: \"flashcards\""), "{sent}");
    assert!(sent.contains("from_text: None"), "{sent}");

    s.set_ask_draft("Why?");
    s.submit_ask();
    let sent = &fake.calls_to("start_chat")[0].args;
    assert!(sent.contains(&ticked), "{sent}");

    s.open_course_notes(ROOT, COURSE, Some("Metabolism"));
    assert!(matches!(
        s.route,
        Route::Class {
            tab: ClassTab::Overview,
            ..
        }
    ));
}

#[test]
fn u2_22_a_notes_citation_scrolls_to_its_heading_or_to_the_notes() {
    let (mut s, _fake) = full_ask(|a| {
        a.read_markdown
            .returns(Ok("# Biology 101\n\n## Metabolism\n\nText.\n".into()));
    });
    for (heading, key) in [
        (Some("Metabolism"), "heading:metabolism"),
        // The title is not drawn in the notes.
        (Some("Biology 101"), "overview-course-notes"),
        (None, "overview-course-notes"),
    ] {
        s.open_course_notes(ROOT, COURSE, heading);
        assert_eq!(s.take_note_key().as_deref(), Some(key));
        assert_eq!(s.take_note_key(), None);
    }
}

#[test]
fn u2_22_the_focus_passage_goes_with_one_question() {
    let (mut s, fake) = full_ask(|_| {});
    let focus = ChatFocus {
        digest: format!("{COURSE}/digests/cell-respiration.md"),
        heading: Some("Glycolysis".into()),
        text: "Two molecules of pyruvate.".into(),
    };
    let to = |focus: &ChatFocus| Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Ask(AskParams {
            focus: Some(focus.clone()),
            ..AskParams::default()
        }),
        tick: Vec::new(),
    };
    s.navigate(to(&focus));
    // A passage is a new question: it opens no old chat.
    assert_eq!(open_thread(&s), None);
    s.set_ask_draft("Why?");
    s.submit_ask();
    assert!(fake.calls_to("start_chat")[0].args.contains("pyruvate"));
    assert_eq!(s.ask_params().unwrap().focus, None);

    s.navigate(to(&focus));
    s.drop_ask_focus();
    assert_eq!(s.ask_params().unwrap().focus, None);
}

#[test]
fn u2_22_drafts_stay_with_their_chat() {
    let (mut s, _fake) = full_ask(|_| {});
    s.set_ask_draft("half a thought");
    s.new_chat();
    assert_eq!(s.ask_draft().text, "");
    s.set_ask_draft("another");
    s.navigate(Route::Today);
    s.navigate(class_ask());
    assert_eq!(s.ask_draft().text, "half a thought");
    s.new_chat();
    assert_eq!(s.ask_draft().text, "another");
}

#[test]
fn u2_22_dictation_writes_into_the_draft_and_cancels() {
    let (mut s, fake) = full_ask(|_| {});
    let say = |s: &mut State, event| s.apply_event(CoreEvent::Dictation(event));
    s.set_ask_draft("Explain");
    let end = "Explain".len();
    s.ask_draft_mut().set_caret(end);
    s.press_mic();
    say(&mut s, DictationEvent::Listening);
    assert!(matches!(s.ask.dictation, Dictation::Listening(..)));
    for text in ["the", "the Krebs"] {
        say(&mut s, DictationEvent::Partial { text: text.into() });
    }
    assert_eq!(s.ask_draft().text, "Explain the Krebs");
    assert!(!s.can_submit_ask());
    s.press_mic();
    assert_eq!(fake.calls_to("stop_dictation").len(), 1);
    say(
        &mut s,
        DictationEvent::Final {
            text: "the Krebs cycle".into(),
        },
    );
    assert_eq!(s.ask_draft().text, "Explain the Krebs cycle");
    assert_eq!(s.ask.dictation, Dictation::Idle);

    // Esc puts the words back as they were, and late words are dropped.
    s.press_mic();
    say(&mut s, DictationEvent::Listening);
    say(&mut s, DictationEvent::Partial { text: "no".into() });
    assert!(s.escape_ask_layers());
    say(&mut s, DictationEvent::Final { text: "no".into() });
    assert_eq!(s.ask_draft().text, "Explain the Krebs cycle");
    assert_eq!(fake.calls_to("cancel_dictation").len(), 1);

    s.press_mic();
    say(
        &mut s,
        DictationEvent::Error {
            code: "microphone_denied".into(),
            message: "Arbor can't use the microphone.".into(),
        },
    );
    assert_eq!(s.ask.dictation, Dictation::Idle);
    let toast = s.toasts.iter().last().unwrap();
    assert_eq!(toast.message, "Arbor can't use the microphone.");
    assert!(toast.action.is_some());

    // Leaving the chat stops the microphone.
    s.press_mic();
    s.navigate(Route::Today);
    assert_eq!(fake.calls_to("cancel_dictation").len(), 2);
}

#[test]
fn u3_5_composer_keys_switch_mode_drive_the_slash_list_and_hold_enter() {
    let (mut s, fake) = empty_ask(|_| {});
    assert!(composer_key(&mut s, &key(Key::Tab, true)));
    assert_eq!(s.ask_mode(), ChatMode::Explain);
    assert!(composer_key(&mut s, &key(Key::Tab, true)));
    assert_eq!(s.ask_mode(), ChatMode::Ask);
    // With no list, the field keeps its own keys: Enter submits, Shift+Enter is a new line.
    for (k, shift) in [
        (Key::Enter, false),
        (Key::Enter, true),
        (Key::Up, false),
        (Key::Tab, false),
    ] {
        assert!(!composer_key(&mut s, &key(k, shift)));
    }

    s.set_ask_draft("/");
    assert!(composer_key(&mut s, &key(Key::Down, false)));
    assert_eq!(s.ask.slash_index, 1);
    assert!(composer_key(&mut s, &key(Key::Down, false)));
    assert!(composer_key(&mut s, &key(Key::Up, false)));
    assert!(composer_key(&mut s, &key(Key::Enter, false)));
    assert_eq!(s.ask_draft().text, "/explain ");
    s.set_ask_draft("/a");
    assert!(composer_key(&mut s, &key(Key::Tab, false)));
    assert_eq!(s.ask_draft().text, "/ask ");
    s.set_ask_draft("/");
    assert!(s.escape_ask_layers());
    assert!(s.ask_slash_options().is_empty());
    s.ask_draft_changed();
    assert_eq!(s.ask_slash_options().len(), 2);

    // A bare command only switches the mode.
    s.set_ask_draft("/explain");
    s.submit_ask();
    assert_eq!(s.ask_mode(), ChatMode::Explain);
    assert!(fake.calls_to("start_chat").is_empty());
    s.set_ask_draft("/ask Why?");
    s.submit_ask();
    let sent = &fake.calls_to("start_chat")[0].args;
    assert!(sent.contains("question: \"Why?\""), "{sent}");
    assert!(sent.contains("mode: \"ask\""), "{sent}");

    let (mut s, _fake) = empty_ask(|_| {});
    s.press_mic();
    assert!(composer_key(&mut s, &key(Key::Enter, false)));
}

/// A stand-in worker answers a real chat in a scratch library, and Core saves it.
#[test]
fn core_backend_scratch_library_answers_a_question() {
    const WORKER: &str = r#"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  chat)
    cat > /dev/null
    echo '{"type":"chat_retrieved","course":"Bio","mode":"ask","budget_chars":12000,"lecture_count":1,"chunks":[]}'
    echo '{"type":"chat_delta","delta":"Hello "}'
    echo '{"type":"chat_delta","delta":"world"}'
    echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Hello world","citations":[]}'
    ;;
esac
"#;
    let (setup, root) = crate::core_support::Setup::new().with_library("p9_ask", true);
    crate::core_support::make_repository(&root, Some("member@example.com"));
    crate::api_support::put(&root, "Bio/digests/a.md", "# A\n\nText.\n");
    let sink = AppEventSink::new();
    let run = setup.with_worker(WORKER).with_sink(sink.clone()).start();
    let core = Arc::clone(&run.core);
    crate::core_support::edit(&core, |s| s.model_id = Some("m".into())).unwrap();
    let backend: Arc<dyn Backend> = Arc::new(CoreBackend::new(Arc::clone(&core)));
    let mut s = State::with_backend(
        backend,
        Some(core),
        sink,
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    let settle = |s: &mut State, done: &dyn Fn(&State) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done(s) {
            assert!(Instant::now() < deadline, "{:?}", s.ask_status());
            s.drain_landings();
            for event in s.event_sink.drain() {
                s.apply_event(event);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    settle(&mut s, &|s| s.settings.is_some());
    let root = crate::api_support::text(&root);
    s.open_class_ask(&root, "Bio");
    s.set_ask_draft("What is it?");
    s.submit_ask();
    settle(&mut s, &|s| {
        s.ask_status().0 == "Done" && s.ask_lines().len() == 2
    });
    let place = s.ask_place().unwrap();
    settle(&mut s, &|s| {
        s.chat_threads(&place)
            .is_some_and(|t| t.first().is_some_and(|t| t.title == "What is it?"))
    });
    assert_eq!(s.ask_lines()[1].content.as_deref(), Some("Hello world"));
}
