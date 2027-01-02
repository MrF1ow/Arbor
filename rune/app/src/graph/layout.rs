//! Concept map layout: a layered, top-down tree.
//!
//! Direct port of `desktop/src/components/graph/graph-layout.ts` (RFC I12).
//! A concept with the most links sits on the first row of its group, what it links to goes on the
//! rows below, and a link that skips a row bends through a reserved gap, so no link crosses a pill.
//! A link between two concepts on one row arcs through the gap above that row instead of adding a
//! row. Separate groups stack one under the other. Pure and deterministic: ties break on input
//! order, so the map does not jump on re-render. Sizes are in layout units (1 unit = 1 px at 100%
//! zoom).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

pub const NODE_HEIGHT: f64 = 33.0;
/// The smallest zoom Fit goes to: 13 px pill text stays above ~11 px, and the canvas scrolls instead.
pub const FIT_MIN_SCALE: f64 = 0.85;
const PAD: f64 = 24.0;
const GAP: f64 = 18.0;
const ROW_GAP: f64 = 56.0;
/// Arcs between concepts of one row run in lanes of the gap above it: the first lane, then each step up.
const LANE_FIRST: f64 = 10.0;
const LANE_STEP: f64 = 6.0;
const LANES_IN_GAP: usize = (((ROW_GAP - 2.0 * LANE_FIRST) / LANE_STEP) as usize) + 1;
/// Spacing of the points where arcs leave one pill's top edge.
const PORT_STEP: f64 = 7.0;
const ROW_PITCH: f64 = NODE_HEIGHT + ROW_GAP;
/// A link that skips a row passes through a thin slot in it, between two pills.
const DUMMY_WIDTH: f64 = 6.0;
const DUMMY_CLEARANCE: f64 = 9.0;
/// What a slot adds to the used width of a row while rows are assigned.
const DUMMY_ROOM: f64 = DUMMY_WIDTH + 6.0;
const CHAR_WIDTH: f64 = 7.4;
/// Full-width characters (CJK, kana, Hangul, full-width forms) are about one em of the 13 px pill font.
const WIDE_CHAR_WIDTH: f64 = 13.5;
/// Emoji and other symbols outside the basic plane draw wider than an em.
const SYMBOL_CHAR_WIDTH: f64 = 16.0;
/// Greek capitals (U+0391 to U+03A9) are as wide as the widest Latin ones, Cyrillic capitals (U+0410 to U+042F) wider.
const GREEK_CAPITAL_WIDTH: f64 = 11.0;
const CYRILLIC_CAPITAL_WIDTH: f64 = 12.0;
const NODE_PADDING: f64 = 26.0;
const SWEEPS: usize = 6;
/// A map with this many items (concepts and slots) gets fewer ordering and placement passes.
const BIG_ITEM_COUNT: usize = 1200;
const ROW_FIT_ATTEMPTS: usize = 40;
const ROW_SLACK: f64 = 8.0;
/// How strongly the axis of a group pulls its rows towards the middle, in neighbours' worth.
const AXIS_PULL: f64 = 0.6;
const PLACEMENT_PASSES: usize = 8;
/// The canvas width the layout assumes until the real one is measured.
pub const DEFAULT_CANVAS_WIDTH: f64 = 490.0;
/// No row budget goes below this, however narrow the canvas.
const MIN_ROW_WIDTH: f64 = 240.0;
/// Room kept around a pill when the canvas scrolls to show it.
#[cfg(test)]
const REVEAL_MARGIN: f64 = 16.0;

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutNode {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutEdge {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
}

/// A link as a polyline: from one pill's bottom edge to the other's top edge, bending through gaps.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutRoute {
    pub from: String,
    pub to: String,
    pub points: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphLayout {
    pub positions: BTreeMap<String, NodeBox>,
    pub routes: Vec<LayoutRoute>,
    pub width: f64,
    pub height: f64,
}

/// JS `Math.round`: rounds half towards +infinity (`floor(x + 0.5)`).
#[inline]
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

#[inline]
fn cmp_f64(a: f64, b: f64) -> Ordering {
    a.total_cmp(&b)
}

/// How wide a row of pills may be so the whole map shows at the Fit floor without a sideways scroll.
pub fn row_budget(canvas_width: f64) -> f64 {
    MIN_ROW_WIDTH.max((canvas_width / FIT_MIN_SCALE).floor() - PAD * 2.0)
}

fn wide_latin_width(c: char) -> Option<f64> {
    match c {
        'W' => Some(14.0),
        'M' => Some(12.5),
        '@' | '\u{00c6}' | '\u{0152}' => Some(12.0),
        '%' | 'm' | 'w' => Some(11.0),
        'O' | 'Q' => Some(10.5),
        'G' | 'D' | 'H' | 'N' | 'U' => Some(10.0),
        'C' | 'B' | 'R' | 'X' | 'A' | 'V' | 'Y' | 'K' => Some(9.5),
        _ => None,
    }
}

/// Whether a code point draws one em wide: CJK, kana, Hangul, and the full-width and half-width forms.
fn is_wide_char(code: u32) -> bool {
    (0x1100..=0x115f).contains(&code)
        || (0x2e80..=0xa4cf).contains(&code)
        || (0xa960..=0xa97f).contains(&code)
        || (0xac00..=0xd7ff).contains(&code)
        || (0xf900..=0xfaff).contains(&code)
        || (0xfe30..=0xfe6f).contains(&code)
        || (0xff00..=0xff60).contains(&code)
        || (0xffe0..=0xffe6).contains(&code)
}

/// A label's text width at the pill font, estimated per character.
pub fn text_width(label: &str) -> f64 {
    let mut width = 0.0;
    for ch in label.chars() {
        let code = ch as u32;
        width += if is_wide_char(code) {
            WIDE_CHAR_WIDTH
        } else if code > 0xffff || (0x2600..=0x27bf).contains(&code) {
            SYMBOL_CHAR_WIDTH
        } else if let Some(w) = wide_latin_width(ch) {
            w
        } else if (0x0391..=0x03a9).contains(&code) {
            GREEK_CAPITAL_WIDTH
        } else if (0x0410..=0x042f).contains(&code) {
            CYRILLIC_CAPITAL_WIDTH
        } else {
            CHAR_WIDTH
        };
    }
    width
}

/// Width of a concept pill: its label's estimated text width plus the pill's padding.
pub fn node_width(label: &str) -> f64 {
    js_round(text_width(label) + NODE_PADDING)
}

/// The zoom that fits the whole layout in the viewport (never above 100%, never below `FIT_MIN_SCALE`).
#[cfg(test)]
pub fn fit_scale(viewport_width: f64, viewport_height: f64, layout: &GraphLayout) -> f64 {
    let fit = (viewport_width / layout.width)
        .min(viewport_height / layout.height)
        .min(1.0);
    FIT_MIN_SCALE.max(fit)
}

/// Where a scrolling canvas must scroll to show one pill, moving as little as possible (`nearest`).
#[cfg(test)]
pub fn reveal_scroll(
    box_: NodeBox,
    scale: f64,
    viewport_width: f64,
    viewport_height: f64,
    scroll_left: f64,
    scroll_top: f64,
) -> (f64, f64) {
    let nearest = |start: f64, end: f64, current: f64, size: f64| -> f64 {
        if start - REVEAL_MARGIN < current {
            0.0_f64.max(start - REVEAL_MARGIN)
        } else if end + REVEAL_MARGIN > current + size {
            0.0_f64.max(end + REVEAL_MARGIN - size)
        } else {
            current
        }
    };
    (
        nearest(
            box_.x * scale,
            (box_.x + box_.width) * scale,
            scroll_left,
            viewport_width,
        ),
        nearest(
            box_.y * scale,
            (box_.y + NODE_HEIGHT) * scale,
            scroll_top,
            viewport_height,
        ),
    )
}

/// Least-squares placement of one row: as close as possible to `wanted`, in order, `spacing` apart.
fn place_row(wanted: &[f64], spacing: &[f64]) -> Vec<f64> {
    let count = wanted.len();
    let mut offset = vec![0.0_f64; count];
    for i in 1..count {
        offset[i] = offset[i - 1] + spacing[i - 1];
    }
    let mut sums: Vec<f64> = Vec::with_capacity(count);
    let mut sizes: Vec<usize> = Vec::with_capacity(count);
    for i in 0..count {
        sums.push(wanted[i] - offset[i]);
        sizes.push(1);
        while sums.len() > 1 {
            let n = sums.len();
            if sums[n - 2] / (sizes[n - 2] as f64) > sums[n - 1] / (sizes[n - 1] as f64) {
                let sum = sums.pop().unwrap();
                let size = sizes.pop().unwrap();
                *sums.last_mut().unwrap() += sum;
                *sizes.last_mut().unwrap() += size;
            } else {
                break;
            }
        }
    }
    let mut out = Vec::with_capacity(count);
    for block in 0..sums.len() {
        let value = sums[block] / (sizes[block] as f64);
        for _ in 0..sizes[block] {
            let idx = out.len();
            out.push(value + offset[idx]);
        }
    }
    out
}

#[derive(Clone)]
struct Link {
    a: usize,
    b: usize,
    from: String,
    to: String,
}

struct Block {
    boxes: HashMap<usize, NodeBox>,
    routes: Vec<LayoutRoute>,
    width: f64,
    height: f64,
}

#[derive(Clone, Copy)]
struct ArcItem {
    k: usize,
    a: usize,
    b: usize,
}

#[derive(Clone, Copy)]
struct TakenLane {
    lo: f64,
    hi: f64,
    lane: usize,
}

/// One connected group of concepts as layered rows (members in breadth-first order, root first).
fn layout_group(
    members: &[usize],
    links: &[&Link],
    widths_all: &[f64],
    max_row_width: f64,
) -> Block {
    let m = members.len();
    let local: HashMap<usize, usize> = members
        .iter()
        .enumerate()
        .map(|(i, &mem)| (mem, i))
        .collect();
    let widths: Vec<f64> = members.iter().map(|&mem| widths_all[mem]).collect();
    let mut neighbours: Vec<Vec<usize>> = vec![Vec::new(); m];
    let pairs: Vec<(usize, usize, &Link)> = links
        .iter()
        .map(|&link| (local[&link.a], local[&link.b], link))
        .collect();
    for &(a, b, _) in &pairs {
        neighbours[a].push(b);
        neighbours[b].push(a);
    }
    for list in &mut neighbours {
        list.sort_unstable();
    }

    // Depth from the root (local 0), breadth-first.
    let mut depth = vec![-1_isize; m];
    depth[0] = 0;
    let mut queue = vec![0_usize];
    let mut head = 0;
    while head < queue.len() {
        let at = queue[head];
        head += 1;
        for &next in &neighbours[at] {
            if depth[next] < 0 {
                depth[next] = depth[at] + 1;
                queue.push(next);
            }
        }
    }

    let row_limit = max_row_width - ROW_SLACK;
    let mut budget = vec![row_limit; m + 1];
    let mut depth_order = queue.clone();
    depth_order.sort_by(|&x, &y| depth[x].cmp(&depth[y]).then_with(|| x.cmp(&y)));
    let mut row = vec![0_usize; m];
    let mut row_cap = f64::INFINITY;
    let mut narrowest = f64::INFINITY;

    for attempt in 0..ROW_FIT_ATTEMPTS {
        let mut tried = vec![0_usize; m];
        let mut row_used: Vec<f64> = Vec::new();
        let mut placed = vec![false; m];
        let mut trunk: HashSet<usize> = HashSet::new();
        let mut last_row_of_depth: Vec<usize> = Vec::new();

        for &v in &depth_order {
            let dv = depth[v] as usize;
            let mut r = if dv > 0 {
                last_row_of_depth.get(dv - 1).copied().unwrap_or(0) + 1
            } else {
                0
            };
            for &u in &neighbours[v] {
                if depth[u] < depth[v] {
                    r = r.max(tried[u] + 1);
                }
            }
            while {
                let used = row_used.get(r).copied().unwrap_or(0.0);
                used > 0.0 && used + widths[v] > budget[r.min(m)]
            } {
                r += 1;
            }
            tried[v] = r;
            if last_row_of_depth.len() <= dv {
                last_row_of_depth.resize(dv + 1, 0);
            }
            last_row_of_depth[dv] = last_row_of_depth[dv].max(r);
            if row_used.len() <= r {
                row_used.resize(r + 1, 0.0);
            }
            row_used[r] += widths[v] + GAP;

            for &u in &neighbours[v] {
                if depth[u] < depth[v] || (depth[u] == depth[v] && placed[u]) {
                    let top = if tried[u] <= r { u } else { v };
                    let lo = tried[u].min(r) + 1;
                    let hi = tried[u].max(r);
                    for skipped in lo..hi {
                        let key = top * (m + 1) + skipped;
                        if trunk.insert(key) {
                            if row_used.len() <= skipped {
                                row_used.resize(skipped + 1, 0.0);
                            }
                            row_used[skipped] += DUMMY_ROOM;
                        }
                    }
                }
            }
            placed[v] = true;
        }

        let rows_tried = tried.iter().copied().max().unwrap_or(0) + 1;
        if attempt == 0 {
            row_cap = ((rows_tried as f64) * 1.5).ceil() + 4.0;
        } else if (rows_tried as f64) > row_cap {
            break;
        }

        let mut worst = 0.0_f64;
        for (r, &used) in row_used.iter().enumerate() {
            // Note: in TS `rowUsed.forEach` skips sparse (unset) holes; unset slots in our Vec are 0.0,
            // and 0.0 - GAP - row_limit is negative so `over > 0.0` is false either way.
            let over = used - GAP - row_limit;
            if over > 0.0 {
                worst = worst.max(over);
                let idx = r.min(m);
                budget[idx] = 0.0_f64.max(budget[idx] - over - 12.0 - 4.0 * (attempt as f64));
            }
        }
        if worst < narrowest {
            narrowest = worst;
            row = tried;
        }
        if worst == 0.0 {
            break;
        }
    }

    // Items are the concepts (0..m-1) and the dummy slots a long link passes through.
    let mut item_row: Vec<usize> = row.clone();
    let mut item_width: Vec<f64> = widths.clone();
    let mut item_key: Vec<f64> = (0..m).map(|i| i as f64).collect();
    let mut up: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut down: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut chains: Vec<Option<Vec<usize>>> = Vec::with_capacity(pairs.len());
    let mut arcs: Vec<ArcItem> = Vec::new();
    let mut trunk_slot: HashMap<usize, usize> = HashMap::new();

    for (k, &(a, b, _)) in pairs.iter().enumerate() {
        if row[a] == row[b] {
            chains.push(None);
            arcs.push(ArcItem { k, a, b });
            continue;
        }
        let (top, bottom) = if row[a] < row[b] { (a, b) } else { (b, a) };
        let mut chain = vec![top];
        let mut previous = top;
        for r in (row[top] + 1)..row[bottom] {
            let key = top * (m + 1) + r;
            let dummy = if let Some(&existing) = trunk_slot.get(&key) {
                existing
            } else {
                let d = item_row.len();
                trunk_slot.insert(key, d);
                item_row.push(r);
                item_width.push(DUMMY_WIDTH);
                item_key.push((top as f64) + 0.5 + (d as f64) * 1e-6);
                up.push(Vec::new());
                down.push(Vec::new());
                down[previous].push(d);
                up[d].push(previous);
                d
            };
            chain.push(dummy);
            previous = dummy;
        }
        down[previous].push(bottom);
        up[bottom].push(previous);
        chain.push(bottom);
        chains.push(Some(chain));
    }

    let row_count = row.iter().copied().max().unwrap_or(0) + 1;
    let mut rows: Vec<Vec<usize>> = vec![Vec::new(); row_count];
    for (item, &r) in item_row.iter().enumerate() {
        rows[r].push(item);
    }
    let mut slot = vec![0_usize; item_row.len()];
    let reindex = |r: usize, rows: &[Vec<usize>], slot: &mut [usize]| {
        for (k, &item) in rows[r].iter().enumerate() {
            slot[item] = k;
        }
    };
    for r in 0..row_count {
        rows[r].sort_by(|&x, &y| cmp_f64(item_key[x], item_key[y]).then_with(|| x.cmp(&y)));
        let concepts: Vec<usize> = rows[r].iter().copied().filter(|&item| item < m).collect();
        let slots: Vec<usize> = rows[r].iter().copied().filter(|&item| item >= m).collect();
        if !slots.is_empty() && !concepts.is_empty() {
            let middle = concepts.len() / 2;
            let mut merged = Vec::with_capacity(concepts.len() + slots.len());
            merged.extend_from_slice(&concepts[..middle]);
            merged.extend_from_slice(&slots);
            merged.extend_from_slice(&concepts[middle..]);
            rows[r] = merged;
        }
        reindex(r, &rows, &mut slot);
    }

    let reorder = |r: usize,
                   towards: &[Vec<usize>],
                   rows: &mut [Vec<usize>],
                   slot: &mut [usize]| {
        let share = |item: usize, rows: &[Vec<usize>], slot: &[usize]| -> f64 {
            let size = rows[item_row[item]].len();
            if size > 1 {
                (slot[item] as f64) / ((size - 1) as f64)
            } else {
                0.5
            }
        };
        let mut keyed: Vec<(usize, f64)> = rows[r]
            .iter()
            .map(|&item| {
                let around = &towards[item];
                let at = if around.is_empty() {
                    share(item, rows, slot)
                } else {
                    around
                        .iter()
                        .map(|&other| share(other, rows, slot))
                        .sum::<f64>()
                        / (around.len() as f64)
                };
                (item, at)
            })
            .collect();
        keyed.sort_by(|&(xi, xa), &(yi, ya)| cmp_f64(xa, ya).then_with(|| slot[xi].cmp(&slot[yi])));
        rows[r] = keyed.into_iter().map(|(item, _)| item).collect();
        reindex(r, rows, slot);
    };

    let sweep_count = if item_row.len() > BIG_ITEM_COUNT {
        2
    } else {
        SWEEPS
    };
    for _ in 0..sweep_count {
        for r in 1..row_count {
            reorder(r, &up, &mut rows, &mut slot);
        }
        for r in (0..row_count.saturating_sub(1)).rev() {
            reorder(r, &down, &mut rows, &mut slot);
        }
    }

    // Place the rows.
    let mut centre = vec![0.0_f64; item_row.len()];
    let spacing_of = |items: &[usize]| -> Vec<f64> {
        items
            .iter()
            .skip(1)
            .enumerate()
            .map(|(k, &item)| {
                let before = items[k];
                let gap = if before >= m && item >= m {
                    0.0
                } else if before >= m || item >= m {
                    DUMMY_CLEARANCE
                } else {
                    GAP
                };
                (item_width[before] + item_width[item]) / 2.0 + gap
            })
            .collect()
    };
    let packed_of = |items: &[usize]| -> Vec<f64> {
        let zeros = vec![0.0; items.len()];
        let packed = place_row(&zeros, &spacing_of(items));
        let middle = (packed[0] + packed[packed.len() - 1]) / 2.0;
        packed.into_iter().map(|x| x - middle).collect()
    };
    let edge_span = |items: &[usize], at: &[f64]| -> f64 {
        at[at.len() - 1] - at[0] + (item_width[items[0]] + item_width[items[items.len() - 1]]) / 2.0
    };
    let packed_rows: Vec<Vec<f64>> = rows.iter().map(|items| packed_of(items)).collect();
    let mut bound = max_row_width - 1.0;
    for (r, items) in rows.iter().enumerate() {
        bound = bound.max(edge_span(items, &packed_rows[r]));
    }
    for (r, items) in rows.iter().enumerate() {
        for (k, &x) in packed_rows[r].iter().enumerate() {
            centre[items[k]] = x;
        }
    }

    let passes = if item_row.len() > BIG_ITEM_COUNT {
        4
    } else {
        PLACEMENT_PASSES
    };
    for pass in 0..passes {
        let order: Vec<usize> = if pass % 2 == 0 {
            (0..row_count).collect()
        } else {
            (0..row_count).rev().collect()
        };
        for r in order {
            let items = &rows[r];
            let wanted: Vec<f64> = items
                .iter()
                .map(|&item| {
                    let count = up[item].len() + down[item].len();
                    if count == 0 {
                        centre[item]
                    } else {
                        let sum: f64 = up[item]
                            .iter()
                            .chain(down[item].iter())
                            .map(|&other| centre[other])
                            .sum();
                        sum / ((count as f64) + AXIS_PULL)
                    }
                })
                .collect();
            let mut at = place_row(&wanted, &spacing_of(items));
            let span = edge_span(items, &at);
            if span > bound {
                let packed = &packed_rows[r];
                let denom = (span - edge_span(items, packed)).max(1e-6);
                let t = ((span - bound) / denom).min(1.0);
                for k in 0..at.len() {
                    at[k] = at[k] * (1.0 - t) + packed[k] * t;
                }
            }
            let left_edge = at[0] - item_width[items[0]] / 2.0;
            let right_edge = at[at.len() - 1] + item_width[items[items.len() - 1]] / 2.0;
            let shift = if left_edge < -bound / 2.0 {
                -bound / 2.0 - left_edge
            } else if right_edge > bound / 2.0 {
                bound / 2.0 - right_edge
            } else {
                0.0
            };
            for (k, &x) in at.iter().enumerate() {
                centre[items[k]] = x + shift;
            }
        }
    }

    let mut min_left = f64::INFINITY;
    let mut max_right = f64::NEG_INFINITY;
    for item in 0..item_row.len() {
        min_left = min_left.min(centre[item] - item_width[item] / 2.0);
        max_right = max_right.max(centre[item] + item_width[item] / 2.0);
    }

    let left: Vec<f64> = (0..item_row.len())
        .map(|item| js_round(centre[item] - item_width[item] / 2.0 - min_left))
        .collect();

    // Arcs: each runs in a lane of the gap above its row.
    let span_of = |arc: ArcItem| -> f64 {
        (left[arc.a] + item_width[arc.a] / 2.0 - left[arc.b] - item_width[arc.b] / 2.0).abs()
    };
    let mut ports_of: HashMap<usize, HashMap<usize, f64>> = HashMap::new();
    let mut arcs_of: Vec<Vec<ArcItem>> = vec![Vec::new(); m];
    for &arc in &arcs {
        arcs_of[arc.a].push(arc);
        arcs_of[arc.b].push(arc);
    }
    for member in 0..m {
        if arcs_of[member].is_empty() {
            continue;
        }
        let mut mine: Vec<(ArcItem, f64)> = arcs_of[member]
            .iter()
            .map(|&arc| {
                let other = if arc.a == member { arc.b } else { arc.a };
                let dx =
                    left[other] + item_width[other] / 2.0 - left[member] - item_width[member] / 2.0;
                (arc, dx)
            })
            .collect();
        mine.sort_by(|&(xa, xdx), &(ya, ydx)| {
            let x_side = if xdx < 0.0 { 0 } else { 1 };
            let y_side = if ydx < 0.0 { 0 } else { 1 };
            x_side
                .cmp(&y_side)
                .then_with(|| {
                    if xdx < 0.0 {
                        cmp_f64(-xdx, -ydx)
                    } else {
                        cmp_f64(ydx, xdx)
                    }
                })
                .then_with(|| xa.k.cmp(&ya.k))
        });
        let reach = (item_width[member] / 2.0 - 6.0).max(0.0);
        let shift = if mine.len() % 2 == 1 {
            PORT_STEP / 2.0
        } else {
            0.0
        };
        let mut ports = HashMap::new();
        for (i, &(arc, _)) in mine.iter().enumerate() {
            let offset = ((i as f64) - ((mine.len() - 1) as f64) / 2.0) * PORT_STEP + shift;
            ports.insert(
                arc.k,
                left[member] + item_width[member] / 2.0 + offset.clamp(-reach, reach),
            );
        }
        ports_of.insert(member, ports);
    }

    let mut lanes: Vec<Vec<TakenLane>> = vec![Vec::new(); row_count];
    let mut lane_of: HashMap<usize, usize> = HashMap::new();
    let mut sorted_arcs = arcs.clone();
    sorted_arcs.sort_by(|&x, &y| cmp_f64(span_of(x), span_of(y)).then_with(|| x.k.cmp(&y.k)));
    for arc in sorted_arcs {
        let xa = ports_of[&arc.a][&arc.k];
        let xb = ports_of[&arc.b][&arc.k];
        let lo = xa.min(xb);
        let hi = xa.max(xb);
        let taken = &mut lanes[row[arc.a]];
        let mut lane = 0_usize;
        while taken
            .iter()
            .any(|t| t.lane == lane && lo < t.hi + PORT_STEP && t.lo < hi + PORT_STEP)
        {
            lane += 1;
        }
        taken.push(TakenLane { lo, hi, lane });
        lane_of.insert(arc.k, lane);
    }

    let mut row_y: Vec<f64> = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let used = lanes[r].iter().map(|t| t.lane + 1).max().unwrap_or(0);
        let extra = (used.saturating_sub(LANES_IN_GAP) as f64) * LANE_STEP;
        let y = if r == 0 {
            0.0
        } else {
            row_y[r - 1] + ROW_PITCH + extra
        };
        row_y.push(y);
    }

    let mut boxes: HashMap<usize, NodeBox> = HashMap::with_capacity(m);
    let mut dummy_at: HashMap<usize, (f64, f64)> = HashMap::new();
    for item in 0..item_row.len() {
        let y = row_y[item_row[item]];
        let x = left[item];
        if item < m {
            boxes.insert(
                members[item],
                NodeBox {
                    x,
                    y,
                    width: item_width[item],
                },
            );
        } else {
            dummy_at.insert(item, (x + item_width[item] / 2.0, y));
        }
    }

    let routes: Vec<LayoutRoute> = pairs
        .iter()
        .enumerate()
        .map(|(k, &(a, b, link))| {
            let mut points: Vec<[f64; 2]> = Vec::new();
            let Some(chain) = &chains[k] else {
                let y = boxes[&members[a]].y;
                let lane = y - LANE_FIRST - (lane_of[&k] as f64) * LANE_STEP;
                let xa = ports_of[&a][&k];
                let xb = ports_of[&b][&k];
                points.push([xa, y]);
                points.push([xa, lane]);
                points.push([xb, lane]);
                points.push([xb, y]);
                return LayoutRoute {
                    from: link.from.clone(),
                    to: link.to.clone(),
                    points,
                };
            };
            for &item in chain {
                if item < m {
                    let b_box = boxes[&members[item]];
                    let first = points.is_empty();
                    points.push([
                        b_box.x + b_box.width / 2.0,
                        if first {
                            b_box.y + NODE_HEIGHT
                        } else {
                            b_box.y
                        },
                    ]);
                } else {
                    let (dx, dy) = dummy_at[&item];
                    points.push([dx, dy]);
                    points.push([dx, dy + NODE_HEIGHT]);
                }
            }
            LayoutRoute {
                from: link.from.clone(),
                to: link.to.clone(),
                points,
            }
        })
        .collect();

    Block {
        boxes,
        routes,
        width: (max_right - min_left).ceil(),
        height: row_y[row_count - 1] + NODE_HEIGHT,
    }
}

