#!/usr/bin/env bun
/**
 * Generates golden layout fixtures from `desktop/src/components/graph/graph-layout.ts`
 * into `rune/app/tests/fixtures/graph-layout/` so the Rust port (`rune/app/src/graph/layout.rs`)
 * is verified against the TypeScript implementation (RFC I12 / B45).
 *
 * Run: `bun rune/scripts/graph-fixtures.ts`
 */
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  DEFAULT_CANVAS_WIDTH,
  layoutConcepts,
  type LayoutEdge,
  type LayoutNode,
} from "../../desktop/src/components/graph/graph-layout.ts";

const here = dirname(fileURLToPath(import.meta.url));
const outDir = resolve(here, "../app/tests/fixtures/graph-layout");
mkdirSync(outDir, { recursive: true });

type FixtureInput = {
  name: string;
  canvasWidth: number;
  nodes: LayoutNode[];
  edges: LayoutEdge[];
};

function randomGraph(count: number): { nodes: LayoutNode[]; edges: LayoutEdge[] } {
  let seed = count * 7919;
  const next = () => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed / 0x7fffffff;
  };
  const nodes = Array.from({ length: count }, (_, i) => ({
    id: `n${i}`,
    label: `Concept number ${i} of the map`,
  }));
  const edges: LayoutEdge[] = [];
  for (let i = 1; i < count; i++) {
    edges.push({ from: `n${i}`, to: `n${Math.floor(next() * i)}` });
    if (next() < 0.4) {
      edges.push({ from: `n${i}`, to: `n${Math.floor(next() * count)}` });
    }
  }
  return { nodes, edges };
}

const smallNodes: LayoutNode[] = [
  "Membrane transport",
  "Passive transport",
  "Active transport",
  "Osmosis",
  "Aquaporins",
  "Carrier proteins",
].map((label, i) => ({ id: `c${i}`, label }));

const smallEdges: LayoutEdge[] = [
  { from: "c0", to: "c1" },
  { from: "c0", to: "c2" },
  { from: "c0", to: "c3" },
  { from: "c3", to: "c4" },
  { from: "c1", to: "c5" },
];

const denseNodes: LayoutNode[] = Array.from({ length: 8 }, (_, i) => ({
  id: `d${i}`,
  label: `Dense ${i}`,
}));
const denseEdges: LayoutEdge[] = [];
for (let i = 0; i < 8; i++) {
  for (let j = i + 1; j < 8; j++) {
    denseEdges.push({ from: `d${i}`, to: `d${j}` });
  }
}

const mixedNodes: LayoutNode[] = [
  { id: "g1a", label: "ATP synthase" },
  { id: "g1b", label: "Proton gradient (Δp)" },
  { id: "g1c", label: "Oxidative phosphorylation" },
  { id: "g1d", label: "Ωmega & Μu" },
  { id: "g2a", label: "细胞膜 (Membrane)" },
  { id: "g2b", label: "Кириллица" },
  { id: "l1", label: "WWW@100%" },
  { id: "l2", label: "Lonely 🧬" },
  { id: "l3", label: "Isolated concept" },
];
const mixedEdges: LayoutEdge[] = [
  { from: "g1a", to: "g1b" },
  { from: "g1b", to: "g1c" },
  { from: "g1a", to: "g1c" },
  { from: "g1c", to: "g1d" },
  { from: "g2a", to: "g2b" },
  { from: "g1a", to: "ghost" },
  { from: "g1a", to: "g1a" },
];

const fixtures: FixtureInput[] = [
  {
    name: "small-tree",
    canvasWidth: DEFAULT_CANVAS_WIDTH,
    nodes: smallNodes,
    edges: smallEdges,
  },
  {
    name: "dense-arcs",
    canvasWidth: DEFAULT_CANVAS_WIDTH,
    nodes: denseNodes,
    edges: denseEdges,
  },
  {
    name: "random-150",
    canvasWidth: DEFAULT_CANVAS_WIDTH,
    ...randomGraph(150),
  },
  {
    name: "mixed-lonely-narrow",
    canvasWidth: 320,
    nodes: mixedNodes,
    edges: mixedEdges,
  },
  {
    name: "single-node",
    canvasWidth: DEFAULT_CANVAS_WIDTH,
    nodes: [{ id: "only", label: "Only" }],
    edges: [],
  },
  {
    name: "empty",
    canvasWidth: DEFAULT_CANVAS_WIDTH,
    nodes: [],
    edges: [],
  },
];

for (const fixture of fixtures) {
  const layout = layoutConcepts(fixture.nodes, fixture.edges, fixture.canvasWidth);
  const payload = {
    canvas_width: fixture.canvasWidth,
    nodes: fixture.nodes,
    edges: fixture.edges,
    expected: {
      width: layout.width,
      height: layout.height,
      positions: Object.fromEntries(layout.positions.entries()),
      routes: layout.routes,
    },
  };
  const path = resolve(outDir, `${fixture.name}.json`);
  writeFileSync(path, JSON.stringify(payload, null, 2) + "\n");
  console.log(`wrote ${fixture.name}.json (${fixture.nodes.length} nodes, ${layout.routes.length} routes, ${layout.width}x${layout.height})`);
}
