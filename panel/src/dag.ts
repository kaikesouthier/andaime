// The task graph's layout, computed in the panel: a layered drawing of the dependency DAG, as the
// design draws it (172 × 46 nodes, columns 54 px apart, edges as horizontal Bézier curves).
//   - A task's column is the longest path of dependencies leading to it (roots in column 0).
//   - Within a column, the order comes from barycenter sweeps, keeping the order with the fewest
//     crossings.
//   - Each node then moves toward the middle of its neighbors, keeping its column's order and the
//     row gap (isotonic regression, so the column stays as close as it can to where it wants to be).
// Dependencies on tasks outside the graph are left out; a cycle (which the controller should never
// send) is broken where it is found.

import { r1 } from './format.ts';

export const NODE_W = 172;
export const NODE_H = 46;
const COL_GAP = 54;
const ROW_GAP = 20;
const PAD_X = 12;
const PAD_Y = 8;
/** Room right of the last column and under the lowest node, as in the design (a 640 px canvas). */
const PAD_END = 4;
const SWEEPS = 8;
const SETTLE = 6;

export interface DagInput {
  readonly id: string;
  readonly deps: readonly string[];
}

export interface DagNode {
  readonly id: string;
  readonly col: number;
  /** Place in its column, top to bottom. */
  readonly row: number;
  readonly x: number;
  readonly y: number;
}

export interface DagEdge {
  /** `from>to` */
  readonly key: string;
  /** The dependency. */
  readonly from: string;
  /** The task that depends on it. */
  readonly to: string;
  /** SVG path. */
  readonly d: string;
}

export interface DagLayout {
  readonly nodes: readonly DagNode[];
  readonly edges: readonly DagEdge[];
  readonly width: number;
  readonly height: number;
  /** Node ids by column, top to bottom. */
  readonly columns: readonly (readonly string[])[];
}

/** Columns by longest path from a root. */
function layers(items: readonly DagInput[], has: (id: string) => boolean): Map<string, number> {
  const byId = new Map(items.map((t) => [t.id, t]));
  const col = new Map<string, number>();
  const visiting = new Set<string>();
  const visit = (id: string): number => {
    const known = col.get(id);
    if (known !== undefined) return known;
    visiting.add(id);
    let c = 0;
    for (const dep of byId.get(id)?.deps ?? []) {
      if (dep === id || !has(dep) || visiting.has(dep)) continue;
      c = Math.max(c, visit(dep) + 1);
    }
    visiting.delete(id);
    col.set(id, c);
    return c;
  };
  for (const t of items) visit(t.id);
  return col;
}

/** Edge pairs that cross, among edges spanning the same columns. */
export function crossings(edges: readonly (readonly [string, string])[], col: ReadonlyMap<string, number>, pos: ReadonlyMap<string, number>): number {
  let n = 0;
  for (let i = 0; i < edges.length; i++) {
    const [a, b] = edges[i] ?? ['', ''];
    for (let j = i + 1; j < edges.length; j++) {
      const [c, d] = edges[j] ?? ['', ''];
      if (col.get(a) !== col.get(c) || col.get(b) !== col.get(d)) continue;
      if (((pos.get(a) ?? 0) - (pos.get(c) ?? 0)) * ((pos.get(b) ?? 0) - (pos.get(d) ?? 0)) < 0) n++;
    }
  }
  return n;
}

/** The non-decreasing sequence closest to `z` (least squares): pool adjacent violators. */
function isotonic(z: readonly number[]): number[] {
  const blocks: { sum: number; n: number }[] = [];
  for (const v of z) {
    blocks.push({ sum: v, n: 1 });
    for (;;) {
      const last = blocks[blocks.length - 1];
      const prev = blocks[blocks.length - 2];
      if (!last || !prev || prev.sum / prev.n <= last.sum / last.n) break;
      prev.sum += last.sum;
      prev.n += last.n;
      blocks.pop();
    }
  }
  return blocks.flatMap((b) => Array<number>(b.n).fill(b.sum / b.n));
}

