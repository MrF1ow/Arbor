//! Headless scenes for `--list-scenes`, `--snap <out> --scene <name>`, and `PARITY.md` proofs.
//!
//! Every scene replaces `state` with a deterministic `FakeBackend`-backed `State` so snapshots
//! never touch the user's real libraries, settings, or Keychain.

use std::collections::BTreeMap;
use std::sync::Arc;

use arbor_core::api::courses::{CourseMeta, CourseMetas};
use arbor_core::api::digests::{DigestInfo, ReadingEntry, StudyFile};
use arbor_core::api::library::LibraryShow;
use arbor_core::api::study::{
    Accuracy, DigestRow, DigestStats, NextExam, PlanProgress, QuizAccuracy, StudyProgress,
    StudyToday, TodayCourse, WeakTopic,
};
use arbor_core::search::SearchHit;
use arbor_core::settings::{Appearance, KnowledgeKind, KnowledgeRootEntry, Settings};
use arbor_core::ApiError;

use crate::backend::{Answers, Backend, FakeBackend};
use crate::route::{ClassTab, Route};
use crate::runtime::{AppEventSink, UiMainThread};
use crate::scenes_ask as ask_scenes;
use crate::scenes_class_jobs as class_jobs;
use crate::scenes_map as map_scenes;
use crate::scenes_study as study_scenes;
use crate::state::{LiveJob, State, ToastAction, ToastVariant};
use crate::ui_state::{UiState, UiStateStore};

