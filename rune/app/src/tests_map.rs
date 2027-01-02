//! Integration and unit tests for P10 Knowledge Map (U2.21, U3.4), Search, and Overview polish.

use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::digests::DigestInfo;
use arbor_core::settings::Appearance;
use arbor_core::ApiError;
use rune::{Key, KeyEvent, Mods};

use crate::backend::{Backend, CoreBackend, FakeBackend};
use crate::graph::highlighted_node_ids;
use crate::keymap::{resolve_map_key, MapKey, ShortcutContext};
use crate::route::{ClassTab, Route};
use crate::runtime::{AppEventSink, UiMainThread};
use crate::scenes_map;
use crate::state::State;
use crate::state_map::{map_scope_line, map_summary_line, MapGraphStatus};
use crate::ui_state::{UiState, UiStateStore};

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";

fn settle(state: &mut State) {
    for _ in 0..40 {
        if state.drain_landings() {
            continue;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn map_state_with_fake() -> (State, Arc<FakeBackend>) {
    let concepts = scenes_map::demo_concepts_file();
    let digests = vec![
        DigestInfo {
            path: format!("{COURSE}/digests/cell-respiration.md"),
            title: "Cell respiration".into(),
            date: "2026-10-08".into(),
            unit: Some("Unit 1".into()),
            source_path: None,
        },
        DigestInfo {
            path: format!("{COURSE}/digests/membrane-transport.md"),
            title: "Membrane transport".into(),
            date: "2026-10-15".into(),
            unit: Some("Unit 1".into()),
            source_path: None,
        },
    ];
    let next_job = std::sync::atomic::AtomicUsize::new(1);
    crate::scenes::seeded_parts(Appearance::Light, move |a| {
        a.list_digests.returns(Ok(digests.clone()));
        a.study_artifact_stale.returns(Ok(false));
        a.start_study_job.answers(move |_| {
            let n = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(format!("job-map-{n}"))
        });
        a.read_study_json.answers(move |args| {
            if args.file == "concepts.json" {
                Ok(concepts.clone())
            } else {
                Err(ApiError::not_found("missing"))
            }
        });
    })
}

#[test]
fn u2_21_map_loads_selects_highlights_opens_sources_and_starts_jobs() {
    let (mut state, fake) = map_state_with_fake();
    state.navigate(Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Map { concept: None },
        tick: Vec::new(),
    });
    settle(&mut state);

    let MapGraphStatus::Ready(graph) = state.map_graph_status(ROOT, COURSE) else {
        panic!("expected Ready concept graph");
    };
    assert_eq!(graph.nodes.len(), 5);
    assert_eq!(
        map_summary_line(&graph),
        "5 concepts · 4 links · from 2 digests"
    );
    assert_eq!(
        state.map_selected_id(&graph, None),
        Some("membrane-transport")
    );

    // Selecting a concept updates the route.
    state.map_select_concept("active-transport".into());
    assert_eq!(
        state.route,
        Route::Class {
            root: ROOT.into(),
            course: COURSE.into(),
            tab: ClassTab::Map {
                concept: Some("active-transport".into()),
            },
            tick: Vec::new(),
        }
    );

    // Ticking a lecture highlights only concepts citing that lecture.
    state.set_ticked(ROOT, COURSE, vec!["digests/cell-respiration.md".into()]);
    let ticked = state.ticked(ROOT, COURSE);
    let lit = highlighted_node_ids(&graph, &ticked);
    assert_eq!(lit.len(), 2);
    assert!(lit.contains("active-transport"));
    assert!(lit.contains("atp-synthase"));
    assert_eq!(
        map_scope_line(&graph, lit.len(), ticked.len()),
        "2 of 5 concepts in the selected lecture"
    );

    // Launching concepts & diagrams jobs calls start_study_job with right skill and force,
    // and consistently blocks any further Map study job while one is already queued/running.
    state.start_map_job(ROOT, COURSE, "concepts", true);
    settle(&mut state);
    // Both a duplicate concepts refresh and a diagrams job are blocked while concepts is live.
    state.start_map_job(ROOT, COURSE, "concepts", true);
    settle(&mut state);
    state.start_map_job(ROOT, COURSE, "diagrams", false);
    settle(&mut state);
    assert_eq!(fake.calls_to("start_study_job").len(), 1);

    // Once the live study job finishes, a diagrams job can start.
    state.live_jobs.clear();
    state.start_map_job(ROOT, COURSE, "diagrams", false);
    settle(&mut state);
    state.start_map_job(ROOT, COURSE, "diagrams", true);
    settle(&mut state);

    let job_calls = fake.calls_to("start_study_job");
    assert_eq!(job_calls.len(), 2);
    assert!(job_calls[0].args.contains("\"concepts\""));
    assert!(job_calls[0].args.contains("force: Some(true)"));
    assert!(job_calls[1].args.contains("\"diagrams\""));
    assert!(job_calls[1].args.contains("force: Some(false)"));

    // Opening a source jumps to Read with the resolved digest path and heading.
    state.map_open_source(
        ROOT,
        COURSE,
        "digests/cell-respiration.md",
        Some("Chemiosmosis".into()),
    );
    assert_eq!(
        state.route,
        Route::Class {
            root: ROOT.into(),
            course: COURSE.into(),
            tab: ClassTab::Read {
                digest: Some(format!("{COURSE}/digests/cell-respiration.md")),
                heading: Some("Chemiosmosis".into()),
                search: None,
            },
            tick: Vec::new(),
        }
    );
}

#[test]
fn u3_4_map_keys_move_between_concepts_without_wrapping_and_respect_guards() {
    let ctx = ShortcutContext {
        modal_open: false,
        typing: false,
        in_class: true,
    };
    let ev = |key: Key, mods: Mods| KeyEvent { key, mods };
    let down = ev(Key::Down, Mods::default());
    let up = ev(Key::Up, Mods::default());
    assert_eq!(resolve_map_key(&down, ctx), Some(MapKey::Next));
    assert_eq!(resolve_map_key(&up, ctx), Some(MapKey::Previous));

    // Guarded when modal open, typing, or modifier held.
    assert_eq!(
        resolve_map_key(
            &down,
            ShortcutContext {
                modal_open: true,
                ..ctx
            }
        ),
        None
    );
    assert_eq!(
        resolve_map_key(
            &down,
            ShortcutContext {
                typing: true,
                ..ctx
            }
        ),
        None
    );
    let cmd_mods = Mods {
        cmd: true,
        ..Mods::default()
    };
    assert_eq!(resolve_map_key(&ev(Key::Down, cmd_mods), ctx), None);

    let (mut state, _fake) = map_state_with_fake();
    state.navigate(Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Map { concept: None },
        tick: Vec::new(),
    });
    settle(&mut state);

    // At first concept: Up does not wrap.
    assert!(!state.map_step_concept(-1));
    // Down moves through the 5 nodes in order.
    assert!(state.map_step_concept(1));
    assert!(matches!(
        &state.route,
        Route::Class { tab: ClassTab::Map { concept: Some(id) }, .. } if id == "passive-transport"
    ));
    assert!(state.map_step_concept(1));
    assert!(matches!(
        &state.route,
        Route::Class { tab: ClassTab::Map { concept: Some(id) }, .. } if id == "active-transport"
    ));
    assert!(state.map_step_concept(-1));
    assert!(matches!(
        &state.route,
        Route::Class { tab: ClassTab::Map { concept: Some(id) }, .. } if id == "passive-transport"
    ));
}

#[test]
fn core_backend_scratch_library_loads_concept_graph_on_map() {
    let run = crate::core_support::Setup::new().start();
    let root = crate::api_support::library(&run, "p10_map");
    let course = "Bio 101";
    let study_dir = root.join(course).join("study");
    std::fs::create_dir_all(&study_dir).unwrap();
    let concepts_json = serde_json::json!({
        "schema_version": 1,
        "course": course,
        "nodes": [
            {
                "id": "n1",
                "name": "Glycolysis",
                "summary": "Splits glucose into pyruvate.",
                "kind": "concept",
                "sources": [{ "digest": "digests/01-metabolism.md", "heading": "Pathway" }]
            },
            {
                "id": "n2",
                "name": "Pyruvate",
                "summary": "End product of glycolysis.",
                "kind": "concept",
                "sources": [{ "digest": "digests/01-metabolism.md", "heading": null }]
            }
        ],
        "edges": [
            {
                "from": "n1",
                "to": "n2",
                "relation": "produces",
                "sources": [{ "digest": "digests/01-metabolism.md", "heading": "Pathway" }]
            }
        ]
    });
    std::fs::write(
        study_dir.join("concepts.json"),
        serde_json::to_string_pretty(&concepts_json).unwrap(),
    )
    .unwrap();

    let core = Arc::clone(&run.core);
    let backend: Arc<dyn Backend> = Arc::new(CoreBackend::new(Arc::clone(&core)));
    let mut state = State::with_backend(
        backend,
        Some(core),
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    );
    let root_s = crate::api_support::text(&root);
    state.navigate(Route::Class {
        root: root_s.clone(),
        course: course.into(),
        tab: ClassTab::Map { concept: None },
        tick: Vec::new(),
    });
    settle(&mut state);

    let MapGraphStatus::Ready(graph) = state.map_graph_status(&root_s, course) else {
        panic!("expected CoreBackend scratch library to load concepts.json");
    };
    assert_eq!(graph.nodes.len(), 2);
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.nodes[0].name, "Glycolysis");
}

