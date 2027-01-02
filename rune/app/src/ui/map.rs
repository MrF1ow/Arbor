//! Knowledge Map screen (U2.21, U3.4): concept graph canvas with zoom/pan/fit,
//! ticked-lecture highlights, Concept/Neighbors/Sources detail panels, source links back to Read,
//! and Generate/Refresh concepts & diagrams actions.

use std::collections::HashSet;

use arbor_core::api::digests::DigestInfo;
use rune::{col, el, icon, row, Cursor, Cx, El, ScrollSpec, Shape, Tx};
use rune_kit::Canvas;

use crate::graph::{
    highlighted_node_ids, layout_for_graph, neighbors, ConceptGraph, ConceptKind, ConceptNode,
    ConceptSource, GraphLayout, NODE_HEIGHT,
};
use crate::icons;
use crate::state::State;
use crate::state_map::{concept_row_title, map_scope_line, MapGraphStatus};
use crate::study::{format_source_label, StudySource};
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM};
use crate::today_model::course_display_name;
use crate::ui::study_common::unverified_badge;
use crate::ui::widgets::{button, label, Tone};

const CANVAS_KEY: &str = "map-canvas-viewport";
const ZOOM_MIN: f32 = 0.3;
const ZOOM_MAX: f32 = 2.5;

pub fn view(
    state: &State,
    cx: &Cx<State>,
    theme: &Theme,
    root: &str,
    course: &str,
    concept_param: Option<&str>,
) -> El {
    match state.map_graph_status(root, course) {
        MapGraphStatus::Loading => loading_view(theme),
        MapGraphStatus::Missing => empty_view(state, theme, root, course),
        MapGraphStatus::Ready(graph) => {
            let Some(selected_id) = state.map_selected_id(&graph, concept_param) else {
                return empty_view(state, theme, root, course);
            };
            let Some(selected) = graph.nodes.iter().find(|n| n.id == selected_id) else {
                return empty_view(state, theme, root, course);
            };
            ready_view(state, cx, theme, root, course, &graph, selected)
        }
    }
}

fn loading_view(theme: &Theme) -> El {
    col()
        .key("map-loading")
        .w_full()
        .grow(1.0)
        .px(40.0)
        .py(24.0)
        .gap(16.0)
        .child(row().w_full().h(32.0).radius(RADIUS_MD).fill(theme.muted))
        .child(row().w_full().h(200.0).radius(RADIUS_LG).fill(theme.muted))
}

