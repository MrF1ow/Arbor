//! P8 tests for Cards (U2.19), Quiz (U2.20), Cards keys (U3.2), Quiz keys (U3.3),
//! Grade queue UI integration (U5.7), and Export to Anki (D15).

use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::api::digests::StudyFile;
use arbor_core::api::export::AnkiExport;
use arbor_core::api::study::{DueCards, StudyProgress};
use arbor_core::events::CoreEvent;
use arbor_core::settings::Appearance;
use arbor_core::ApiError;
use chrono::{Duration as ChronoDuration, Utc};
use rune::{Key, KeyEvent, Mods};
use serde_json::json;

use crate::backend::{Answers, Backend, CoreBackend, FakeBackend};
use crate::cache::{QueryKey, QueryValue};
use crate::keymap::{resolve_cards_key, resolve_quiz_key, CardsKey, QuizKey, ShortcutContext};
use crate::route::{ClassTab, Route};
use crate::runtime::{AppEventSink, UiMainThread};
use crate::state::State;
use crate::state_study::RestartTarget;
use crate::study::{DeckMode, FlashcardGrade};
use crate::ui_state::{UiState, UiStateStore};

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";

fn seed_cache(state: &mut State, key: QueryKey, value: QueryValue) {
    state.cache.invalidate(&key);
    if let Some(tok) = state.cache.ensure(&key) {
        state.cache.land(&key, tok, Ok(value));
    }
}

fn drain(state: &mut State) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let had_landings = state.drain_landings();
        let events = state.event_sink.drain();
        let had_events = !events.is_empty();
        for ev in events {
            state.apply_event(ev);
        }
        if !had_landings && !had_events {
            std::thread::sleep(Duration::from_millis(10));
            if !state.drain_landings() && state.event_sink.drain().is_empty() {
                break;
            }
        }
    }
}

fn seeded(more: impl FnOnce(&mut Answers)) -> (State, Arc<FakeBackend>) {
    crate::scenes::seeded_parts(Appearance::Light, |a| {
        a.study_artifact_stale.returns(Ok(false));
        more(a);
    })
}

fn sample_deck_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "generated_at": "2026-10-16T09:00:00Z",
        "cards": [
            {
                "id": "fc_1",
                "front": "Front 1",
                "back": "Back 1",
                "tags": ["bio"],
                "source": {"digest": "digests/lec1.md", "heading": "H1"}
            },
            {
                "id": "fc_2",
                "front": "Front 2",
                "back": "Back 2",
                "tags": [],
                "source": {"digest": "digests/lec2.md", "heading": "H2"}
            }
        ]
    }))
    .unwrap()
}

fn sample_quiz_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "generated_at": "2026-10-16T09:00:00Z",
        "questions": [
            {
                "id": "q_1",
                "prompt": "Prompt 1",
                "choices": ["A", "B", "C", "D"],
                "answer_index": 2,
                "explanation": "C is right.",
                "source": {"digest": "digests/lec1.md", "heading": "H1"}
            },
            {
                "id": "q_2",
                "prompt": "Prompt 2",
                "choices": ["W", "X", "Y", "Z"],
                "answer_index": 0,
                "explanation": "W is right.",
                "source": {"digest": "digests/lec2.md", "heading": "H2"}
            }
        ]
    }))
    .unwrap()
}