#[test]
fn map_reveal_pan_delta_moves_offscreen_pills_into_view() {
    use crate::state_map::reveal_pan_delta;
    let vp = (500.0, 400.0);
    // Already inside margins -> no pan.
    assert_eq!(
        reveal_pan_delta([40.0, 40.0], [180.0, 73.0], vp, 16.0),
        [0.0, 0.0]
    );
    // Offscreen below -> pans up (negative dy).
    assert_eq!(
        reveal_pan_delta([40.0, 500.0], [180.0, 533.0], vp, 16.0),
        [0.0, -149.0]
    );
    // Offscreen above and left -> pans right and down (positive dx, dy).
    assert_eq!(
        reveal_pan_delta([-30.0, -10.0], [80.0, 23.0], vp, 16.0),
        [46.0, 26.0]
    );

    // Navigating to Map with a concept param (e.g. from Read concept chip) queues reveal.
    let (mut state, _) = map_state_with_fake();
    state.navigate(Route::Class {
        root: ROOT.to_string(),
        course: COURSE.to_string(),
        tab: ClassTab::Map {
            concept: Some("pyruvate".to_string()),
        },
        tick: vec![],
    });
    assert_eq!(state.map.pending_reveal.as_deref(), Some("pyruvate"));

    // A background refresh (e.g. job completion) with the same selection must not re-queue reveal.
    state.map.pending_reveal = None;
    state.ensure_map_data(ROOT, COURSE, Some("pyruvate"));
    assert_eq!(state.map.pending_reveal, None);

    // Leaving Map and reopening the same concept from Read re-queues reveal.
    state.navigate(Route::Class {
        root: ROOT.to_string(),
        course: COURSE.to_string(),
        tab: ClassTab::Read {
            digest: None,
            heading: None,
            search: None,
        },
        tick: vec![],
    });
    state.navigate(Route::Class {
        root: ROOT.to_string(),
        course: COURSE.to_string(),
        tab: ClassTab::Map {
            concept: Some("pyruvate".to_string()),
        },
        tick: vec![],
    });
    assert_eq!(state.map.pending_reveal.as_deref(), Some("pyruvate"));

    // Switching to another class resets the canvas ZoomPan state and tracks the new class.
    state.ensure_map_data(ROOT, "Chemistry 101", None);
    assert_eq!(
        state.map.active_class,
        Some((ROOT.to_string(), "Chemistry 101".to_string()))
    );
}
