//! Concept graph domain types, parser, and layered layout (RFC I12).

pub mod layout;

use std::collections::{HashMap, HashSet};

use arbor_core::api::digests::StudyFile;
use serde_json::Value;

pub use layout::{
    fit_scale, layout_concepts, GraphLayout, LayoutEdge, LayoutNode, DEFAULT_CANVAS_WIDTH,
    FIT_MIN_SCALE, NODE_HEIGHT,
};
#[cfg(test)]
pub use layout::{node_width, reveal_scroll, row_budget, NodeBox};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConceptKind {
    Concept,
    Figure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptSource {
    pub digest: String,
    pub heading: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptNode {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub kind: ConceptKind,
    pub sources: Vec<ConceptSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptEdge {
    pub from: String,
    pub to: String,
    pub relation: String,
    pub sources: Vec<ConceptSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptGraph {
    pub schema_version: u64,
    pub course: String,
    pub nodes: Vec<ConceptNode>,
    pub edges: Vec<ConceptEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptNeighbor {
    pub id: String,
    pub name: String,
    pub relation: String,
}

fn non_blank_string(value: Option<&Value>, field: &str) -> Result<String, String> {
    match value.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(format!("{field} must be a non-empty string")),
    }
}

fn parse_source(value: &Value) -> Result<ConceptSource, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "concept source must be an object".to_string())?;
    let heading = match obj.get("heading") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("source.heading must be a string or null".to_string()),
    };
    Ok(ConceptSource {
        digest: non_blank_string(obj.get("digest"), "source.digest")?,
        heading,
    })
}

fn parse_node(value: &Value) -> Result<ConceptNode, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "concept node must be an object".to_string())?;
    let sources_arr = obj
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| "node.sources must be an array".to_string())?;
    let mut sources = Vec::with_capacity(sources_arr.len());
    for s in sources_arr {
        sources.push(parse_source(s)?);
    }
    let kind = if obj.get("kind").and_then(Value::as_str) == Some("figure") {
        ConceptKind::Figure
    } else {
        ConceptKind::Concept
    };
    Ok(ConceptNode {
        id: non_blank_string(obj.get("id"), "node.id")?,
        name: non_blank_string(obj.get("name"), "node.name")?,
        summary: non_blank_string(obj.get("summary"), "node.summary")?,
        kind,
        sources,
    })
}

fn parse_edge(value: &Value, node_ids: &HashSet<&str>) -> Result<ConceptEdge, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "concept edge must be an object".to_string())?;
    let sources_arr = obj
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| "edge.sources must be an array".to_string())?;
    let from = non_blank_string(obj.get("from"), "edge.from")?;
    let to = non_blank_string(obj.get("to"), "edge.to")?;
    if !node_ids.contains(from.as_str()) || !node_ids.contains(to.as_str()) {
        return Err("edge endpoints must reference known nodes".to_string());
    }
    if from == to {
        return Err("concept edges must not be self-edges".to_string());
    }
    let mut sources = Vec::with_capacity(sources_arr.len());
    for s in sources_arr {
        sources.push(parse_source(s)?);
    }
    Ok(ConceptEdge {
        from,
        to,
        relation: non_blank_string(obj.get("relation"), "edge.relation")?,
        sources,
    })
}

/// Parses a `concepts.json` `StudyFile` (matching `desktop/src/domain/concepts.ts`).
pub fn parse_concept_graph_from_study_file(file: &StudyFile) -> Result<ConceptGraph, String> {
    let value = serde_json::to_value(file).map_err(|e| e.to_string())?;
    parse_concept_graph(&value)
}

/// Parses a `concepts.json` JSON value into a validated [`ConceptGraph`].
pub fn parse_concept_graph(value: &Value) -> Result<ConceptGraph, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "concept graph must be an object".to_string())?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err("concept graph schema_version must be 1".to_string());
    }
    let nodes_arr = obj
        .get("nodes")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "concept graph must contain at least one node".to_string())?;
    let edges_arr = obj
        .get("edges")
        .and_then(Value::as_array)
        .ok_or_else(|| "concept graph edges must be an array".to_string())?;
    let mut nodes = Vec::with_capacity(nodes_arr.len());
    for n in nodes_arr {
        nodes.push(parse_node(n)?);
    }
    let node_ids: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let mut edges = Vec::with_capacity(edges_arr.len());
    for e in edges_arr {
        edges.push(parse_edge(e, &node_ids)?);
    }
    Ok(ConceptGraph {
        schema_version: 1,
        course: non_blank_string(obj.get("course"), "graph.course")?,
        nodes,
        edges,
    })
}

/// Normalises a digest path to its `digests/<file>` key.
pub fn digest_key(path: &str) -> String {
    if let Some(index) = path.find("digests/") {
        return path[index..].to_string();
    }
    if !path.contains('/') && !path.contains('\\') && path != "." && path != ".." {
        return format!("digests/{path}");
    }
    path.to_string()
}

/// Course-relative note path for opening a study source digest in Read.
pub fn note_path_for_study_digest(course: &str, digest: &str) -> String {
    format!("{course}/{}", digest_key(digest))
}

/// IDs of concepts whose sources touch any of the given ticked digest keys/paths.
pub fn highlighted_node_ids(graph: &ConceptGraph, ticked_digests: &[String]) -> HashSet<String> {
    if ticked_digests.is_empty() {
        return HashSet::new();
    }
    let keys: HashSet<String> = ticked_digests.iter().map(|d| digest_key(d)).collect();
    graph
        .nodes
        .iter()
        .filter(|node| {
            node.sources
                .iter()
                .any(|source| keys.contains(&digest_key(&source.digest)))
        })
        .map(|node| node.id.clone())
        .collect()
}

/// Neighbouring concepts connected to `node_id` in edge order.
pub fn neighbors(graph: &ConceptGraph, node_id: &str) -> Vec<ConceptNeighbor> {
    let by_id: HashMap<&str, &ConceptNode> =
        graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut found = Vec::new();
    for edge in &graph.edges {
        let other_id = if edge.from == node_id {
            edge.to.as_str()
        } else if edge.to == node_id {
            edge.from.as_str()
        } else {
            continue;
        };
        if let Some(other) = by_id.get(other_id) {
            found.push(ConceptNeighbor {
                id: other.id.clone(),
                name: other.name.clone(),
                relation: edge.relation.clone(),
            });
        }
    }
    found
}

/// Builds a [`GraphLayout`] for a [`ConceptGraph`] at the given canvas width.
pub fn layout_for_graph(graph: &ConceptGraph, canvas_width: f64) -> GraphLayout {
    let nodes: Vec<LayoutNode> = graph
        .nodes
        .iter()
        .map(|n| LayoutNode {
            id: n.id.clone(),
            label: n.name.clone(),
        })
        .collect();
    let edges: Vec<LayoutEdge> = graph
        .edges
        .iter()
        .map(|e| LayoutEdge {
            from: e.from.clone(),
            to: e.to.clone(),
        })
        .collect();
    layout_concepts(&nodes, &edges, canvas_width)
}