/// Lays the concepts out for a canvas `canvas_width` px wide.
pub fn layout_concepts(
    nodes: &[LayoutNode],
    edges: &[LayoutEdge],
    canvas_width: f64,
) -> GraphLayout {
    let n = nodes.len();
    if n == 0 {
        return GraphLayout {
            positions: BTreeMap::new(),
            routes: Vec::new(),
            width: PAD * 2.0,
            height: PAD * 2.0,
        };
    }

    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, node)| (node.id.as_str(), i))
        .collect();
    let widths: Vec<f64> = nodes.iter().map(|node| node_width(&node.label)).collect();

    // Unique links between known concepts, in input order.
    let mut links: Vec<Link> = Vec::new();
    let mut seen_links: HashSet<(usize, usize)> = HashSet::new();
    let mut neighbours: Vec<Vec<usize>> = vec![Vec::new(); n];
    for edge in edges {
        let (Some(&a), Some(&b)) = (index.get(edge.from.as_str()), index.get(edge.to.as_str()))
        else {
            continue;
        };
        if a == b {
            continue;
        }
        let key = if a < b { (a, b) } else { (b, a) };
        if !seen_links.insert(key) {
            continue;
        }
        links.push(Link {
            a,
            b,
            from: edge.from.clone(),
            to: edge.to.clone(),
        });
        neighbours[a].push(b);
        neighbours[b].push(a);
    }
    for list in &mut neighbours {
        list.sort_unstable();
    }

    // Groups of linked concepts, each rooted at its most-linked concept; members in breadth-first order.
    let mut group = vec![-1_isize; n];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut roots: Vec<usize> = (0..n).filter(|&i| !neighbours[i].is_empty()).collect();
    roots.sort_by(|&x, &y| {
        neighbours[y]
            .len()
            .cmp(&neighbours[x].len())
            .then_with(|| x.cmp(&y))
    });
    for root in roots {
        if group[root] >= 0 {
            continue;
        }
        let g_id = groups.len() as isize;
        let mut members = vec![root];
        group[root] = g_id;
        let mut head = 0;
        while head < members.len() {
            let at = members[head];
            head += 1;
            for &next in &neighbours[at] {
                if group[next] < 0 {
                    group[next] = g_id;
                    members.push(next);
                }
            }
        }
        groups.push(members);
    }
    let lonely: Vec<usize> = (0..n).filter(|&i| group[i] < 0).collect();

    let max_row_width = row_budget(canvas_width);
    let blocks: Vec<Block> = groups
        .iter()
        .map(|members| {
            let g_id = group[members[0]];
            let g_links: Vec<&Link> = links.iter().filter(|link| group[link.a] == g_id).collect();
            layout_group(members, &g_links, &widths, max_row_width)
        })
        .collect();

    let lonely_total = lonely.iter().map(|&i| widths[i] + GAP).sum::<f64>() - GAP;
    let mut inner_width = max_row_width.min(lonely_total);
    for b in &blocks {
        inner_width = inner_width.max(b.width);
    }
    for &i in &lonely {
        inner_width = inner_width.max(widths[i]);
    }

    let mut lonely_rows: Vec<Vec<usize>> = Vec::new();
    let mut used = 0.0_f64;
    for &i in &lonely {
        if lonely_rows.is_empty() || used + GAP + widths[i] > inner_width {
            lonely_rows.push(vec![i]);
            used = widths[i];
        } else {
            lonely_rows.last_mut().unwrap().push(i);
            used += GAP + widths[i];
        }
    }

    let mut positions: BTreeMap<String, NodeBox> = BTreeMap::new();
    let mut routes: Vec<LayoutRoute> = Vec::new();
    let mut y = PAD;
    for block in &blocks {
        let dx = PAD + js_round((inner_width - block.width) / 2.0);
        for (&member, &b_box) in &block.boxes {
            positions.insert(
                nodes[member].id.clone(),
                NodeBox {
                    x: b_box.x + dx,
                    y: b_box.y + y,
                    width: b_box.width,
                },
            );
        }
        for route in &block.routes {
            routes.push(LayoutRoute {
                from: route.from.clone(),
                to: route.to.clone(),
                points: route
                    .points
                    .iter()
                    .map(|&[px, py]| [px + dx, py + y])
                    .collect(),
            });
        }
        y += block.height + ROW_GAP;
    }
    for items in &lonely_rows {
        let row_width =
            items.iter().map(|&i| widths[i]).sum::<f64>() + GAP * ((items.len() - 1) as f64);
        let mut x = PAD + (inner_width - row_width) / 2.0;
        for &i in items {
            positions.insert(
                nodes[i].id.clone(),
                NodeBox {
                    x: js_round(x),
                    y,
                    width: widths[i],
                },
            );
            x += widths[i] + GAP;
        }
        y += NODE_HEIGHT + GAP;
    }

    let last_step = if !lonely_rows.is_empty() {
        GAP
    } else {
        ROW_GAP
    };
    GraphLayout {
        positions,
        routes,
        width: inner_width + PAD * 2.0,
        height: y - last_step + PAD,
    }
}