fn empty_view(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let display_name = course_display_name(course);
    let viewer = state.read_is_viewer(root);
    let concepts_disabled = state.map_job_busy(root, course, "concepts") || viewer;
    let diagrams_disabled = state.map_job_busy(root, course, "diagrams") || viewer;
    let r1 = root.to_string();
    let c1 = course.to_string();
    let r2 = root.to_string();
    let c2 = course.to_string();

    let mut actions = col().items_center().gap(8.0);
    if let Some(hint) = state.map.model_hint.as_deref() {
        actions = actions.child(label(hint, 13.0, 400.0, theme.muted_foreground));
    }
    actions = actions.child(
        row()
            .gap(8.0)
            .items_center()
            .child(button(
                theme,
                "map-generate-concepts",
                "Generate concepts",
                Tone::Primary,
                !concepts_disabled,
                move |s: &mut State, _: &mut Tx| s.start_map_job(&r1, &c1, "concepts", false),
            ))
            .child(button(
                theme,
                "map-generate-diagrams",
                "Generate diagrams",
                Tone::Outline,
                !diagrams_disabled,
                move |s: &mut State, _: &mut Tx| s.start_map_job(&r2, &c2, "diagrams", false),
            )),
    );

    col()
        .key("map-empty")
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .px(40.0)
        .py(48.0)
        .child(
            col()
                .max_w(460.0)
                .items_center()
                .gap(12.0)
                .px(28.0)
                .py(28.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(label("No concept graph yet.", 18.0, 600.0, theme.foreground))
                .child(
                    label(
                        format!(
                            "No concept graph yet for {display_name}. Generate concepts from your digests."
                        ),
                        13.0,
                        400.0,
                        theme.muted_foreground,
                    )
                    .wrap(),
                )
                .child(actions),
        )
}

fn ready_view(
    state: &State,
    cx: &Cx<State>,
    theme: &Theme,
    root: &str,
    course: &str,
    graph: &ConceptGraph,
    selected: &ConceptNode,
) -> El {
    let narrow = state.content_width() < 768.0;
    let pad_x = if narrow || state.content_tight() {
        16.0
    } else {
        40.0
    };
    let ticked = state.ticked(root, course);
    let highlighted: Option<HashSet<String>> = if ticked.is_empty() {
        None
    } else {
        Some(highlighted_node_ids(graph, &ticked))
    };
    let legend = highlighted
        .as_ref()
        .map(|lit| map_scope_line(graph, lit.len(), ticked.len()));

    let layout = layout_for_graph(graph, state.map.canvas_width);
    let canvas_card = graph_canvas_card(
        state,
        cx,
        theme,
        graph,
        &layout,
        &selected.id,
        highlighted.as_ref(),
        legend.as_deref(),
        narrow,
    );
    let detail_col = detail_column(state, theme, root, course, graph, selected, narrow);

    if narrow {
        col()
            .key("map-view")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .px(pad_x)
            .py(24.0)
            .gap(16.0)
            .child(canvas_card)
            .child(detail_col)
    } else {
        row()
            .key("map-view")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .px(pad_x)
            .pt(24.0)
            .pb(16.0)
            .gap(16.0)
            .child(canvas_card)
            .child(detail_col)
    }
}

#[allow(clippy::too_many_arguments)]
fn graph_canvas_card(
    state: &State,
    cx: &Cx<State>,
    theme: &Theme,
    graph: &ConceptGraph,
    layout: &GraphLayout,
    selected_id: &str,
    highlighted: Option<&HashSet<String>>,
    legend: Option<&str>,
    narrow: bool,
) -> El {
    let pct = (state.map.zoom.scale() * 100.0).round() as i32;
    let mut controls = row()
        .key("map-controls")
        .w_full()
        .px(16.0)
        .pt(14.0)
        .pb(6.0)
        .gap(6.0)
        .items_center()
        .child(zoom_icon_btn(
            theme,
            "map-zoom-out",
            &icons::MINUS,
            "Zoom out",
            |s: &mut State, tx: &mut Tx| s.map_zoom_out(tx),
        ))
        .child(zoom_icon_btn(
            theme,
            "map-zoom-in",
            &icons::PLUS,
            "Zoom in",
            |s: &mut State, tx: &mut Tx| s.map_zoom_in(tx),
        ))
        .child(button(
            theme,
            "map-zoom-fit",
            "Fit",
            Tone::Ghost,
            true,
            |s: &mut State, tx: &mut Tx| s.map_zoom_fit(tx),
        ))
        .child(label(
            format!("{pct}%"),
            11.0,
            500.0,
            theme.faint_foreground,
        ));
    if let Some(legend_text) = legend {
        controls = controls
            .child(row().grow(1.0))
            .child(label(legend_text, 11.0, 400.0, theme.faint_foreground).truncate());
    }

    let content_size = [layout.width as f32, layout.height as f32];
    let viewport_size = cx
        .layout_size(CANVAS_KEY)
        .filter(|s| s[0] > 0.0 && s[1] > 0.0)
        .unwrap_or([state.map.canvas_width as f32, 420.0]);
    let graph_content = build_graph_content(theme, graph, layout, selected_id, highlighted);
    let canvas_el = Canvas::new(|s: &mut State| &mut s.map.zoom, content_size, graph_content)
        .key(CANVAS_KEY)
        .label("Concept map")
        .min_scale(ZOOM_MIN)
        .max_scale(ZOOM_MAX)
        .build(&state.map.zoom, viewport_size)
        .on_layout(|s: &mut State, rect: [f32; 4]| {
            s.map_update_canvas_viewport(rect[2], rect[3]);
        });

    let mut card = col()
        .key("concept-canvas")
        .min_w(0.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(controls)
        .child(canvas_el);
    if narrow {
        card = card.w_full().h(448.0);
    } else {
        card = card.grow(1.0).min_h(384.0).h_full();
    }
    card
}

fn zoom_icon_btn(
    theme: &Theme,
    key: &str,
    ic: &'static rune::Icon,
    aria_label: &str,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .label(aria_label)
        .w(28.0)
        .h(28.0)
        .items_center()
        .justify_center()
        .radius(RADIUS_SM)
        .border(1.0, theme.border)
        .fill(theme.background)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(icon(ic, 14.0).color(theme.foreground))
}

fn build_graph_content(
    theme: &Theme,
    graph: &ConceptGraph,
    layout: &GraphLayout,
    selected_id: &str,
    highlighted: Option<&HashSet<String>>,
) -> El {
    let w = layout.width as f32;
    let h = layout.height as f32;

    // Edges layer: single Shape with all route polylines.
    let mut edge_shape = Shape::new();
    for route in &layout.routes {
        if route.points.len() >= 2 {
            let pts: Vec<[f32; 2]> = route
                .points
                .iter()
                .map(|&[x, y]| [x as f32, y as f32])
                .collect();
            edge_shape = edge_shape.stroke(pts, 1.5, theme.border);
        }
    }
    let edges_layer = row().w(w).h(h).shape(edge_shape);

    // Nodes layer: positioned concept pills.
    let mut layers = el().w(w).h(h).child(edges_layer);
    for node in &graph.nodes {
        let Some(&box_) = layout.positions.get(&node.id) else {
            continue;
        };
        let is_selected = node.id == selected_id;
        let is_lit = highlighted.is_some_and(|set| set.contains(&node.id));
        let bg = if is_selected {
            theme.primary
        } else if is_lit {
            theme.accent
        } else {
            theme.background
        };
        let border_color = if is_selected || is_lit {
            theme.primary
        } else {
            theme.border
        };
        let text_color = if is_selected {
            theme.primary_foreground
        } else if is_lit {
            theme.accent_foreground
        } else if highlighted.is_some() {
            theme.faint_foreground
        } else {
            theme.foreground
        };
        let weight = if is_selected { 600.0 } else { 400.0 };
        let node_id = node.id.clone();
        let title = concept_row_title(node);

        let mut pill = row()
            .key(format!("map-node-{}", node.id))
            .absolute(box_.x as f32, box_.y as f32)
            .w(box_.width as f32)
            .h(NODE_HEIGHT as f32)
            .px(12.0)
            .items_center()
            .justify_center()
            .radius(RADIUS_PILL)
            .fill(bg)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| s.map_select_concept(node_id.clone()))
            .child(label(title, 13.0, weight, text_color).truncate());

        pill = pill.border(1.0, border_color);
        if node.kind == ConceptKind::Figure {
            pill = pill.border_dash(4.0, 3.0);
        }
        if !is_selected && !is_lit {
            pill = pill.hover(theme.muted);
        }
        layers = layers.child(pill);
    }
    layers
}

fn detail_column(
    state: &State,
    theme: &Theme,
    root: &str,
    course: &str,
    graph: &ConceptGraph,
    selected: &ConceptNode,
    narrow: bool,
) -> El {
    let digests = state.cached_digests(root, course);
    let neighbor_list = neighbors(graph, &selected.id);
    let citation_failures = state.cached_citation_failures(root, course, "study/concepts.json");
    let unverified_reason = citation_failures.get(&selected.id).map(String::as_str);
    let stale = state.cached_study_stale(root, course, "concepts");

    let mut column = col()
        .key("map-detail")
        .gap(16.0)
        .child(concept_panel(theme, selected, unverified_reason))
        .child(neighbors_panel(theme, &neighbor_list))
        .child(sources_panel(theme, root, course, selected, &digests))
        .child(actions_footer(state, theme, root, course, stale));

    if narrow {
        column = column.w_full();
    } else {
        column = column
            .w(260.0)
            .min_h(0.0)
            .h_full()
            .scroll(ScrollSpec::default());
    }
    column
}

fn panel(theme: &Theme, key: &str, heading: &str) -> El {
    col()
        .key(key)
        .w_full()
        .px(16.0)
        .py(16.0)
        .gap(8.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(label(heading, 11.0, 500.0, theme.faint_foreground))
}

fn concept_panel(theme: &Theme, selected: &ConceptNode, unverified_reason: Option<&str>) -> El {
    let mut p = panel(theme, "map-panel-concept", "Concept")
        .child(label(concept_row_title(selected), 17.0, 600.0, theme.foreground).wrap())
        .child(label(&selected.summary, 13.0, 400.0, theme.muted_foreground).wrap());
    if let Some(reason) = unverified_reason {
        p = p.child(unverified_badge(theme, reason));
    }
    p
}

fn neighbors_panel(theme: &Theme, neighbor_list: &[crate::graph::ConceptNeighbor]) -> El {
    let p = panel(theme, "map-panel-neighbors", "Neighbors");
    if neighbor_list.is_empty() {
        return p.child(label(
            "No linked concepts.",
            13.0,
            400.0,
            theme.faint_foreground,
        ));
    }
    let mut list = col().w_full().gap(4.0);
    for (idx, neighbor) in neighbor_list.iter().enumerate() {
        let id = neighbor.id.clone();
        let item = row()
            .key(format!("map-neighbor-{}-{idx}", neighbor.id))
            .w_full()
            .py(3.0)
            .px(4.0)
            .gap(8.0)
            .items_center()
            .radius(RADIUS_SM)
            .hover(theme.muted)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| s.map_select_concept(id.clone()))
            .child(row().w(8.0).h(8.0).radius(RADIUS_PILL).fill(theme.primary))
            .child(
                label(&neighbor.name, 13.0, 400.0, theme.foreground)
                    .truncate()
                    .grow(1.0),
            );
        list = list.child(item);
    }
    p.child(list)
}

fn sources_panel(
    theme: &Theme,
    root: &str,
    course: &str,
    selected: &ConceptNode,
    digests: &[DigestInfo],
) -> El {
    let mut p = panel(theme, "map-panel-sources", "Sources");
    if selected.sources.is_empty() {
        return p.child(label("No sources.", 13.0, 400.0, theme.faint_foreground));
    }
    let mut list = col().w_full().gap(6.0);
    for (idx, source) in selected.sources.iter().enumerate() {
        list = list.child(source_row(theme, root, course, source, digests, idx));
    }
    p = p.child(list);

    if let Some(first) = selected.sources.first() {
        let r = root.to_string();
        let c = course.to_string();
        let d = first.digest.clone();
        let h = first.heading.clone();
        p = p.child(row().pt(4.0).child(button(
            theme,
            "map-read-in-digest",
            "Read in digest",
            Tone::Outline,
            true,
            move |s: &mut State, _: &mut Tx| s.map_open_source(&r, &c, &d, h.clone()),
        )));
    }
    p
}

fn source_row(
    theme: &Theme,
    root: &str,
    course: &str,
    source: &ConceptSource,
    digests: &[DigestInfo],
    idx: usize,
) -> El {
    let study_src = StudySource {
        digest: source.digest.clone(),
        heading: String::new(),
        quote: None,
    };
    let digest_label = format_source_label(&study_src, digests);
    let chip_text = source.heading.as_deref().unwrap_or("Open").to_string();
    let r = root.to_string();
    let c = course.to_string();
    let d = source.digest.clone();
    let h = source.heading.clone();

    row()
        .key(format!("map-source-{idx}"))
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            label(digest_label, 12.0, 400.0, theme.foreground)
                .truncate()
                .grow(1.0),
        )
        .child(
            row()
                .key(format!("map-source-open-{idx}"))
                .px(6.0)
                .py(2.0)
                .radius(RADIUS_SM)
                .border(1.0, theme.info)
                .hover(theme.muted)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| s.map_open_source(&r, &c, &d, h.clone()))
                .child(label(chip_text, 11.0, 500.0, theme.info)),
        )
}

