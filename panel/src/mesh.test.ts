import { describe, expect, it } from 'vitest';
import { DENSE_ABOVE, MASTER_NAMES, MAX_FILL, MIN_WIDTH, WIDE_FROM, allLabels, fitText, layoutMesh, textWidth } from './mesh.ts';
import type { BandSpec, Box, MeshLayout } from './mesh.ts';
import { scaleCounts } from './mesh-sim.ts';
import { DEMO } from './test/fixtures.ts';

/** The sample run's nine clusters, scaled to `total` agents. */
function demoBands(total: number): BandSpec[] {
  const sizes = scaleCounts(
    DEMO.clusters.map((c) => c.n),
    total,
  );
  return DEMO.clusters.map((c, i) => ({ id: c.id, name: c.name, master: c.master, n: sizes[i] ?? 0 }));
}

/** Twenty clusters with long names, for the crowded cases. */
function manyBands(total: number): BandSpec[] {
  const sizes = scaleCounts(
    Array.from({ length: 20 }, (_, i) => 5 + (i % 7)),
    total,
  );
  return sizes.map((n, i) => ({ id: `c${i}`, name: `Very long cluster name number ${i + 1}`, master: i % 5, n }));
}

const WORKERS_8 = ['w-01', 'w-02', 'w-03', 'w-04', 'w-05', 'w-06', 'w-07', 'w-08'];
const overlap = (a: Box, b: Box): boolean => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
const inside = (a: Box, w: number, h: number): boolean => a.x >= 0 && a.y >= 0 && a.x + a.w <= w && a.y + a.h <= h;

/** Everything the layout promises, at any size: the messages name what broke. */
function problems(l: MeshLayout): string[] {
  const out: string[] = [];
  const labels = allLabels(l);
  for (const lb of labels) if (!inside(lb.box, l.width, l.height)) out.push(`label "${lb.text}" leaves the drawing`);
  for (let i = 0; i < labels.length; i++) {
    for (let j = i + 1; j < labels.length; j++) {
      const a = labels[i];
      const b = labels[j];
      if (a && b && overlap(a.box, b.box)) out.push(`labels "${a.text}" and "${b.text}" overlap`);
    }
  }
  let prevBottom = 0;
  for (const b of l.bands) {
    if (b.rect.y < prevBottom - 0.01) out.push(`band ${b.id} overlaps the one above`);
    prevBottom = b.rect.y + b.rect.h;
    if (b.rect.x < l.x0 - 0.01 || b.rect.x + b.rect.w > l.x1 + 0.01) out.push(`band ${b.id} leaves the agents' column`);
    if (b.name.box.x < l.x1 && b.name.box.y < b.rect.y - 0.01) out.push(`band ${b.id}'s name sits above its band`);
    for (const p of b.slots) {
      if (p.x - l.r < l.x0 || p.x + l.r > l.x1) out.push(`a neuron of ${b.id} leaves the column`);
      if (p.y - l.r < b.rect.y || p.y + l.r > b.rect.y + b.rect.h) out.push(`a neuron of ${b.id} leaves its band`);
    }
    for (let i = 1; i < b.slots.length; i++) {
      const p = b.slots[i];
      const q = b.slots[i - 1];
      if (p && q && Math.hypot(p.x - q.x, p.y - q.y) < 2 * l.r) out.push(`neurons of ${b.id} overlap`);
    }
  }
  if (prevBottom > l.height) out.push('the bands leave the drawing');
  const nodes = [l.overseer, ...l.masters];
  for (const n of nodes) if (n.x - n.r < 0 || n.y - n.r < 0 || n.y + n.r > l.height) out.push(`node ${n.label.text} leaves the drawing`);
  for (const w of [...l.workers, l.gate]) {
    if (w.x + w.size / 2 > l.width || w.y - w.size / 2 < 0 || w.y + w.size / 2 > l.height) out.push(`worker ${w.name} leaves the drawing`);
  }
  for (let i = 1; i < l.workers.length; i++) {
    const a = l.workers[i - 1];
    const b = l.workers[i];
    if (a && b && b.y - a.y < (a.size + b.size) / 2) out.push(`workers ${a.name} and ${b.name} overlap`);
  }
  const last = l.workers[l.workers.length - 1];
  if (last && l.gate.y - last.y < (last.size + l.gate.size) / 2) out.push('the last worker overlaps the gate');
  return out;
}

const WIDTHS = [280, 313, 375, 480, 559, 560, 700, 1000, 1400];
const SIZES = [16, 64, 128, 256];

