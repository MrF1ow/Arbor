//! Golden layout tests (RFC I12 / B45) and concept graph parser/domain unit tests.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::graph::{
    digest_key, fit_scale, highlighted_node_ids, layout_concepts, neighbors, node_width,
    note_path_for_study_digest, parse_concept_graph, reveal_scroll, row_budget, ConceptKind,
    GraphLayout, LayoutEdge, LayoutNode, NodeBox, DEFAULT_CANVAS_WIDTH, FIT_MIN_SCALE, NODE_HEIGHT,
};

#[derive(Deserialize)]
struct FixtureFile {
    canvas_width: f64,
    nodes: Vec<FixtureNode>,
    edges: Vec<FixtureEdge>,
    expected: FixtureExpected,
}

#[derive(Deserialize)]
struct FixtureNode {
    id: String,
    label: String,
}

#[derive(Deserialize)]
struct FixtureEdge {
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct FixtureBox {
    x: f64,
    y: f64,
    width: f64,
}

#[derive(Deserialize)]
struct FixtureRoute {
    from: String,
    to: String,
    points: Vec<[f64; 2]>,
}

#[derive(Deserialize)]
struct FixtureExpected {
    width: f64,
    height: f64,
    positions: BTreeMap<String, FixtureBox>,
    routes: Vec<FixtureRoute>,
}

fn assert_close(actual: f64, expected: f64, tol: f64, context: &str) {
    let diff = (actual - expected).abs();
    assert!(
        diff <= tol,
        "{context}: actual {actual} vs expected {expected} (diff {diff} > tol {tol})"
    );
}

fn segment_crosses_box(a: [f64; 2], b: [f64; 2], box_: NodeBox) -> bool {
    let left = box_.x + 1.0;
    let right = box_.x + box_.width - 1.0;
    let top = box_.y + 1.0;
    let bottom = box_.y + NODE_HEIGHT - 1.0;
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    for (p, q) in [
        (-dx, a[0] - left),
        (dx, right - a[0]),
        (-dy, a[1] - top),
        (dy, bottom - a[1]),
    ] {
        if p == 0.0 {
            if q <= 0.0 {
                return false;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
        }
    }
    t0 < t1
}

fn assert_no_edge_through_pill(layout: &GraphLayout, fixture_name: &str) {
    let mut through = Vec::new();
    for route in &layout.routes {
        for seg in route.points.windows(2) {
            for (id, &box_) in &layout.positions {
                if id != &route.from && id != &route.to && segment_crosses_box(seg[0], seg[1], box_)
                {
                    through.push(format!("{}-{} through {id}", route.from, route.to));
                }
            }
        }
    }
    assert!(
        through.is_empty(),
        "{fixture_name}: links crossed pills: {through:?}"
    );
}

fn assert_no_pill_overlap(layout: &GraphLayout, fixture_name: &str) {
    let boxes: Vec<(&String, &NodeBox)> = layout.positions.iter().collect();
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let (id_a, a) = boxes[i];
            let (id_b, b) = boxes[j];
            let overlap_x = a.x < b.x + b.width && b.x < a.x + a.width;
            let overlap_y = a.y < b.y + NODE_HEIGHT && b.y < a.y + NODE_HEIGHT;
            assert!(
                !(overlap_x && overlap_y),
                "{fixture_name}: pills {id_a} and {id_b} overlap"
            );
        }
    }
}

