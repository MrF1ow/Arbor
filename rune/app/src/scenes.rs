//! Headless scenes for `--list-scenes`, `--snap <out> --scene <name>`, and `PARITY.md` proofs.
//!
//! Every scene replaces `state` with a deterministic `FakeBackend`-backed `State` so snapshots
//! never touch the user's real libraries, settings, or Keychain.

use std::sync::Arc;

use arbor_core::search::SearchHit;
use arbor_core::settings::{Appearance, KnowledgeKind, KnowledgeRootEntry, Settings};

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
];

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

    fake.given(|a| {
        a.get_settings.returns(Ok(settings));
        a.list_courses
            .returns(Ok(vec!["Biology 101".into(), "Linear Algebra".into()]));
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

    State::with_backend(
        fake,
        None,
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_p4_scenes_initialize_cleanly_without_touching_real_libraries() {
        assert_eq!(SCENES.len(), 9);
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
