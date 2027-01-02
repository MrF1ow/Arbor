//! Headless scenes for `--list-scenes`, `--snap <out> --scene <name>`, and `PARITY.md` proofs.
//!
//! Every scene replaces `state` with a deterministic `FakeBackend`-backed `State` so snapshots
//! never touch the user's real libraries, settings, or Keychain.

use std::collections::BTreeMap;
use std::sync::Arc;

use arbor_core::api::courses::{CourseMeta, CourseMetas};
use arbor_core::api::digests::{DigestInfo, ReadingEntry};
use arbor_core::api::library::LibraryShow;
use arbor_core::api::study::{
    Accuracy, NextExam, PlanProgress, QuizAccuracy, StudyToday, TodayCourse, WeakTopic,
};
use arbor_core::search::SearchHit;
use arbor_core::settings::{Appearance, KnowledgeKind, KnowledgeRootEntry, Settings};
use arbor_core::ApiError;

use crate::backend::FakeBackend;
use crate::runtime::{AppEventSink, UiMainThread};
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

    let mut state = State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    state.today_date_override = Some("Thursday, Nov 7".into());
    state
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_registered_scenes_initialize_cleanly_without_touching_real_libraries() {
        assert_eq!(SCENES.len(), 16);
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