pub type SceneEntry = (&'static str, fn(&mut State));

pub const SCENES: &[SceneEntry] = &[
    ("shell", scene_shell_light),
    ("shell-dark", scene_shell_dark),
    ("shell-narrow", scene_shell_narrow),
    ("shell-narrow-dark", scene_shell_narrow_dark),
    ("shell-log-open", scene_shell_log_open),
    ("shell-status-menu", scene_shell_status_menu),
    ("search-open", scene_search_open_light),
    ("search-open-dark", scene_search_open_dark),
    ("start-error", scene_start_error),
    ("today", scene_today_light),
    ("today-dark", scene_today_dark),
    ("today-library-menu", scene_today_library_menu_light),
    ("today-library-menu-dark", scene_today_library_menu_dark),
    ("first-run", scene_first_run_light),
    ("first-run-dark", scene_first_run_dark),
    ("settings-error", scene_settings_error),
    ("class-read", scene_class_read_light),
    ("class-read-dark", scene_class_read_dark),
    ("class-overview", class_jobs::overview),
    ("class-overview-dark", class_jobs::overview_dark),
    ("class-selection", class_jobs::class_selection),
    ("class-narrow", class_jobs::class_narrow),
    ("rename-lecture", class_jobs::rename_lecture),
    ("jobs", class_jobs::jobs),
    ("jobs-dark", class_jobs::jobs_dark),
    ("update-review", class_jobs::update_review),
    ("update-review-replace", class_jobs::update_review_replace),
    ("same-name", class_jobs::same_name),
    ("same-name-replace", class_jobs::same_name_replace),
    ("build-full", class_jobs::build_full),
    ("sync-conflict", class_jobs::sync_conflict),
    ("sync-conflict-banner", class_jobs::sync_conflict_banner),
    ("flashcards", study_scenes::flashcards),
    ("flashcards-dark", study_scenes::flashcards_dark),
    ("flashcards-flipped", study_scenes::flashcards_flipped),
    (
        "flashcards-flipped-dark",
        study_scenes::flashcards_flipped_dark,
    ),
    ("quiz", study_scenes::quiz),
    ("quiz-dark", study_scenes::quiz_dark),
    ("quiz-answered", study_scenes::quiz_answered),
    ("quiz-answered-dark", study_scenes::quiz_answered_dark),
    ("no-deck", study_scenes::no_deck),
    ("no-deck-dark", study_scenes::no_deck_dark),
    ("ask", ask_scenes::ask),
    ("ask-dark", ask_scenes::ask_dark),
    ("ask-library", ask_scenes::ask_library),
    ("ask-library-dark", ask_scenes::ask_library_dark),
    ("ask-streaming", ask_scenes::ask_streaming),
    ("ask-streaming-dark", ask_scenes::ask_streaming_dark),
    ("ask-slash", ask_scenes::ask_slash),
    ("ask-dictation", ask_scenes::ask_dictation),
    ("ask-rename", ask_scenes::ask_rename),
    ("map", map_scenes::map),
    ("map-dark", map_scenes::map_dark),
    ("map-empty", map_scenes::map_empty),
    ("map-empty-dark", map_scenes::map_empty_dark),
    ("map-highlighted", map_scenes::map_highlighted),
];

fn demo_study_today() -> StudyToday {
    StudyToday {
        courses: vec![
            TodayCourse {
                course: "Biology 101".into(),
                digest_count: 6,
                due_ids: (0..8).map(|i| format!("bio-{i}")).collect(),
                deck_count: 24,
                mastered: 14,
                mastery: Some(14.0 / 24.0),
                exam_date: Some("2026-11-11".into()),
                days_to_exam: Some(4),
                plan: Some(PlanProgress { done: 5, total: 8 }),
                error: None,
            },
            TodayCourse {
                course: "Linear Algebra".into(),
                digest_count: 4,
                due_ids: (0..4).map(|i| format!("la-{i}")).collect(),
                deck_count: 16,
                mastered: 11,
                mastery: Some(11.0 / 16.0),
                exam_date: Some("2026-11-24".into()),
                days_to_exam: Some(17),
                plan: None,
                error: None,
            },
        ],
        weak_topics: vec![
            WeakTopic {
                course: "Biology 101".into(),
                label: Some("Oxidative Phosphorylation".into()),
                digest: Some("digests/cell-respiration.md".into()),
                heading: None,
                wrong_rate: 0.6,
                wrong: 3,
                correct: 2,
            },
            WeakTopic {
                course: "Linear Algebra".into(),
                label: Some("Spectral Decomposition".into()),
                digest: Some("digests/eigenvalues.md".into()),
                heading: None,
                wrong_rate: 0.4,
                wrong: 2,
                correct: 3,
            },
        ],
        quiz_accuracy: QuizAccuracy {
            this_week: Accuracy {
                correct: 18,
                total: 22,
            },
            last_week: Accuracy {
                correct: 14,
                total: 20,
            },
        },
        next_exam: Some(NextExam {
            course: "Biology 101".into(),
            exam_date: "2026-11-11".into(),
            days_to_exam: 4,
        }),
    }
}

fn demo_course_metas() -> CourseMetas {
    let mut metas = BTreeMap::new();
    metas.insert(
        "Biology 101".into(),
        CourseMeta {
            icon: Some("dna".into()),
            color: Some("olive".into()),
            exam_date: Some("2026-11-11".into()),
            units: None,
            extra: Default::default(),
        },
    );
    metas.insert(
        "Linear Algebra".into(),
        CourseMeta {
            icon: Some("calculator".into()),
            color: Some("sky".into()),
            exam_date: Some("2026-11-24".into()),
            units: None,
            extra: Default::default(),
        },
    );
    metas
}

fn seeded_state(appearance: Appearance) -> State {
    seeded_with(appearance, |_| {})
}

/// The seeded library, with `more` answers set over the usual ones.
pub(crate) fn seeded_with(appearance: Appearance, more: impl FnOnce(&mut Answers)) -> State {
    seeded_parts(appearance, more).0
}

pub(crate) fn seeded_parts(
    appearance: Appearance,
    more: impl FnOnce(&mut Answers),
) -> (State, Arc<FakeBackend>) {
    let fake = Arc::new(FakeBackend::new());
    let settings = Settings {
        appearance,
        knowledge_root: Some("/demo/Knowledge".into()),
        active_root: Some("/demo/Knowledge".into()),
        provider_id: "codex".into(),
        model_id: Some("gpt-5.4".into()),
        knowledge_roots: vec![KnowledgeRootEntry {
            path: "/demo/Knowledge".into(),
            kind: KnowledgeKind::Personal,
            name: "Personal Library".into(),
            worker_id: None,
            extra: Default::default(),
        }],
        ..Settings::default()
    };

    let mut reading = BTreeMap::new();
    reading.insert(
        "Biology 101/digests/cell-respiration.md".into(),
        ReadingEntry {
            fraction: 0.45,
            read: false,
            last_opened: "2026-11-06T20:15:00Z".into(),
        },
    );

    let bio_digests = vec![
        DigestInfo {
            path: "digests/cell-respiration.md".into(),
            title: "Cellular Respiration".into(),
            date: "2026-11-05".into(),
            unit: None,
            source_path: None,
        },
        DigestInfo {
            path: "digests/enzyme-kinetics.md".into(),
            title: "Enzyme Kinetics".into(),
            date: "2026-11-06".into(),
            unit: None,
            source_path: None,
        },
    ];

    fake.given(|a| {
        a.get_settings.returns(Ok(settings));
        a.list_courses
            .returns(Ok(vec!["Biology 101".into(), "Linear Algebra".into()]));
        a.study_today.returns(Ok(demo_study_today()));
        a.read_course_meta.returns(Ok(demo_course_metas()));
        a.library_show.returns(Ok(LibraryShow::Absent));
        a.read_reading_state.returns(Ok(reading));
        a.list_digests.answers(move |args| {
            if args.course == "Biology 101" {
                Ok(bio_digests.clone())
            } else {
                Ok(Vec::new())
            }
        });
        a.search_knowledge.returns(Ok(vec![
            SearchHit {
                course: "Biology 101".into(),
                path: "Biology 101/digests/cell-respiration.md".into(),
                kind: "digest".into(),
                title: "Cellular Respiration".into(),
                snippet: "ATP synthesis across the inner mitochondrial membrane".into(),
                page_range: Some("pp. 12–18".into()),
                source_path: None,
                item_id: None,
            },
            SearchHit {
                course: "Biology 101".into(),
                path: "Biology 101/study/cards.json#card-1".into(),
                kind: "card".into(),
                title: "Role of NADH in oxidative phosphorylation".into(),
                snippet: "Donates electrons to Complex I of the electron transport chain".into(),
                page_range: None,
                source_path: None,
                item_id: Some("card-1".into()),
            },
            SearchHit {
                course: "Linear Algebra".into(),
                path: "Linear Algebra/study/concepts.json#eigen".into(),
                kind: "concept".into(),
                title: "Eigenvalues & Eigenvectors".into(),
                snippet: "Vectors scaled by a linear transformation without changing direction"
                    .into(),
                page_range: None,
                source_path: None,
                item_id: Some("eigen".into()),
            },
        ]));
    });

    fake.given(more);

    let mut state = State::with_backend(
        Arc::clone(&fake) as Arc<dyn Backend>,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    state.today_date_override = Some("Thursday, Nov 7".into());
    (state, fake)
}

fn seeded_first_run(appearance: Appearance) -> State {
    let fake = Arc::new(FakeBackend::new());
    let settings = Settings {
        appearance,
        ..Settings::default()
    };
    fake.given(|a| {
        a.get_settings.returns(Ok(settings));
    });
    State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    )
}

fn seeded_today_library_menu(appearance: Appearance) -> State {
    let fake = Arc::new(FakeBackend::new());
    let shared_entry = KnowledgeRootEntry {
        path: "/demo/SharedBio".into(),
        kind: KnowledgeKind::Shared,
        name: "Bio Study Group".into(),
        worker_id: None,
        extra: Default::default(),
    };
    let settings = Settings {
        appearance,
        knowledge_root: Some("/demo/Knowledge".into()),
        active_root: Some("/demo/Knowledge".into()),
        provider_id: "codex".into(),
        model_id: Some("gpt-5.4".into()),
        knowledge_roots: vec![
            KnowledgeRootEntry {
                path: "/demo/Knowledge".into(),
                kind: KnowledgeKind::Personal,
                name: "Personal Library".into(),
                worker_id: None,
                extra: Default::default(),
            },
            shared_entry.clone(),
        ],
        ..Settings::default()
    };

    fake.given(|a| {
        a.get_settings.returns(Ok(settings));
        a.list_courses.answers(|args| {
            if args.root == "/demo/Knowledge" {
                Ok(vec!["Biology 101".into(), "Linear Algebra".into()])
            } else {
                Ok(vec!["Organic Chemistry".into()])
            }
        });
        a.study_today.answers(|args| {
            if args.root == "/demo/Knowledge" {
                Ok(demo_study_today())
            } else {
                Ok(StudyToday {
                    courses: vec![TodayCourse {
                        course: "Organic Chemistry".into(),
                        digest_count: 3,
                        due_ids: vec!["oc-1".into(), "oc-2".into()],
                        deck_count: 10,
                        mastered: 6,
                        mastery: Some(0.6),
                        exam_date: None,
                        days_to_exam: None,
                        plan: None,
                        error: None,
                    }],
                    weak_topics: Vec::new(),
                    quiz_accuracy: QuizAccuracy {
                        this_week: Accuracy {
                            correct: 0,
                            total: 0,
                        },
                        last_week: Accuracy {
                            correct: 0,
                            total: 0,
                        },
                    },
                    next_exam: None,
                })
            }
        });
        a.read_course_meta.returns(Ok(demo_course_metas()));
        a.library_show.returns(Ok(LibraryShow::Absent));
        a.read_reading_state.returns(Ok(BTreeMap::new()));
        a.list_digests.returns(Ok(Vec::new()));
    });

    let mut state = State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    state.today_date_override = Some("Thursday, Nov 7".into());
    state.remove_library_target = Some(shared_entry);
    state
}

fn scene_shell_light(state: &mut State) {
    *state = seeded_state(Appearance::Light);
}

fn scene_shell_dark(state: &mut State) {
    *state = seeded_state(Appearance::Dark);
    state.system_dark = true;
}

fn scene_shell_narrow(state: &mut State) {
    *state = seeded_state(Appearance::Light);
    state.window_size = (640.0, 720.0);
    state.mobile_sidebar_open = true;
}

fn scene_shell_narrow_dark(state: &mut State) {
    *state = seeded_state(Appearance::Dark);
    state.system_dark = true;
    state.window_size = (640.0, 720.0);
    state.mobile_sidebar_open = true;
}

fn scene_shell_log_open(state: &mut State) {
    *state = seeded_state(Appearance::Light);
    state.push_log("[info] Loaded Personal Library (2 classes)");
    state.push_log("[info] Indexed 4 digests in Biology 101");
    state.open_log();
    state.push_toast(
        ToastVariant::Error,
        "Last update failed: worker exited 1",
        Some(ToastAction::ViewLog),
    );
}

fn scene_shell_status_menu(state: &mut State) {
    *state = seeded_state(Appearance::Light);
    state.pending_file_count = 3;
    state.live_jobs.push(LiveJob {
        id: "job-demo-1".into(),
        root: "/demo/Knowledge".into(),
        course: Some("Biology 101".into()),
        kind: "update".into(),
        queued: false,
        step: Some("Indexing".into()),
        completed: Some(2),
        total: Some(3),
    });
    state.status_menu_open = true;
}

fn scene_search_open_light(state: &mut State) {
    *state = seeded_state(Appearance::Light);
    state.open_search();
    state.set_search_query("ATP");
    state.run_search_now();
}

fn scene_search_open_dark(state: &mut State) {
    *state = seeded_state(Appearance::Dark);
    state.system_dark = true;
    state.open_search();
    state.set_search_query("ATP");
    state.run_search_now();
}

fn scene_start_error(state: &mut State) {
    *state = State::with_start_error("Could not open settings database: permission denied");
}

fn scene_today_light(state: &mut State) {
    *state = seeded_state(Appearance::Light);
}

fn scene_today_dark(state: &mut State) {
    *state = seeded_state(Appearance::Dark);
    state.system_dark = true;
}

fn scene_today_library_menu_light(state: &mut State) {
    *state = seeded_today_library_menu(Appearance::Light);
}

fn scene_today_library_menu_dark(state: &mut State) {
    *state = seeded_today_library_menu(Appearance::Dark);
    state.system_dark = true;
}

fn scene_first_run_light(state: &mut State) {
    *state = seeded_first_run(Appearance::Light);
}

fn scene_first_run_dark(state: &mut State) {
    *state = seeded_first_run(Appearance::Dark);
    state.system_dark = true;
}

fn scene_settings_error(state: &mut State) {
    let fake = Arc::new(FakeBackend::new());
    fake.given(|a| {
        a.get_settings
            .returns(Err(ApiError::io("settings.json: invalid JSON at line 4")));
    });
    *state = State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
}

fn seeded_class_read(appearance: Appearance) -> State {
    let fake = Arc::new(FakeBackend::new());
    let root = "/demo/fall-2026".to_string();
    let course = "Biology 101".to_string();
    let digest_path = "Biology 101/digests/cell-respiration.md".to_string();

    let markdown = "\
# Cellular Respiration

<!-- arbor-pages:1-3 -->
## Glycolysis

Glycolysis breaks **glucose** into two molecules of pyruvate in the cytosol, yielding a net gain of 2 ATP and 2 NADH. See also [Metabolism Overview](digests/metabolism.md) or jump to [Electron Transport](#electron-transport-chain).
<!-- /arbor-pages:1-3 -->

<!-- arbor-pages:4-6 -->
## Electron Transport Chain

Electrons from NADH and FADH2 pass through complexes I–IV in the inner mitochondrial membrane, driving proton pumping and ATP synthase.
<!-- /arbor-pages:4-6 -->
";

    let mut extra = serde_json::Map::new();
    extra.insert(
        "nodes".into(),
        serde_json::json!([
            {
                "id": "glycolysis",
                "label": "Glycolysis",
                "kind": "concept",
                "sources": ["digests/cell-respiration.md"]
            },
            {
                "id": "atp-synthase",
                "label": "ATP Synthase",
                "kind": "figure",
                "sources": ["Biology 101/digests/cell-respiration.md"]
            }
        ]),
    );
    let concepts_file = StudyFile {
        schema_version: Some(1),
        course: Some(course.clone()),
        cards: None,
        questions: None,
        concepts: None,
        extra,
    };

    let mut digest_rows = BTreeMap::new();
    digest_rows.insert(
        "digests/cell-respiration.md".to_string(),
        DigestRow {
            cards: 12,
            due: 3,
            mastered: 8,
            mastery: Some(0.67),
            quiz_correct: 4,
            quiz_wrong: 1,
            card_correct: 10,
            card_wrong: 2,
        },
    );
    let stats = DigestStats {
        digests: digest_rows,
    };

    let settings = Settings {
        appearance,
        knowledge_roots: vec![KnowledgeRootEntry {
            path: root.clone(),
            name: "Fall 2026".into(),
            kind: KnowledgeKind::Personal,
            worker_id: None,
            extra: Default::default(),
        }],
        knowledge_root: Some(root.clone()),
        ..Default::default()
    };

    let digest_info = DigestInfo {
        title: "Cellular Respiration".into(),
        date: "2026-10-18".into(),
        path: digest_path.clone(),
        unit: Some("Unit 2".into()),
        source_path: Some("lectures/lecture-07.pdf".into()),
    };

    let md_owned = markdown.to_string();
    fake.given(move |a| {
        a.get_settings.returns(Ok(settings.clone()));
        a.list_courses
            .returns(Ok(vec!["Biology 101".into(), "Linear Algebra".into()]));
        a.list_digests.returns(Ok(vec![digest_info.clone()]));
        a.read_markdown.returns(Ok(md_owned.clone()));
        a.read_study_json.returns(Ok(concepts_file.clone()));
        a.study_progress
            .returns(Ok(StudyProgress::DigestStats(stats.clone())));
        a.read_reading_state.returns(Ok(BTreeMap::new()));
        a.library_show.returns(Ok(LibraryShow::Absent));
        a.read_course_meta.returns(Ok(CourseMetas::default()));
        a.study_today.returns(Ok(demo_study_today()));
    });

    let mut state = State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    state.navigate(Route::Class {
        root,
        course,
        tab: ClassTab::Read {
            digest: Some(digest_path),
            heading: None,
            search: None,
        },
        tick: Vec::new(),
    });
    state
}

fn scene_class_read_light(state: &mut State) {
    *state = seeded_class_read(Appearance::Light);
}

fn scene_class_read_dark(state: &mut State) {
    *state = seeded_class_read(Appearance::Dark);
    state.system_dark = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_registered_scenes_initialize_cleanly_without_touching_real_libraries() {
        assert_eq!(SCENES.len(), 56);
        for (name, init) in SCENES {
            let mut state = State::with_start_error("uninitialized");
            init(&mut state);
            if *name == "start-error" {
                assert!(state.start_error.is_some(), "{name}");
            } else {
                assert!(state.start_error.is_none(), "{name}");
                assert!(state.core.is_none(), "{name} must use FakeBackend");
            }
        }
    }
}