export function layoutDag(items: readonly DagInput[]): DagLayout {
  const ids = new Set(items.map((t) => t.id));
  const has = (id: string): boolean => ids.has(id);
  const col = layers(items, has);
  const edges: (readonly [string, string])[] = [];
  const seen = new Set<string>();
  for (const t of items) {
    for (const dep of t.deps) {
      const key = `${dep}>${t.id}`;
      if (!has(dep) || dep === t.id || seen.has(key) || (col.get(dep) ?? 0) >= (col.get(t.id) ?? 0)) continue;
      seen.add(key);
      edges.push([dep, t.id]);
    }
  }
  const deps = new Map<string, string[]>();
  const users = new Map<string, string[]>();
  for (const [a, b] of edges) {
    deps.set(b, [...(deps.get(b) ?? []), a]);
    users.set(a, [...(users.get(a) ?? []), b]);
  }

  const ncols = items.length === 0 ? 0 : Math.max(...col.values()) + 1;
  let columns: string[][] = Array.from({ length: ncols }, () => []);
  for (const t of items) columns[col.get(t.id) ?? 0]?.push(t.id);

  // Order within columns: barycenter sweeps, down then up, keeping the best order seen.
  const positions = (cols: readonly (readonly string[])[]): Map<string, number> =>
    new Map(cols.flatMap((c) => c.map((id, i) => [id, i] as const)));
  let best = columns.map((c) => [...c]);
  let bestCross = crossings(edges, col, positions(best));
  for (let sweep = 0; sweep < SWEEPS && bestCross > 0; sweep++) {
    const down = sweep % 2 === 0;
    const pos = positions(columns);
    const order = down ? columns.map((_, i) => i) : columns.map((_, i) => ncols - 1 - i);
    for (const c of order) {
      const column = columns[c] ?? [];
      const bary = new Map<string, number>();
      column.forEach((id, i) => {
        const near = (down ? deps.get(id) : users.get(id)) ?? [];
        bary.set(id, near.length > 0 ? near.reduce((s, n) => s + (pos.get(n) ?? 0), 0) / near.length : i);
      });
      column.sort((a, b) => (bary.get(a) ?? 0) - (bary.get(b) ?? 0));
      column.forEach((id, i) => pos.set(id, i));
    }
    const cross = crossings(edges, col, pos);
    if (cross < bestCross) {
      bestCross = cross;
      best = columns.map((c) => [...c]);
    }
  }
  columns = best;

  // Heights: start packed from the top, then let each node settle toward its neighbors.
  const pitch = NODE_H + ROW_GAP;
  const y = new Map<string, number>();
  for (const c of columns) c.forEach((id, i) => y.set(id, PAD_Y + i * pitch));
  for (let round = 0; round < SETTLE; round++) {
    const order = round % 2 === 0 ? columns : [...columns].reverse();
    for (const column of order) {
      const want = column.map((id) => {
        const near = [...(deps.get(id) ?? []), ...(users.get(id) ?? [])];
        return near.length > 0 ? near.reduce((s, n) => s + (y.get(n) ?? 0), 0) / near.length : (y.get(id) ?? 0);
      });
      const fitted = isotonic(want.map((w, i) => w - i * pitch)).map((v, i) => v + i * pitch);
      column.forEach((id, i) => y.set(id, fitted[i] ?? 0));
    }
  }
  const top = Math.min(...y.values());
  for (const [id, v] of y) y.set(id, Math.round(v - top + PAD_Y));

  const nodes: DagNode[] = columns.flatMap((c, ci) =>
    c.map((id, row) => ({ id, col: ci, row, x: PAD_X + ci * (NODE_W + COL_GAP), y: y.get(id) ?? PAD_Y })),
  );
  const at = new Map(nodes.map((n) => [n.id, n]));
  const paths: DagEdge[] = edges.map(([from, to]) => {
    const a = at.get(from);
    const b = at.get(to);
    const x1 = (a?.x ?? 0) + NODE_W;
    const y1 = (a?.y ?? 0) + NODE_H / 2;
    const x2 = b?.x ?? 0;
    const y2 = (b?.y ?? 0) + NODE_H / 2;
    const mx = r1((x1 + x2) / 2);
    return { key: `${from}>${to}`, from, to, d: `M${x1} ${y1} C${mx} ${y1} ${mx} ${y2} ${x2} ${y2}` };
  });
  const width = ncols === 0 ? 0 : PAD_X + ncols * NODE_W + (ncols - 1) * COL_GAP + PAD_END;
  const height = nodes.length === 0 ? 0 : Math.max(...nodes.map((n) => n.y)) + NODE_H + PAD_END;
  return { nodes, edges: paths, width, height, columns };
}

/** A cluster's tasks, for a lane of the all-clusters graph. */
export interface DagGroup {
  readonly cluster: string;
  readonly items: readonly DagInput[];
}

