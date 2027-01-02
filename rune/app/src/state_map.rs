//! Knowledge Map screen state, queries, zoom/pan, and job launching (U2.21, U3.4).

use std::collections::HashSet;

use arbor_core::api::jobs::StartStudyJobArgs;
use rune::Tx;
use rune_kit::ZoomPan;

use crate::backend::provider_and_model;
use crate::cache::QueryKey;
use crate::graph::{
    digest_key, fit_scale, layout_for_graph, note_path_for_study_digest,
    parse_concept_graph_from_study_file, ConceptGraph, ConceptNode, DEFAULT_CANVAS_WIDTH,
    FIT_MIN_SCALE, NODE_HEIGHT,
};
use crate::route::{ClassTab, Route};
use crate::state::{State, ToastVariant};
use crate::state_class::SELECT_MODEL;

const ZOOM_STEP: f32 = 1.25;
/// Room a vertical scrollbar can take from the viewport.
const SCROLLBAR_ROOM: f32 = 16.0;
/// Measured width is rounded down to a multiple of this so resize doesn't re-layout every pixel.
const WIDTH_STEP: f32 = 8.0;

#[derive(Debug)]
pub struct MapUiState {
    pub zoom: ZoomPan,
    pub canvas_width: f64,
    pub canvas_viewport: (f32, f32),
    pub fit_class_key: Option<(String, String)>,
    pub pending_fit: bool,
    pub pending_reveal: Option<String>,
    pub generating: bool,
    pub model_hint: Option<String>,
}