#[test]
fn b45_graph_layout_matches_typescript_golden_fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graph-layout");
    let names = [
        "small-tree.json",
        "dense-arcs.json",
        "random-150.json",
        "mixed-lonely-narrow.json",
        "single-node.json",
        "empty.json",
    ];
    for name in names {
        let raw = std::fs::read_to_string(dir.join(name))
            .unwrap_or_else(|e| panic!("failed to read fixture {name}: {e}"));
        let fixture: FixtureFile = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse fixture {name}: {e}"));
        let nodes: Vec<LayoutNode> = fixture
            .nodes
            .into_iter()
            .map(|n| LayoutNode {
                id: n.id,
                label: n.label,
            })
            .collect();
        let edges: Vec<LayoutEdge> = fixture
            .edges
            .into_iter()
            .map(|e| LayoutEdge {
                from: e.from,
                to: e.to,
            })
            .collect();

        let actual = layout_concepts(&nodes, &edges, fixture.canvas_width);

        // RFC B45 requires within 0.5; our port matches within 0.5 (and in fact ~0).
        let tol = 0.5;
        assert_close(
            actual.width,
            fixture.expected.width,
            tol,
            &format!("{name} width"),
        );
        assert_close(
            actual.height,
            fixture.expected.height,
            tol,
            &format!("{name} height"),
        );
        assert_eq!(
            actual.positions.len(),
            fixture.expected.positions.len(),
            "{name} position count"
        );
        for (id, exp_box) in &fixture.expected.positions {
            let act_box = actual
                .positions
                .get(id)
                .unwrap_or_else(|| panic!("{name}: missing position for {id}"));
            assert_close(act_box.x, exp_box.x, tol, &format!("{name} {id}.x"));
            assert_close(act_box.y, exp_box.y, tol, &format!("{name} {id}.y"));
            assert_close(
                act_box.width,
                exp_box.width,
                tol,
                &format!("{name} {id}.width"),
            );
        }
        assert_eq!(
            actual.routes.len(),
            fixture.expected.routes.len(),
            "{name} route count"
        );
        for (idx, (act_r, exp_r)) in actual
            .routes
            .iter()
            .zip(fixture.expected.routes.iter())
            .enumerate()
        {
            assert_eq!(act_r.from, exp_r.from, "{name} route[{idx}].from");
            assert_eq!(act_r.to, exp_r.to, "{name} route[{idx}].to");
            assert_eq!(
                act_r.points.len(),
                exp_r.points.len(),
                "{name} route[{idx}] points len"
            );
            for (p_idx, (ap, ep)) in act_r.points.iter().zip(exp_r.points.iter()).enumerate() {
                assert_close(
                    ap[0],
                    ep[0],
                    tol,
                    &format!("{name} route[{idx}].points[{p_idx}].x"),
                );
                assert_close(
                    ap[1],
                    ep[1],
                    tol,
                    &format!("{name} route[{idx}].points[{p_idx}].y"),
                );
            }
        }
        assert_no_pill_overlap(&actual, name);
        assert_no_edge_through_pill(&actual, name);
    }
}

#[test]
fn graph_layout_helpers_fit_scale_reveal_scroll_and_row_budget() {
    assert!(node_width("Osmosis") < node_width("Concentration gradient"));
    assert_eq!(row_budget(DEFAULT_CANVAS_WIDTH), 528.0);
    assert_eq!(row_budget(100.0), 240.0);

    let layout = GraphLayout {
        positions: BTreeMap::new(),
        routes: Vec::new(),
        width: 1000.0,
        height: 1000.0,
    };
    assert_eq!(fit_scale(500.0, 500.0, &layout), FIT_MIN_SCALE);
    assert_eq!(fit_scale(2000.0, 2000.0, &layout), 1.0);

    let box_ = NodeBox {
        x: 300.0,
        y: 400.0,
        width: 100.0,
    };
    let (left, top) = reveal_scroll(box_, 1.0, 200.0, 200.0, 0.0, 0.0);
    assert_eq!(left, 216.0);
    assert_eq!(top, 249.0);
}

#[test]
fn concept_graph_parser_and_helpers() {
    let raw = serde_json::json!({
        "schema_version": 1,
        "course": "Bio 101",
        "nodes": [
            {
                "id": "c1",
                "name": "Osmosis",
                "summary": "Water diffusion across a semipermeable membrane.",
                "kind": "concept",
                "sources": [{ "digest": "digests/01-cells.md", "heading": "Membranes" }]
            },
            {
                "id": "c2",
                "name": "Aquaporins",
                "summary": "Channel proteins facilitating water transport.",
                "kind": "figure",
                "sources": [{ "digest": "02-transport.md", "heading": null }]
            }
        ],
        "edges": [
            {
                "from": "c1",
                "to": "c2",
                "relation": "mediated by",
                "sources": [{ "digest": "digests/01-cells.md", "heading": "Membranes" }]
            }
        ]
    });

    let graph = parse_concept_graph(&raw).expect("valid graph");
    assert_eq!(graph.course, "Bio 101");
    assert_eq!(graph.nodes.len(), 2);
    assert_eq!(graph.nodes[0].kind, ConceptKind::Concept);
    assert_eq!(graph.nodes[1].kind, ConceptKind::Figure);

    let n1 = neighbors(&graph, "c1");
    assert_eq!(n1.len(), 1);
    assert_eq!(n1[0].id, "c2");
    assert_eq!(n1[0].relation, "mediated by");

    assert_eq!(
        digest_key("Bio 101/digests/01-cells.md"),
        "digests/01-cells.md"
    );
    assert_eq!(digest_key("02-transport.md"), "digests/02-transport.md");
    assert_eq!(
        note_path_for_study_digest("Bio 101", "02-transport.md"),
        "Bio 101/digests/02-transport.md"
    );

    let hl = highlighted_node_ids(&graph, &["Bio 101/digests/02-transport.md".to_string()]);
    assert!(!hl.contains("c1"));
    assert!(hl.contains("c2"));

    // Invalid self-edge rejected
    let bad = serde_json::json!({
        "schema_version": 1,
        "course": "Bio 101",
        "nodes": [{ "id": "c1", "name": "A", "summary": "S", "sources": [] }],
        "edges": [{ "from": "c1", "to": "c1", "relation": "self", "sources": [] }]
    });
    assert!(parse_concept_graph(&bad).is_err());
}