/** One cluster's band in the layered all-clusters drawing. */
export interface DagLane {
  readonly cluster: string;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/** The all-clusters layout: a band per cluster, stacked top to bottom. */
export interface LaneLayout extends DagLayout {
  readonly lanes: readonly DagLane[];
}

const LANE_HEAD = 32;
const LANE_GAP = 22;
const LANE_MIN_W = 280;

/**
 * Lays each cluster out on its own (see [`layoutDag`]) and stacks the clusters as horizontal
 * lanes, each with room for its name. Dependencies between clusters are drawn as edges between
 * the lanes. The cluster order is the order given.
 */
export function layoutLanes(groups: readonly DagGroup[]): LaneLayout {
  const filled = groups.filter((g) => g.items.length > 0);
  const nodes: DagNode[] = [];
  const edges: DagEdge[] = [];
  const lanes: DagLane[] = [];
  const at = new Map<string, DagNode>();
  const clusterOf = new Map<string, string>();
  let top = 0;
  for (const group of filled) {
    const inner = layoutDag(group.items);
    const lane: DagLane = {
      cluster: group.cluster,
      x: 0,
      y: top,
      width: Math.max(inner.width, LANE_MIN_W),
      height: LANE_HEAD + inner.height,
    };
    lanes.push(lane);
    for (const n of inner.nodes) {
      const placed = { ...n, y: n.y + top + LANE_HEAD };
      nodes.push(placed);
      at.set(n.id, placed);
      clusterOf.set(n.id, group.cluster);
    }
    edges.push(...inner.edges);
    top += lane.height + LANE_GAP;
  }
  const seen = new Set(edges.map((e) => e.key));
  for (const group of filled) {
    for (const t of group.items) {
      for (const dep of t.deps) {
        const key = `${dep}>${t.id}`;
        if (dep === t.id || seen.has(key) || clusterOf.get(dep) === group.cluster) continue;
        const a = at.get(dep);
        const b = at.get(t.id);
        if (!a || !b) continue;
        seen.add(key);
        const x1 = a.x + NODE_W;
        const y1 = a.y + NODE_H / 2;
        const x2 = b.x;
        const y2 = b.y + NODE_H / 2;
        const mx = r1((x1 + x2) / 2);
        edges.push({ key, from: dep, to: t.id, d: `M${x1} ${y1} C${mx} ${y1} ${mx} ${y2} ${x2} ${y2}` });
      }
    }
  }
  const width = lanes.length === 0 ? 0 : Math.max(...lanes.map((l) => l.width));
  const height = lanes.length === 0 ? 0 : top - LANE_GAP;
  return { nodes, edges, width, height, columns: [], lanes };
}

export type Direction = 'up' | 'down' | 'left' | 'right';

/** The node an arrow key moves to from `id`: along the column, or to the nearest one beside it. */
export function neighbor(layout: DagLayout, id: string, dir: Direction): string | null {
  const node = layout.nodes.find((n) => n.id === id);
  if (!node) return layout.nodes[0]?.id ?? null;
  // The lane layout has no shared columns: move by geometry instead.
  if (layout.columns.length === 0) {
    const others = layout.nodes.filter((n) => n.id !== id);
    if (dir === 'up') return others.filter((n) => n.x === node.x && n.y < node.y).sort((a, b) => b.y - a.y)[0]?.id ?? null;
    if (dir === 'down') return others.filter((n) => n.x === node.x && n.y > node.y).sort((a, b) => a.y - b.y)[0]?.id ?? null;
    const side = others
      .filter((n) => (dir === 'left' ? n.x < node.x : n.x > node.x))
      .sort((a, b) => Math.abs(a.x - node.x) - Math.abs(b.x - node.x) || Math.abs(a.y - node.y) - Math.abs(b.y - node.y));
    return side[0]?.id ?? null;
  }
  const column = layout.columns[node.col] ?? [];
  if (dir === 'up') return column[node.row - 1] ?? null;
  if (dir === 'down') return column[node.row + 1] ?? null;
  const step = dir === 'left' ? -1 : 1;
  for (let c = node.col + step; c >= 0 && c < layout.columns.length; c += step) {
    const near = layout.nodes
      .filter((n) => n.col === c)
      .sort((a, b) => Math.abs(a.y - node.y) - Math.abs(b.y - node.y) || a.y - b.y)[0];
    if (near) return near.id;
  }
  return null;
}