#[test]
fn u2_19_cards_flip_grade_modes_sessions_restart_and_anki_export() {
    let (mut s, fake) = seeded(|a| {
        a.study_progress.returns(Ok(StudyProgress::Due(DueCards {
            due_ids: vec!["fc_1".into(), "fc_2".into()],
            count: 2,
            deck_count: 2,
        })));
        a.anki.returns(Ok(AnkiExport {
            path: "/demo/Export/anki-export.tsv".into(),
            count: 2,
        }));
    });

    seed_cache(
        &mut s,
        QueryKey::Digests {
            root: ROOT.into(),
            course: COURSE.into(),
        },
        QueryValue::Digests(vec![
            arbor_core::api::digests::DigestInfo {
                path: format!("{COURSE}/digests/lec1.md"),
                title: "Lecture 1".into(),
                date: "2026-10-08".into(),
                unit: None,
                source_path: None,
            },
            arbor_core::api::digests::DigestInfo {
                path: format!("{COURSE}/digests/lec2.md"),
                title: "Lecture 2".into(),
                date: "2026-10-09".into(),
                unit: None,
                source_path: None,
            },
        ]),
    );
    seed_cache(
        &mut s,
        QueryKey::StudyJson {
            root: ROOT.into(),
            course: COURSE.into(),
            file: "flashcards.json".into(),
        },
        QueryValue::StudyJson(sample_deck_file()),
    );
    seed_cache(
        &mut s,
        QueryKey::StudyProgress {
            root: ROOT.into(),
            course: COURSE.into(),
            action: "due".into(),
            digest: None,
            heading: None,
        },
        QueryValue::StudyProgress(StudyProgress::Due(DueCards {
            due_ids: vec!["fc_1".into(), "fc_2".into()],
            count: 2,
            deck_count: 2,
        })),
    );
    s.navigate(Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Cards {
            card: None,
            new_deck: false,
        },
        tick: Vec::new(),
    });
    drain(&mut s);

    // Flush grades ran on entering Cards (U5.7).
    assert!(!fake.calls_to("flush_grades").is_empty());

    // Flip, grade Mastered -> drops fc_1 from Due, leaves fc_2.
    assert!(s.cards_flip());
    assert!(s.cards_grade(FlashcardGrade::Mastered));
    drain(&mut s);
    let active = s.study.cards_active.as_ref().unwrap();
    assert_eq!(active.mode, DeckMode::Due);
    assert_eq!(active.review.cards.len(), 1);
    assert_eq!(active.review.current().unwrap().id, "fc_2");
    assert_eq!(active.due_ids, vec!["fc_2".to_string()]);

    // Switch to Full deck -> both cards present.
    s.cards_switch_mode(DeckMode::Full);
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.cards.len(), 2);

    // Restart confirmation dialog opens, sets modal_open, and resets place on confirm.
    s.cards_next();
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.index, 1);
    s.open_restart_confirm(RestartTarget::Cards {
        root: ROOT.into(),
        course: COURSE.into(),
    });
    assert!(s.modal_open());
    s.confirm_restart();
    assert!(!s.modal_open());
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.index, 0);

    // Restart in Due mode does not resurrect already-graded fc_1.
    s.cards_switch_mode(DeckMode::Due);
    s.open_restart_confirm(RestartTarget::Cards {
        root: ROOT.into(),
        course: COURSE.into(),
    });
    s.confirm_restart();
    assert_eq!(
        s.study.cards_active.as_ref().unwrap().due_ids,
        vec!["fc_2".to_string()]
    );

    // Scoping to lec1 has 0 due cards (fc_1 was mastered), and 1 card in Full deck;
    // scoping to lec2 keeps fc_2 in Due mode and separates session from whole class.
    s.set_ticked(ROOT, COURSE, vec!["digests/lec1.md".into()]);
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.cards.len(), 0);
    s.cards_switch_mode(DeckMode::Full);
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.cards.len(), 1);
    assert_eq!(
        s.study
            .cards_active
            .as_ref()
            .unwrap()
            .review
            .current()
            .unwrap()
            .id,
        "fc_1"
    );
    s.set_ticked(ROOT, COURSE, vec!["digests/lec2.md".into()]);
    assert_eq!(s.study.cards_active.as_ref().unwrap().review.cards.len(), 1);
    assert_eq!(
        s.study
            .cards_active
            .as_ref()
            .unwrap()
            .review
            .current()
            .unwrap()
            .id,
        "fc_2"
    );

    // Citation parser reads the worker schema's `path` field.
    let cit_file: StudyFile = serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "failures": [{
            "path": "study/flashcards.json",
            "id": "fc_2",
            "reason": "Heading not found"
        }]
    }))
    .unwrap();
    let parsed_cit = crate::study::parse_citation_failures(&cit_file, "study/flashcards.json");
    assert_eq!(
        parsed_cit.get("fc_2").map(String::as_str),
        Some("Heading not found")
    );

    // Opening a class with no deck clears cards_active so shortcuts cannot grade the previous class.
    s.reconcile_cards_session(ROOT, "empty-class", None);
    assert!(s.study.cards_active.is_none());

    // Export to Anki toasts count and path (D15).
    s.export_anki_to_dir(ROOT, COURSE, "/demo/Export");
    drain(&mut s);
    assert!(s
        .toasts
        .iter()
        .any(|t| t.message == "Exported 2 cards to /demo/Export/anki-export.tsv"));
}