fn actions_footer(state: &State, theme: &Theme, root: &str, course: &str, stale: bool) -> El {
    let viewer = state.read_is_viewer(root);
    let concepts_disabled = state.map_job_busy(root, course, "concepts") || viewer;
    let diagrams_disabled = state.map_job_busy(root, course, "diagrams") || viewer;
    let mut footer = col().key("map-actions").w_full().gap(6.0);

    if stale {
        footer = footer.child(
            row()
                .gap(6.0)
                .items_center()
                .child(icon(&icons::REFRESH, 12.0).color(theme.faint_foreground))
                .child(label(
                    "Digests updated since last generation.",
                    11.0,
                    400.0,
                    theme.faint_foreground,
                )),
        );
    }

    let r1 = root.to_string();
    let c1 = course.to_string();
    let r2 = root.to_string();
    let c2 = course.to_string();
    let r3 = root.to_string();
    let c3 = course.to_string();

    footer = footer
        .child(compact_action(
            theme,
            "map-refresh-concepts",
            &icons::REFRESH,
            "Refresh concepts",
            !concepts_disabled,
            move |s: &mut State, _: &mut Tx| s.start_map_job(&r1, &c1, "concepts", true),
        ))
        .child(compact_action(
            theme,
            "map-generate-diagrams",
            &icons::IMAGE_PLUS,
            "Generate diagrams",
            !diagrams_disabled,
            move |s: &mut State, _: &mut Tx| s.start_map_job(&r2, &c2, "diagrams", false),
        ))
        .child(compact_action(
            theme,
            "map-refresh-diagrams",
            &icons::REFRESH,
            "Refresh diagrams",
            !diagrams_disabled,
            move |s: &mut State, _: &mut Tx| s.start_map_job(&r3, &c3, "diagrams", true),
        ));

    if let Some(hint) = state.map.model_hint.as_deref() {
        footer = footer.child(label(hint, 11.0, 400.0, theme.muted_foreground).wrap());
    }
    footer
}

fn compact_action(
    theme: &Theme,
    key: &str,
    ic: &'static rune::Icon,
    text: &str,
    enabled: bool,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let fg = if enabled {
        theme.muted_foreground
    } else {
        theme.faint_foreground
    };
    let mut el = row()
        .key(key)
        .px(8.0)
        .py(4.0)
        .gap(6.0)
        .items_center()
        .radius(RADIUS_SM)
        .child(icon(ic, 12.0).color(fg))
        .child(label(text, 12.0, 500.0, fg));
    if enabled {
        el = el
            .hover(theme.muted)
            .cursor(Cursor::Pointer)
            .on_press(on_press);
    }
    el
}
