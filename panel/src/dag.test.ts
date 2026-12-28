import { describe, expect, it } from 'vitest';
import { NODE_H, NODE_W, crossings, layoutDag, layoutLanes, neighbor } from './dag.ts';
import type { DagInput, DagLayout } from './dag.ts';
import { TASKS } from './test/demo.ts';

const col = (l: DagLayout, id: string): number => l.nodes.find((n) => n.id === id)?.col ?? -1;

function overlaps(l: DagLayout): boolean {
  return l.nodes.some((a) =>
    l.nodes.some((b) => a !== b && Math.abs(a.x - b.x) < NODE_W && Math.abs(a.y - b.y) < NODE_H),
  );
}

function layoutCrossings(l: DagLayout): number {
  const c = new Map(l.nodes.map((n) => [n.id, n.col]));
  const pos = new Map(l.nodes.map((n) => [n.id, n.row]));
  return crossings(l.edges.map((e) => [e.from, e.to] as const), c, pos);
}

describe('layoutDag', () => {
  it('lays out the sample run as the design: three columns in a 640 px canvas', () => {
    const l = layoutDag(TASKS.tasks);
    expect(l.columns.map((c) => [...c].sort())).toEqual([
      ['T-150', 'T-171', 'T-260'],
      ['T-188', 'T-212', 'T-224', 'T-241'],
      ['T-250', 'T-270'],
    ]);
    expect(l.width).toBe(640);
    expect(l.nodes.map((n) => n.x).filter((x, i, all) => all.indexOf(x) === i)).toEqual([12, 238, 464]);
    expect(l.edges).toHaveLength(8);
    expect(overlaps(l)).toBe(false);
    expect(layoutCrossings(l)).toBe(0);
    expect(Math.min(...l.nodes.map((n) => n.y))).toBe(8);
    expect(l.height).toBe(Math.max(...l.nodes.map((n) => n.y)) + NODE_H + 4);
  });

  it('puts a task one column after its deepest dependency', () => {
    const l = layoutDag([
      { id: 'a', deps: [] },
      { id: 'b', deps: ['a'] },
      { id: 'c', deps: ['a', 'b'] },
      { id: 'd', deps: ['missing'] },
    ]);
    expect(['a', 'b', 'c', 'd'].map((id) => col(l, id))).toEqual([0, 1, 2, 0]);
    expect(l.edges.map((e) => e.key)).toEqual(['a>b', 'a>c', 'b>c']);
  });

  it('draws edges as curves from the right side of a dependency to the left of its task', () => {
    const l = layoutDag([
      { id: 'a', deps: [] },
      { id: 'b', deps: ['a'] },
    ]);
    const [a, b] = l.nodes;
    expect(l.edges[0]?.d).toBe(`M${(a?.x ?? 0) + NODE_W} ${(a?.y ?? 0) + 23} C${(238 + 184) / 2} 31 ${(238 + 184) / 2} 31 ${b?.x ?? 0} ${(b?.y ?? 0) + 23}`);
  });

  it('survives cycles, self-dependencies and an empty graph', () => {
    const l = layoutDag([
      { id: 'a', deps: ['b', 'a'] },
      { id: 'b', deps: ['a'] },
    ]);
    expect(l.nodes).toHaveLength(2);
    expect(l.edges.every((e) => col(l, e.from) < col(l, e.to))).toBe(true);
    expect(layoutDag([])).toEqual({ nodes: [], edges: [], width: 0, height: 0, columns: [] });
  });

  it('orders columns to remove crossings', () => {
    // Given in the order that crosses every edge.
    const items: DagInput[] = [
      { id: 'a', deps: [] },
      { id: 'b', deps: [] },
      { id: 'c', deps: [] },
      { id: 'x', deps: ['c'] },
      { id: 'y', deps: ['b'] },
      { id: 'z', deps: ['a'] },
    ];
    const naive = crossings(
      [['c', 'x'], ['b', 'y'], ['a', 'z']],
      new Map([['a', 0], ['b', 0], ['c', 0], ['x', 1], ['y', 1], ['z', 1]]),
      new Map([['a', 0], ['b', 1], ['c', 2], ['x', 0], ['y', 1], ['z', 2]]),
    );
    expect(naive).toBe(3);
    const l = layoutDag(items);
    expect(layoutCrossings(l)).toBe(0);
    expect(overlaps(l)).toBe(false);
  });

  it('keeps nodes apart in a large graph', () => {
    const items: DagInput[] = Array.from({ length: 120 }, (_, i) => ({
      id: `T-${i}`,
      deps: i < 10 ? [] : [`T-${(i * 7) % i}`, `T-${Math.floor(i / 3)}`],
    }));
    const l = layoutDag(items);
    expect(l.nodes).toHaveLength(120);
    expect(overlaps(l)).toBe(false);
    expect(l.nodes.every((n) => n.y >= 8 && n.y + NODE_H <= l.height)).toBe(true);
  });
});

describe('layoutLanes', () => {
  it('lays each cluster out in its own band, with cross-cluster edges between the bands', () => {
    const l = layoutLanes([
      { cluster: 'Arch', items: [{ id: 'a', deps: [] }, { id: 'b', deps: ['a'] }] },
      { cluster: 'Research', items: [{ id: 'r', deps: [] }, { id: 's', deps: ['r', 'a'] }] },
    ]);
    expect(l.lanes.map((x) => x.cluster)).toEqual(['Arch', 'Research']);
    const [arch, research] = l.lanes;
    expect(arch?.y).toBe(0);
    expect(research?.y).toBeGreaterThan((arch?.y ?? 0) + (arch?.height ?? 0));
    for (const n of l.nodes) {
      const lane = n.id === 'r' || n.id === 's' ? research : arch;
      expect(n.y).toBeGreaterThanOrEqual((lane?.y ?? 0) + 32);
      expect(n.y + NODE_H).toBeLessThanOrEqual((lane?.y ?? 0) + (lane?.height ?? 0));
    }
    expect(l.edges.map((e) => e.key).sort()).toEqual(['a>b', 'a>s', 'r>s']);
    expect(l.width).toBeGreaterThanOrEqual(Math.max(...l.lanes.map((x) => x.width)));
    expect(l.height).toBe((research?.y ?? 0) + (research?.height ?? 0));
    expect(overlaps(l)).toBe(false);
  });

  it('moves by geometry within a lane when there are no shared columns', () => {
    const l = layoutLanes([
      { cluster: 'Arch', items: [{ id: 'a', deps: [] }, { id: 'b', deps: [] }] },
      { cluster: 'Research', items: [{ id: 'r', deps: [] }] },
    ]);
    expect(neighbor(l, 'a', 'down')).toBe('b');
    expect(neighbor(l, 'b', 'up')).toBe('a');
    expect(neighbor(l, 'a', 'up')).toBeNull();
  });
});

describe('neighbor', () => {
  const l = layoutDag(TASKS.tasks);

  it('moves along a column, and to the nearest node beside', () => {
    const first = l.columns[1]?.[0] ?? '';
    const second = l.columns[1]?.[1] ?? '';
    expect(neighbor(l, first, 'down')).toBe(second);
    expect(neighbor(l, second, 'up')).toBe(first);
    expect(neighbor(l, first, 'up')).toBeNull();
    const right = neighbor(l, 'T-188', 'right');
    expect(['T-250', 'T-270']).toContain(right);
    expect(col(l, neighbor(l, 'T-188', 'left') ?? '')).toBe(0);
    expect(neighbor(l, 'T-250', 'right')).toBeNull();
    expect(neighbor(l, 'gone', 'down')).toBe(l.nodes[0]?.id);
  });
});