impl Default for MapUiState {
    fn default() -> Self {
        Self {
            zoom: ZoomPan::new(),
            canvas_width: DEFAULT_CANVAS_WIDTH,
            canvas_viewport: (DEFAULT_CANVAS_WIDTH as f32, 420.0),
            fit_class_key: None,
            pending_fit: false,
            pending_reveal: None,
            generating: false,
            model_hint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapGraphStatus {
    Loading,
    Missing,
    Ready(ConceptGraph),
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `"14 concepts · 21 links · from 13 digests"` (totals stay put while lectures are ticked).
pub fn map_summary_line(graph: &ConceptGraph) -> String {
    let digests: HashSet<String> = graph
        .nodes
        .iter()
        .flat_map(|node| node.sources.iter().map(|s| digest_key(&s.digest)))
        .collect();
    format!(
        "{} · {} · from {}",
        plural(graph.nodes.len(), "concept", "concepts"),
        plural(graph.edges.len(), "link", "links"),
        plural(digests.len(), "digest", "digests"),
    )
}

/// `"11 of 14 concepts in the 3 selected lectures"`.
pub fn map_scope_line(graph: &ConceptGraph, lit_count: usize, scope_size: usize) -> String {
    let scope_word = if scope_size == 1 {
        "selected lecture".to_string()
    } else {
        format!("{scope_size} selected lectures")
    };
    format!(
        "{lit_count} of {} concepts in the {scope_word}",
        graph.nodes.len()
    )
}

/// Viewport pan delta `[dx, dy]` needed to bring a pill's screen rect `[tl, br]` inside
/// `(0..viewport.0, 0..viewport.1)` with `margin` room, moving as little as possible.
pub fn reveal_pan_delta(tl: [f32; 2], br: [f32; 2], viewport: (f32, f32), margin: f32) -> [f32; 2] {
    let axis = |min: f32, max: f32, size: f32| -> f32 {
        if size <= 0.0 {
            return 0.0;
        }
        if min < margin {
            margin - min
        } else if max > size - margin {
            (size - margin) - max
        } else {
            0.0
        }
    };
    [
        axis(tl[0], br[0], viewport.0),
        axis(tl[1], br[1], viewport.1),
    ]
}

pub fn concept_row_title(node: &ConceptNode) -> String {
    match node.kind {
        crate::graph::ConceptKind::Figure => format!("Figure · {}", node.name),
        crate::graph::ConceptKind::Concept => node.name.clone(),
    }
}

impl State {
    /// Fetches `concepts.json`, `citations.json`, and staleness for the Map screen.
    pub fn ensure_map_data(&mut self, root: &str, course: &str, _concept_param: Option<&str>) {
        self.fetch(QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: "concepts.json".to_string(),
        });
        self.fetch(QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: "citations.json".to_string(),
        });
        self.fetch(QueryKey::StudyArtifactStale {
            root: root.to_string(),
            course: course.to_string(),
            skill: "concepts".to_string(),
        });
    }

    /// Current parsed concept graph status for `(root, course)`.
    pub fn map_graph_status(&self, root: &str, course: &str) -> MapGraphStatus {
        let key = QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: "concepts.json".to_string(),
        };
        match self.cache.get(&key) {
            None => MapGraphStatus::Loading,
            Some(Err(_)) => MapGraphStatus::Missing,
            Some(Ok(crate::cache::QueryValue::StudyJson(file))) => {
                match parse_concept_graph_from_study_file(file) {
                    Ok(graph) if graph.course == course => MapGraphStatus::Ready(graph),
                    _ => MapGraphStatus::Missing,
                }
            }
            Some(Ok(_)) => MapGraphStatus::Missing,
        }
    }

    /// Summary line for the class preview bar when a concept graph is ready.
    pub fn map_bar_summary(&self, root: &str, course: &str) -> Option<String> {
        match self.map_graph_status(root, course) {
            MapGraphStatus::Ready(graph) => Some(map_summary_line(&graph)),
            _ => None,
        }
    }

    /// Resolves which concept ID is currently selected (param if valid, else first node).
    pub fn map_selected_id<'a>(
        &self,
        graph: &'a ConceptGraph,
        concept_param: Option<&'a str>,
    ) -> Option<&'a str> {
        if let Some(id) = concept_param {
            if graph.nodes.iter().any(|n| n.id == id) {
                return Some(id);
            }
        }
        graph.nodes.first().map(|n| n.id.as_str())
    }

    /// Selects a concept in the active Map route and queues panning it into view if offscreen.
    pub fn map_select_concept(&mut self, id: String) {
        if let Route::Class {
            tab: ClassTab::Map { concept },
            ..
        } = &mut self.route
        {
            *concept = Some(id.clone());
            self.map.pending_reveal = Some(id);
        }
    }

    /// Moves selection up (`-1`) or down (`+1`) in node order (U3.4). Does not wrap.
    pub fn map_step_concept(&mut self, delta: isize) -> bool {
        let Route::Class {
            root,
            course,
            tab: ClassTab::Map { concept },
            ..
        } = self.route.clone()
        else {
            return false;
        };
        let MapGraphStatus::Ready(graph) = self.map_graph_status(&root, &course) else {
            return false;
        };
        let Some(current) = self.map_selected_id(&graph, concept.as_deref()) else {
            return false;
        };
        let Some(idx) = graph.nodes.iter().position(|n| n.id == current) else {
            return false;
        };
        let next_idx = idx as isize + delta;
        if next_idx < 0 || (next_idx as usize) >= graph.nodes.len() {
            return false;
        }
        let next_id = graph.nodes[next_idx as usize].id.clone();
        self.map_select_concept(next_id);
        true
    }

    pub fn map_zoom_in(&mut self, tx: &mut Tx) {
        self.map.zoom.zoom_by(ZOOM_STEP, tx);
    }

    pub fn map_zoom_out(&mut self, tx: &mut Tx) {
        self.map.zoom.zoom_by(1.0 / ZOOM_STEP, tx);
    }

    pub fn map_zoom_fit(&mut self, tx: &mut Tx) {
        self.map.pending_fit = false;
        self.map.zoom.fit(tx);
        let target = self.map_target_fit_scale();
        if target > self.map.zoom.scale() + 0.005 {
            self.map.zoom.zoom_at(target, [0.0, 0.0], tx);
        }
    }

    /// Computes desktop's readable Fit floor (`>= FIT_MIN_SCALE`, `<= 1.0`) for the active graph.
    pub fn map_target_fit_scale(&self) -> f32 {
        let Route::Class {
            root,
            course,
            tab: ClassTab::Map { .. },
            ..
        } = &self.route
        else {
            return FIT_MIN_SCALE as f32;
        };
        let MapGraphStatus::Ready(graph) = self.map_graph_status(root, course) else {
            return FIT_MIN_SCALE as f32;
        };
        let layout = layout_for_graph(&graph, self.map.canvas_width);
        let (vw, vh) = self.map.canvas_viewport;
        fit_scale(vw.max(1.0) as f64, vh.max(1.0) as f64, &layout) as f32
    }

    pub fn map_update_canvas_viewport(&mut self, viewport_width: f32, viewport_height: f32) {
        if viewport_width > 0.0 && viewport_height > 0.0 {
            self.map.canvas_viewport = (viewport_width, viewport_height);
        }
        let room = (((viewport_width - SCROLLBAR_ROOM) / WIDTH_STEP).floor() * WIDTH_STEP) as f64;
        if room > 0.0 && (room - self.map.canvas_width).abs() >= 1.0 {
            self.map.canvas_width = room;
        }
        if let Route::Class {
            root,
            course,
            tab: ClassTab::Map { .. },
            ..
        } = &self.route
        {
            let key = (root.clone(), course.clone());
            if self.map.fit_class_key.as_ref() != Some(&key) {
                self.map.fit_class_key = Some(key);
                self.map.pending_fit = true;
            }
        }
    }

    /// Pans the Map canvas minimally so the concept pill `id` is inside the viewport.
    pub fn map_reveal_concept(&mut self, id: &str, tx: &mut Tx) -> bool {
        let Route::Class {
            root,
            course,
            tab: ClassTab::Map { .. },
            ..
        } = &self.route
        else {
            return false;
        };
        let MapGraphStatus::Ready(graph) = self.map_graph_status(root, course) else {
            return false;
        };
        let layout = layout_for_graph(&graph, self.map.canvas_width);
        let Some(box_) = layout.positions.get(id) else {
            return false;
        };
        let tl = self
            .map
            .zoom
            .world_to_screen([box_.x as f32, box_.y as f32]);
        let br = self
            .map
            .zoom
            .world_to_screen([(box_.x + box_.width) as f32, (box_.y + NODE_HEIGHT) as f32]);
        let delta = reveal_pan_delta(tl, br, self.map.canvas_viewport, 16.0);
        if delta[0].abs() > 0.5 || delta[1].abs() > 0.5 {
            self.map.zoom.pan_by(delta, tx)
        } else {
            false
        }
    }

    /// Drains any deferred Map canvas viewport work (initial readable Fit, reveal selected pill).
    pub fn poll_map(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        if self.map.pending_fit {
            self.map_zoom_fit(tx);
            changed = true;
        }
        if let Some(id) = self.map.pending_reveal.take() {
            if self.map_reveal_concept(&id, tx) {
                changed = true;
            }
        }
        changed
    }

    /// Opens a concept source digest in Read, jumping to its heading if present.
    pub fn map_open_source(
        &mut self,
        root: &str,
        course: &str,
        digest: &str,
        heading: Option<String>,
    ) {
        let target_key = digest_key(digest);
        let digests = self.cached_digests(root, course);
        let resolved = digests
            .iter()
            .find(|d| digest_key(&d.path) == target_key)
            .map(|d| d.path.clone())
            .unwrap_or_else(|| note_path_for_study_digest(course, digest));
        self.open_class_tab(
            root,
            course,
            ClassTab::Read {
                digest: Some(resolved),
                heading: heading.filter(|h| !h.trim().is_empty()),
                search: None,
            },
        );
    }

    /// True while a Map study job (`concepts` or `diagrams`, or any study job for this class)
    /// is already being started, queued, or running.
    pub fn map_job_busy(&self, root: &str, course: &str, skill: &str) -> bool {
        if self.map.generating {
            return true;
        }
        self.live_jobs.iter().any(|j| {
            j.root == root
                && j.course.as_deref() == Some(course)
                && (j.kind == "study" || j.kind == skill)
        })
    }

    /// Launches a `concepts` or `diagrams` study job for `(root, course)`.
    pub fn start_map_job(&mut self, root: &str, course: &str, skill: &'static str, force: bool) {
        if self.map_job_busy(root, course, skill) || self.read_is_viewer(root) {
            return;
        }
        let settings = self.settings.clone().unwrap_or_default();
        let chosen = provider_and_model(&settings, root);
        let Some(model) = chosen.model.filter(|m| !m.trim().is_empty()) else {
            self.map.model_hint = Some(SELECT_MODEL.to_string());
            self.push_toast(ToastVariant::Error, SELECT_MODEL, None);
            return;
        };
        self.map.model_hint = None;
        self.map.generating = true;
        let root_s = root.to_string();
        let course_s = course.to_string();
        let skill_s = skill.to_string();
        let root_land = root_s.clone();
        let course_land = course_s.clone();
        let skill_land = skill_s.clone();
        let label = if skill == "diagrams" {
            "Diagram"
        } else {
            "Concept"
        };
        self.background(
            move |backend| {
                backend
                    .start_study_job(StartStudyJobArgs {
                        root: root_s,
                        course: course_s,
                        skill: skill_s,
                        force: Some(force),
                        model: Some(model),
                        provider: Some(chosen.provider),
                        digests: None,
                        from_text: None,
                        thorough: None,
                    })
                    .map_err(|e| e.message)
            },
            move |s, res| {
                s.map.generating = false;
                match res {
                    Ok(job_id) => {
                        if !s.live_jobs.iter().any(|j| j.id == job_id) {
                            s.live_jobs.push(crate::state::LiveJob {
                                id: job_id.clone(),
                                root: root_land,
                                course: Some(course_land),
                                kind: skill_land,
                                queued: true,
                                step: None,
                                completed: None,
                                total: None,
                            });
                        }
                        s.push_toast(
                            ToastVariant::Info,
                            format!("{label} job {job_id} started."),
                            None,
                        );
                    }
                    Err(msg) => {
                        s.push_toast(ToastVariant::Error, msg, None);
                    }
                }
            },
        );
    }
}