describe('mesh layout', () => {
  for (const total of SIZES) {
    it(`reads well with ${total} agents at every width: no label collides, nothing leaves its place`, () => {
      for (const width of WIDTHS) {
        for (const workers of [['control'], WORKERS_8]) {
          const l = layoutMesh(width, demoBands(total), workers);
          expect(problems(l), `${total} agents at ${width} px`).toEqual([]);
          expect(l.bands.reduce((sum, b) => sum + b.slots.length, 0)).toBe(total);
          expect(l.dense).toBe(total > DENSE_ABOVE);
          expect(l.wide).toBe(width >= WIDE_FROM);
          expect(l.width).toBe(width);
        }
      }
    });
  }

  it('stays legible with twenty long-named clusters and thirty workers', () => {
    const workers = Array.from({ length: 30 }, (_, i) => `worker-machine-${i + 1}`);
    for (const width of WIDTHS) {
      for (const total of SIZES) {
        const l = layoutMesh(width, manyBands(total), workers);
        expect(problems(l), `${total} agents at ${width} px`).toEqual([]);
      }
    }
    const l = layoutMesh(1000, manyBands(64), workers);
    // Too many to label each: the nodes stay, small, and the names go to the summary.
    expect(l.workers.every((w) => w.label === null && w.size <= 14)).toBe(true);
    expect(l.bands[0]?.name.text.endsWith('…')).toBe(true);
  });

  it('has checks that do catch a broken layout', () => {
    const l = layoutMesh(700, demoBands(64), WORKERS_8);
    const [a, b] = l.bands;
    if (!a || !b) throw new Error('no bands');
    const moved: MeshLayout = { ...l, bands: [{ ...b, name: { ...b.name, box: a.name.box } }, a, ...l.bands.slice(2)] };
    expect(problems(moved).join('\n')).toMatch(/overlap/);
    const out: MeshLayout = { ...l, width: 100 };
    expect(problems(out).join('\n')).toMatch(/leaves/);
  });

  it('spreads a small team over its band, never closer than a large one and never out of it', () => {
    const l = layoutMesh(1400, [{ id: 'a', name: 'A', master: 2, n: 4 }, { id: 'b', name: 'B', master: 2, n: 12 }], ['control']);
    for (const b of l.bands) {
      const apart = (b.slots[1]?.x ?? 0) - (b.slots[0]?.x ?? 0);
      expect(apart).toBeGreaterThan(l.s);
      expect(apart).toBeLessThanOrEqual(l.s * 2.2 + 0.2);
    }
    expect(problems(l)).toEqual([]);
  });

  it('copes with one cluster, an empty cluster, no agents and a tiny container', () => {
    for (const width of [100, MIN_WIDTH, 900]) {
      const l = layoutMesh(width, [{ id: 'a', name: 'A', master: 2, n: 0 }], ['control']);
      expect(problems(l)).toEqual([]);
      expect(l.width).toBe(Math.max(MIN_WIDTH, width));
    }
    const one = layoutMesh(900, [{ id: 'a', name: 'Alone', master: 9, n: 3 }], ['w-01']);
    expect(problems(one)).toEqual([]);
    expect(one.bands[0]?.slots).toHaveLength(3);
    expect(layoutMesh(900, [], ['control']).bands).toEqual([]);
  });

  it('fills a taller card: the bands spread over the height and keep their own boxes, up to a cap', () => {
    const bands = [{ id: 'b', name: 'Build', master: 2, n: 6 }];
    for (const width of [340, 1000]) {
      const natural = layoutMesh(width, bands, WORKERS_8);
      const tall = layoutMesh(width, bands, WORKERS_8, natural.height + 300);
      expect(tall.height).toBe(natural.height + 300);
      expect(problems(tall)).toEqual([]);
      const last = (l: MeshLayout): number => l.masters[MASTER_NAMES.length - 1]?.y ?? 0;
      expect(last(tall)).toBeGreaterThan(last(natural));
      expect(tall.gate.y).toBeGreaterThan(natural.gate.y);
      // A lone band keeps the height its neurons need and moves to the middle of the core.
      expect(tall.bands[0]?.rect.h).toBe(natural.bands[0]?.rect.h);
      expect(tall.bands[0]?.rect.y ?? 0).toBeGreaterThan(natural.bands[0]?.rect.y ?? -1);
      // Less than it needs, or nothing, changes nothing; past the cap it stops growing.
      expect(layoutMesh(width, bands, WORKERS_8, natural.height - 50)).toEqual(natural);
      expect(layoutMesh(width, bands, WORKERS_8, Number.NaN)).toEqual(natural);
      expect(layoutMesh(width, bands, WORKERS_8, 10_000).height).toBe(Math.max(natural.height, MAX_FILL));
    }
  });

  it('spreads several bands apart in a tall card instead of stretching their boxes', () => {
    const bands = [
      { id: 'arch', name: 'Architecture', master: 2, n: 17 },
      { id: 'research', name: 'Research', master: 1, n: 48 },
    ];
    for (const width of [340, 710, 1000]) {
      const natural = layoutMesh(width, bands, ['w-01', 'w-02']);
      const tall = layoutMesh(width, bands, ['w-01', 'w-02'], natural.height + 500);
      expect(tall.height).toBe(natural.height + 500);
      expect(problems(tall), `${width} px`).toEqual([]);
      // Every band stays as tall as its neurons need...
      expect(tall.bands.map((b) => b.rect.h)).toEqual(natural.bands.map((b) => b.rect.h));
      // ...and the spare height goes around them: half a gap above the first and under the last,
      // and a whole one between.
      const first = tall.bands[0];
      const last = tall.bands[1];
      const above = (first?.rect.y ?? 0) - (natural.bands[0]?.rect.y ?? 0);
      expect(above).toBeGreaterThan(100);
      const end = (b: typeof last): number => (b?.rect.y ?? 0) + (b?.rect.h ?? 0);
      expect((last?.rect.y ?? 0) - end(first)).toBeGreaterThan(1.9 * above);
    }
  });

  it('shrinks neurons as agents grow, and makes them smaller still once dense', () => {
    const r = (n: number): number => layoutMesh(700, demoBands(n), WORKERS_8).r;
    expect(r(16)).toBeGreaterThanOrEqual(r(64));
    expect(r(64)).toBeGreaterThanOrEqual(r(128));
    expect(r(256)).toBeLessThan(r(128));
    expect(r(256)).toBeLessThanOrEqual(4.5);
  });

  it('lays out wide as the design: overseer, masters, bands with labels on the right, workers, gate', () => {
    const l = layoutMesh(1000, demoBands(64), WORKERS_8);
    expect(l.overseerInside).toBe(true);
    expect(l.overseer.label.text).toBe('Overseer');
    expect(l.masters.map((m) => m.label.text)).toEqual([...MASTER_NAMES]);
    // Left to right.
    expect(l.overseer.x).toBeLessThan(l.masters[0]?.x ?? 0);
    expect(l.masters[0]?.x ?? 0).toBeLessThan(l.x0);
    const band = l.bands[1];
    expect(band?.name).toMatchObject({ text: 'Storefront', anchor: 'start' });
    expect(band?.name.x).toBeGreaterThan(l.x1);
    expect(band?.count.text).toBe(`${band?.slots.length ?? 0} agents`);
    expect(l.workers[0]?.x ?? 0).toBeGreaterThan(band?.name.box.x ?? 0);
    expect(l.gate.y).toBeGreaterThan(l.workers[7]?.y ?? 0);
    expect(l.captions.map((c) => c.text)).toEqual(['masters', 'agents, by cluster', 'workers']);
    // Masters spread top to bottom.
    const ys = l.masters.map((m) => m.y);
    expect([...ys].sort((a, b) => a - b)).toEqual(ys);
  });

  it('puts band labels above their bands when narrow, the count on the right', () => {
    const l = layoutMesh(340, demoBands(64), WORKERS_8);
    expect(l.wide).toBe(false);
    expect(l.overseerInside).toBe(false);
    expect(l.captions).toEqual([]);
    const band = l.bands[2];
    expect(band?.name.anchor).toBe('start');
    expect(band?.count).toMatchObject({ anchor: 'end', text: String(band?.slots.length ?? 0) });
    expect(band?.name.box.y ?? 0).toBeLessThan(band?.slots[0]?.y ?? 0);
  });

  it('keeps every agent of a band in one place while other bands change', () => {
    const before = layoutMesh(700, demoBands(64), WORKERS_8);
    const specs = demoBands(64).map((b) => (b.id === 'ops' ? { ...b, n: b.n + 1 } : b));
    const after = layoutMesh(700, specs, WORKERS_8);
    expect(after.bands[0]?.slots).toEqual(before.bands[0]?.slots);
  });
});

describe('text measure', () => {
  it('estimates widths by kind of character, mono by count', () => {
    expect(textWidth('abc', 10, true)).toBeCloseTo(18);
    expect(textWidth('WWW', 10)).toBeGreaterThan(textWidth('iii', 10));
    expect(textWidth('Control panel', 13, false, true)).toBeGreaterThan(textWidth('Control panel', 13));
  });

  it('cuts text short with an ellipsis only when it does not fit', () => {
    expect(fitText('Ops', 100, 12)).toBe('Ops');
    const cut = fitText('Provisioning and billing', 60, 12);
    expect(cut.endsWith('…')).toBe(true);
    expect(textWidth(cut, 12)).toBeLessThanOrEqual(60);
    expect(fitText('Wide', 1, 12)).toBe('W…');
  });
});
