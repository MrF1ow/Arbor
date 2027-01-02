//! Scenes for P10 Knowledge Map screen (light and dark):
//! `map`, `map-dark`, `map-empty`, `map-empty-dark`, `map-highlighted`.

use arbor_core::api::digests::{DigestInfo, StudyFile};
use arbor_core::settings::Appearance;
use arbor_core::ApiError;
use serde_json::json;

use crate::backend::Answers;
use crate::cache::{QueryKey, QueryValue};
use crate::route::{ClassTab, Route};
use crate::scenes::seeded_with;
use crate::state::State;

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";

fn seed_cache(state: &mut State, key: QueryKey, value: Result<QueryValue, ApiError>) {
    state.cache.invalidate(&key);
    if let Some(tok) = state.cache.ensure(&key) {
        state.cache.land(&key, tok, value);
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
            path: format!("{COURSE}/digests/membrane-transport.md"),
            title: "Membrane transport".into(),
            date: "2026-10-15".into(),
            unit: Some("Unit 1 · Metabolism".into()),
            source_path: Some(format!("{COURSE}/membrane-transport.pdf")),
        },
    ]
}

pub fn demo_concepts_file() -> StudyFile {
    serde_json::from_value(json!({
        "schema_version": 1,
        "course": COURSE,
        "nodes": [
            {
                "id": "membrane-transport",
                "name": "Membrane transport",
                "summary": "Movement of solutes and water across the phospholipid bilayer via passive diffusion, channels, or active pumps.",
                "kind": "concept",
                "sources": [
                    { "digest": "digests/membrane-transport.md", "heading": "Overview" }
                ]
            },
            {
                "id": "passive-transport",
                "name": "Passive transport",
                "summary": "Downhill movement along an electrochemical gradient without direct ATP hydrolysis.",
                "kind": "concept",
                "sources": [
                    { "digest": "digests/membrane-transport.md", "heading": "Passive diffusion" }
                ]
            },
            {
                "id": "active-transport",
                "name": "Active transport",
                "summary": "Uphill transport against a concentration gradient powered by ATP or coupled ion gradients.",
                "kind": "concept",
                "sources": [
                    { "digest": "digests/membrane-transport.md", "heading": "Pumps" },
                    { "digest": "digests/cell-respiration.md", "heading": "ATP hydrolysis" }
                ]
            },
            {
                "id": "osmosis",
                "name": "Osmosis",
                "summary": "Net movement of water across a semipermeable membrane toward higher solute concentration.",
                "kind": "concept",
                "sources": [
                    { "digest": "digests/membrane-transport.md", "heading": "Osmosis" }
                ]
            },
            {
                "id": "atp-synthase",
                "name": "ATP synthase rotor",
                "summary": "Chemiosmotic rotary motor converting proton-motive force into ATP synthesis.",
                "kind": "figure",
                "sources": [
                    { "digest": "digests/cell-respiration.md", "heading": "Chemiosmosis" }
                ]
            }
        ],
        "edges": [
            {
                "from": "membrane-transport",
                "to": "passive-transport",
                "relation": "includes",
                "sources": [{ "digest": "digests/membrane-transport.md", "heading": "Overview" }]
            },
            {
                "from": "membrane-transport",
                "to": "active-transport",
                "relation": "includes",
                "sources": [{ "digest": "digests/membrane-transport.md", "heading": "Overview" }]
            },
            {
                "from": "passive-transport",
                "to": "osmosis",
                "relation": "special case",
                "sources": [{ "digest": "digests/membrane-transport.md", "heading": "Osmosis" }]
            },
            {
                "from": "active-transport",
                "to": "atp-synthase",
                "relation": "powered by",
                "sources": [{ "digest": "digests/cell-respiration.md", "heading": "Chemiosmosis" }]
            }
        ]
    }))
    .expect("demo concepts file")
}

fn seeded_map_state(appearance: Appearance, has_graph: bool, ticked: Vec<String>) -> State {
    let digests = demo_digests();
    let concepts = demo_concepts_file();
    let digests_clone = digests.clone();
    let concepts_clone = concepts.clone();

    let mut state = seeded_with(appearance, move |a: &mut Answers| {
        a.list_digests.returns(Ok(digests_clone.clone()));
        a.study_artifact_stale.returns(Ok(false));
        a.read_study_json.answers(move |args| {
            if args.file == "concepts.json" && has_graph {
                Ok(concepts_clone.clone())
            } else {
                Err(ApiError::not_found(
                    "No such file or directory (os error 2)",
                ))
            }
        });
    });

    seed_cache(
        &mut state,
        QueryKey::Digests {
            root: ROOT.into(),
            course: COURSE.into(),
        },
        Ok(QueryValue::Digests(digests)),
    );
    seed_cache(
        &mut state,
        QueryKey::StudyArtifactStale {
            root: ROOT.into(),
            course: COURSE.into(),
            skill: "concepts".into(),
        },
        Ok(QueryValue::StudyArtifactStale(false)),
    );
    if has_graph {
        seed_cache(
            &mut state,
            QueryKey::StudyJson {
                root: ROOT.into(),
                course: COURSE.into(),
                file: "concepts.json".into(),
            },
            Ok(QueryValue::StudyJson(concepts)),
        );
    } else {
        seed_cache(
            &mut state,
            QueryKey::StudyJson {
                root: ROOT.into(),
                course: COURSE.into(),
                file: "concepts.json".into(),
            },
            Err(ApiError::not_found(
                "No such file or directory (os error 2)",
            )),
        );
    }

    if !ticked.is_empty() {
        state.set_ticked(ROOT, COURSE, ticked);
    }
    state.route = Route::Class {
        root: ROOT.into(),
        course: COURSE.into(),
        tab: ClassTab::Map {
            concept: has_graph.then(|| "membrane-transport".into()),
        },
        tick: Vec::new(),
    };
    state
}

pub fn map(state: &mut State) {
    *state = seeded_map_state(Appearance::Light, true, Vec::new());
}

pub fn map_dark(state: &mut State) {
    *state = seeded_map_state(Appearance::Dark, true, Vec::new());
    state.system_dark = true;
}

pub fn map_empty(state: &mut State) {
    *state = seeded_map_state(Appearance::Light, false, Vec::new());
}

pub fn map_empty_dark(state: &mut State) {
    *state = seeded_map_state(Appearance::Dark, false, Vec::new());
    state.system_dark = true;
}

pub fn map_highlighted(state: &mut State) {
    *state = seeded_map_state(
        Appearance::Light,
        true,
        vec!["digests/cell-respiration.md".into()],
    );
}
