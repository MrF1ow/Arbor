//! Scenes for P8 Cards and Quiz screens (light and dark):
//! `flashcards`, `flashcards-dark`, `flashcards-flipped`, `flashcards-flipped-dark`,
//! `quiz`, `quiz-dark`, `quiz-answered`, `quiz-answered-dark`, `no-deck`, `no-deck-dark`.

use arbor_core::api::digests::{DigestInfo, StudyFile};
use arbor_core::api::providers::UsageLimits;
use arbor_core::api::study::{DueCards, StudyProgress};
use arbor_core::settings::Appearance;
use serde_json::json;

use crate::backend::Answers;
use crate::cache::{QueryKey, QueryValue};
use crate::route::{ClassTab, Route};
use crate::scenes::seeded_with;
use crate::state::State;

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";

fn seed_cache(state: &mut State, key: QueryKey, value: QueryValue) {
    state.cache.invalidate(&key);
    if let Some(tok) = state.cache.ensure(&key) {
        state.cache.land(&key, tok, Ok(value));
    }
}

fn demo_digests() -> Vec<DigestInfo> {
    vec![
        DigestInfo {
            path: format!("{COURSE}/digests/cell-respiration.md"),
            title: "Cell respiration".into(),
            date: "2026-10-08".into(),
            unit: Some("Unit 1 · Metabolism".into()),
            source_path: Some(format!("{COURSE}/cell-respiration.pdf")),
        },
        DigestInfo {
            path: format!("{COURSE}/digests/enzyme-kinetics.md"),
            title: "Enzyme kinetics".into(),
            date: "2026-10-15".into(),
            unit: Some("Unit 1 · Metabolism".into()),
            source_path: Some(format!("{COURSE}/enzyme-kinetics.pdf")),
        },
    ]
}

fn demo_flashcards_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "generated_at": "2026-10-16T09:00:00Z",
        "model": "gpt-5.4",
        "cards": [
            {
                "id": "fc_1",
                "front": "What is the net ATP yield per glucose molecule from glycolysis?",
                "back": "2 net ATP (4 produced, 2 consumed in the investment phase), plus 2 NADH and 2 pyruvate.",
                "tags": ["metabolism", "glycolysis"],
                "source": {
                    "digest": "digests/cell-respiration.md",
                    "heading": "Glycolysis"
                }
            },
            {
                "id": "fc_2",
                "front": "How does a competitive inhibitor affect apparent Km and Vmax?",
                "back": "Apparent Km increases while Vmax stays unchanged because excess substrate outcompetes the inhibitor.",
                "tags": ["enzymes", "kinetics"],
                "source": {
                    "digest": "digests/enzyme-kinetics.md",
                    "heading": "Inhibition"
                }
            }
        ]
    }))
    .expect("demo flashcards")
}

fn demo_quiz_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "generated_at": "2026-10-16T09:00:00Z",
        "model": "gpt-5.4",
        "questions": [
            {
                "id": "q_1",
                "prompt": "Which complex of the electron transport chain does NOT pump protons across the inner mitochondrial membrane?",
                "choices": [
                    "Complex I (NADH dehydrogenase)",
                    "Complex II (Succinate dehydrogenase)",
                    "Complex III (Cytochrome bc1)",
                    "Complex IV (Cytochrome c oxidase)"
                ],
                "answer_index": 1,
                "explanation": "Complex II transfers electrons from FADH2 to ubiquinone without translocating protons across the inner membrane.",
                "tags": ["etc"],
                "source": {
                    "digest": "digests/cell-respiration.md",
                    "heading": "Oxidative Phosphorylation"
                }
            },
            {
                "id": "q_2",
                "prompt": "In Michaelis-Menten kinetics, what is the substrate concentration when v = Vmax / 2?",
                "choices": ["Km", "2 · Km", "Vmax", "kcat"],
                "answer_index": 0,
                "explanation": "By definition, Km is the substrate concentration at which reaction velocity reaches half of Vmax.",
                "tags": ["kinetics"],
                "source": {
                    "digest": "digests/enzyme-kinetics.md",
                    "heading": "Michaelis-Menten"
                }
            }
        ]
    }))
    .expect("demo quiz")
}

fn demo_citations_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "failures": []
    }))
    .expect("demo citations")
}