#[test]
fn u2_20_quiz_select_submit_score_navigation_and_restart() {
    let (mut s, fake) = seeded(|a| {
        a.study_progress
            .returns(Err(ApiError::io("queued in fake")));
    });

    seed_cache(
        &mut s,
        QueryKey::StudyJson {
            root: ROOT.into(),
            course: COURSE.into(),
            file: "quiz.json".into(),
        },
        QueryValue::StudyJson(sample_quiz_file()),
    );
    s.navigate(Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Quiz { question: None },
        tick: Vec::new(),
    });
    drain(&mut s);

    assert!(!fake.calls_to("flush_grades").is_empty());

    // Select correct choice (index 2), submit, score becomes 1 / 1.
    assert!(s.quiz_select(2));
    assert!(s.quiz_submit());
    drain(&mut s);
    let active = s.study.quiz_active.as_ref().unwrap();
    assert!(active.review.submitted);
    assert_eq!(active.review.answered_score(), (1, 1));
    // Cannot change selection after submit.
    assert!(!s.quiz_select(0));

    // Next moves to q_2 (unsubmitted), Previous returns to q_1 (submitted).
    assert!(s.quiz_next());
    assert_eq!(s.study.quiz_active.as_ref().unwrap().review.index, 1);
    assert!(!s.study.quiz_active.as_ref().unwrap().review.submitted);
    assert!(s.quiz_previous());
    assert!(s.study.quiz_active.as_ref().unwrap().review.submitted);

    // Restart resets quiz back to question 0 with cleared answers.
    s.open_restart_confirm(RestartTarget::Quiz {
        root: ROOT.into(),
        course: COURSE.into(),
    });
    s.confirm_restart();
    let active = s.study.quiz_active.as_ref().unwrap();
    assert_eq!(active.review.index, 0);
    assert!(!active.review.submitted);
    assert_eq!(active.review.answered_score(), (0, 0));
}

#[test]
fn u3_2_cards_keys_flip_navigate_grade_and_respect_guards() {
    let ctx = ShortcutContext {
        modal_open: false,
        typing: false,
        in_class: true,
    };
    let ev = |k: Key| KeyEvent {
        key: k,
        mods: Mods::default(),
    };

    assert_eq!(
        resolve_cards_key(&ev(Key::Text(" ".into())), ctx, false),
        Some(CardsKey::Flip)
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Left), ctx, false),
        Some(CardsKey::Previous)
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Right), ctx, false),
        Some(CardsKey::Next)
    );
    // 1/2/3 only work when flipped.
    assert_eq!(
        resolve_cards_key(&ev(Key::Text("1".into())), ctx, false),
        None
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Text("1".into())), ctx, true),
        Some(CardsKey::Grade(FlashcardGrade::Again))
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Text("2".into())), ctx, true),
        Some(CardsKey::Grade(FlashcardGrade::Wrong))
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Text("3".into())), ctx, true),
        Some(CardsKey::Grade(FlashcardGrade::Mastered))
    );

    // Modal or typing suppresses all Cards keys.
    let modal = ShortcutContext {
        modal_open: true,
        ..ctx
    };
    let typing = ShortcutContext {
        typing: true,
        ..ctx
    };
    assert_eq!(
        resolve_cards_key(&ev(Key::Text(" ".into())), modal, true),
        None
    );
    assert_eq!(
        resolve_cards_key(&ev(Key::Text("1".into())), typing, true),
        None
    );
}

#[test]
fn u3_3_quiz_keys_select_submit_advance_navigate_and_respect_guards() {
    let ctx = ShortcutContext {
        modal_open: false,
        typing: false,
        in_class: true,
    };
    let ev = |k: Key| KeyEvent {
        key: k,
        mods: Mods::default(),
    };

    // 1-4 select choices before submit, ignored after submit.
    for (idx, digit) in ["1", "2", "3", "4"].iter().enumerate() {
        assert_eq!(
            resolve_quiz_key(&ev(Key::Text((*digit).into())), ctx, false),
            Some(QuizKey::Select(idx))
        );
        assert_eq!(
            resolve_quiz_key(&ev(Key::Text((*digit).into())), ctx, true),
            None
        );
    }
    assert_eq!(
        resolve_quiz_key(&ev(Key::Enter), ctx, false),
        Some(QuizKey::Enter)
    );
    assert_eq!(
        resolve_quiz_key(&ev(Key::Enter), ctx, true),
        Some(QuizKey::Enter)
    );
    assert_eq!(
        resolve_quiz_key(&ev(Key::Left), ctx, false),
        Some(QuizKey::Previous)
    );
    assert_eq!(
        resolve_quiz_key(&ev(Key::Right), ctx, false),
        Some(QuizKey::Next)
    );

    let modal = ShortcutContext {
        modal_open: true,
        ..ctx
    };
    let typing = ShortcutContext {
        typing: true,
        ..ctx
    };
    assert_eq!(resolve_quiz_key(&ev(Key::Enter), modal, false), None);
    assert_eq!(
        resolve_quiz_key(&ev(Key::Text("1".into())), typing, false),
        None
    );
}

#[test]
fn u5_7_grade_queue_unsaved_badge_retry_drop_toast_and_today_refresh() {
    let (mut s, fake) = seeded(|_| {});

    // Recent failure (< 5 s) does not show the unsaved badge yet.
    s.apply_event(CoreEvent::GradesChanged {
        root: ROOT.into(),
        course: COURSE.into(),
        unsaved: 2,
        oldest_failed_at: Some(Utc::now()),
    });
    assert_eq!(s.unsaved_badge_count(ROOT, COURSE), 0);

    // Failure >= 5 s old surfaces "2 unsaved · Retry".
    s.apply_event(CoreEvent::GradesChanged {
        root: ROOT.into(),
        course: COURSE.into(),
        unsaved: 2,
        oldest_failed_at: Some(Utc::now() - ChronoDuration::seconds(6)),
    });
    assert_eq!(s.unsaved_badge_count(ROOT, COURSE), 2);

    // Clicking Retry flushes grades.
    s.retry_unsaved_grades();
    drain(&mut s);
    assert!(!fake.calls_to("flush_grades").is_empty());

    // Draining clears the badge.
    s.apply_event(CoreEvent::GradesChanged {
        root: ROOT.into(),
        course: COURSE.into(),
        unsaved: 0,
        oldest_failed_at: None,
    });
    assert_eq!(s.unsaved_badge_count(ROOT, COURSE), 0);

    // Dropped grade produces a warning toast + log entry.
    s.apply_event(CoreEvent::GradeDropped {
        message: "Dropped grade for fc_1 after 5 failures".into(),
    });
    assert!(s
        .toasts
        .iter()
        .any(|t| t.message.contains("Dropped grade for fc_1")));

    // Grading schedules the 2 s debounced Today refresh for that library.
    s.clock = 10.0;
    s.schedule_today_refresh_after_grade(ROOT);
    assert_eq!(s.study.today_refresh_due.get(ROOT), Some(&12.0));
}

#[test]
fn core_backend_scratch_library_exports_anki_from_cards() {
    let run = crate::core_support::Setup::new().start();
    let root = crate::api_support::library(&run, "p8_cards");
    let out = crate::api_support::outside(&run);
    let root_str = crate::api_support::text(&root);
    let out_str = crate::api_support::text(&out);

    let core = Arc::clone(&run.core);
    let backend: Arc<dyn Backend> = Arc::new(CoreBackend::new(Arc::clone(&core)));
    let mut s = State::with_backend(
        backend,
        Some(core),
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );

    s.export_anki_to_dir(&root_str, "Bio", &out_str);
    drain(&mut s);

    let expected_path = out.join("anki-export.tsv");
    assert!(expected_path.is_file());
    assert_eq!(std::fs::read_to_string(&expected_path).unwrap(), "Q\tA\tx");
    assert!(s
        .toasts
        .iter()
        .any(|t| { t.message == format!("Exported 1 cards to {}", expected_path.display()) }));
}