fn study_base(state: &mut State, appearance: Appearance, with_deck: bool, with_quiz: bool) {
    let digests = demo_digests();
    let usage: UsageLimits = serde_json::from_value(json!({
        "checked_at": "2026-11-06T17:00:00Z",
        "windows": [{"id": "w", "kind": "weekly", "label": "Weekly", "used_percent": 32.0}]
    }))
    .expect("usage");

    *state = seeded_with(appearance, move |a: &mut Answers| {
        a.list_digests.returns(Ok(digests));
        a.read_provider_usage.returns(Ok(usage));
        a.study_artifact_stale.returns(Ok(false));
        a.study_progress.returns(Ok(StudyProgress::Due(DueCards {
            due_ids: vec!["fc_1".into(), "fc_2".into()],
            count: 2,
            deck_count: 2,
        })));
    });
    state.system_dark = appearance == Appearance::Dark;

    seed_cache(
        state,
        QueryKey::Digests {
            root: ROOT.into(),
            course: COURSE.into(),
        },
        QueryValue::Digests(demo_digests()),
    );
    seed_cache(
        state,
        QueryKey::StudyArtifactStale {
            root: ROOT.into(),
            course: COURSE.into(),
            skill: "flashcards".into(),
        },
        QueryValue::StudyArtifactStale(false),
    );
    seed_cache(
        state,
        QueryKey::StudyArtifactStale {
            root: ROOT.into(),
            course: COURSE.into(),
            skill: "quiz".into(),
        },
        QueryValue::StudyArtifactStale(false),
    );
    seed_cache(
        state,
        QueryKey::StudyJson {
            root: ROOT.into(),
            course: COURSE.into(),
            file: "citations.json".into(),
        },
        QueryValue::StudyJson(demo_citations_file()),
    );
    if with_deck {
        seed_cache(
            state,
            QueryKey::StudyJson {
                root: ROOT.into(),
                course: COURSE.into(),
                file: "flashcards.json".into(),
            },
            QueryValue::StudyJson(demo_flashcards_file()),
        );
        seed_cache(
            state,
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
    }
    if with_quiz {
        seed_cache(
            state,
            QueryKey::StudyJson {
                root: ROOT.into(),
                course: COURSE.into(),
                file: "quiz.json".into(),
            },
            QueryValue::StudyJson(demo_quiz_file()),
        );
    }
}

fn cards_scene(state: &mut State, appearance: Appearance, flipped: bool) {
    study_base(state, appearance, true, false);
    state.route = Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Cards {
            card: None,
            new_deck: false,
        },
        tick: Vec::new(),
    };
    state.reconcile_cards_session(ROOT, COURSE, None);
    if flipped {
        state.cards_flip();
    }
}

fn quiz_scene(state: &mut State, appearance: Appearance, answered: bool) {
    study_base(state, appearance, false, true);
    state.route = Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Quiz { question: None },
        tick: Vec::new(),
    };
    state.reconcile_quiz_session(ROOT, COURSE, None);
    if answered {
        state.quiz_select(1);
        state.quiz_submit();
    }
}

fn no_deck_scene(state: &mut State, appearance: Appearance) {
    study_base(state, appearance, false, false);
    state.route = Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Cards {
            card: None,
            new_deck: false,
        },
        tick: Vec::new(),
    };
}

pub fn flashcards(state: &mut State) {
    cards_scene(state, Appearance::Light, false);
}

pub fn flashcards_dark(state: &mut State) {
    cards_scene(state, Appearance::Dark, false);
}

pub fn flashcards_flipped(state: &mut State) {
    cards_scene(state, Appearance::Light, true);
}

pub fn flashcards_flipped_dark(state: &mut State) {
    cards_scene(state, Appearance::Dark, true);
}

pub fn quiz(state: &mut State) {
    quiz_scene(state, Appearance::Light, false);
}

pub fn quiz_dark(state: &mut State) {
    quiz_scene(state, Appearance::Dark, false);
}

pub fn quiz_answered(state: &mut State) {
    quiz_scene(state, Appearance::Light, true);
}

pub fn quiz_answered_dark(state: &mut State) {
    quiz_scene(state, Appearance::Dark, true);
}

pub fn no_deck(state: &mut State) {
    no_deck_scene(state, Appearance::Light);
}

pub fn no_deck_dark(state: &mut State) {
    no_deck_scene(state, Appearance::Dark);
}
