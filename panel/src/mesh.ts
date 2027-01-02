// Geometry of the live mesh, "Cortex" (the design canvas's artboard A): a layered network read left
// to right, the way work travels. The overseer, the five masters, the agents as neurons in one band
// per cluster (its name and count on the right), then the workers and the merge gate.
//
// One unit is one CSS pixel: the view lays the mesh out for the width it has, so text keeps its size
// from a phone to a wide screen. Labels are measured with an estimate of the font's widths, cut
// short with an ellipsis where they would not fit, and placed so that none overlaps another or
// leaves the drawing; `mesh.test.ts` checks that at every size. Pure: the view only turns these
// numbers into SVG attributes.
//
// `layoutProjects` lays out every project at once: a band per project with its overseer and its name
// to the left, and the workers, which they all share, once.

import { plural, r1 } from './format.ts';
import { DENSE_ABOVE, FEW, MAX_FILL, MIN_WIDTH, PAD, WIDE_FROM } from './mesh/drawing.ts';
import type { BandGeom, CoreNode, Drawing, Label, WorkerGeom } from './mesh/drawing.ts';
import { APART, clamp, grid, gridSlots, workerColumn } from './mesh/grid.ts';
import { NARROW_FONTS, WIDE_FONTS, fitText, label, textWidth } from './mesh/labels.ts';

export { CROWD_ABOVE, DENSE_ABOVE, FEW, MAX_FILL, MIN_WIDTH, WIDE_FROM } from './mesh/drawing.ts';
export type { BandGeom, Box, CoreNode, Drawing, HubNode, Label, Point, WorkerGeom } from './mesh/drawing.ts';
export { allLabels, fitText, textWidth } from './mesh/labels.ts';
export { layoutProjects } from './mesh/projects.ts';
export type { ProjectSpec } from './mesh/projects.ts';

export const MASTER_NAMES = ['Plan', 'Research', 'Build', 'Audit', 'Dispatch'] as const;

export interface BandSpec {
  readonly id: string;
  readonly name: string;
  /** Index into the five masters. */
  readonly master: number;
  /** Agents in the band. */
  readonly n: number;
}

export interface MeshLayout extends Drawing {
  readonly overseer: CoreNode;
  readonly masters: readonly CoreNode[];
  readonly gate: WorkerGeom;
}

/**
 * Lays the mesh out `widthIn` pixels wide. Its height follows from the width and the agents;
 * `fillH`, when larger, is the height to fill instead (the card is stretched to its neighbours'
 * height): the bands, the masters and the workers spread over it.
 */
export function layoutMesh(widthIn: number, specs: readonly BandSpec[], workerNames: readonly string[], fillH = 0): MeshLayout {
  const width = Math.max(MIN_WIDTH, Math.floor(widthIn));
  const wide = width >= WIDE_FROM;
  const f = wide ? WIDE_FONTS : NARROW_FONTS;
  const total = specs.reduce((sum, b) => sum + Math.max(0, b.n), 0);
  const dense = total > DENSE_ABOVE;

  // ---- Columns, left to right ----
  const oR = wide ? 30 : 18;
  const oText = textWidth('Overseer', f.overseer, false, true);
  const oHalf = wide ? oR + 8 : Math.max(oR + 4, oText / 2);
  const xO = PAD + oHalf;
  const mR = wide ? 14 : 10;
  const mHalf = Math.max(mR, ...MASTER_NAMES.map((m) => textWidth(m, f.master) / 2));
  const xM = xO + oHalf + (wide ? clamp(width * 0.05, 24, 80) : 8) + mHalf;
  const x0 = xM + mHalf + (wide ? 20 : 10);

  const wSize = wide ? 40 : 26;
  const wLabelMax = wide ? 72 : 46;
  const wText = Math.max(
    textWidth('gate', f.worker, true),
    ...workerNames.map((n) => Math.min(wLabelMax, textWidth(n, f.worker, true))),
  );
  const wHalf = Math.max(wSize / 2, wText / 2);
  const xW = width - PAD - wHalf;

  const countText = (n: number): string => (wide ? plural(n, 'agent') : String(n));
  const labelW = wide
    ? clamp(
        Math.max(...specs.map((b) => Math.max(textWidth(b.name, f.band, false, true), textWidth(countText(b.n), f.count, true))), 0),
        40,
        140,
      )
    : 0;
  const x1 = wide ? xW - wHalf - 16 - labelW - 12 : xW - wHalf - 10;
  const regionW = x1 - x0;

  // ---- Heights: the largest spacing that fits the target height, at least the core's ----
  const top = PAD + 2;
  const captionH = wide ? 24 : 0;
  const target = wide ? clamp(width * 0.6, 320, 560) : clamp(width * 1.25, 340, 560);
  const fill = Number.isFinite(fillH) ? Math.min(Math.max(0, fillH), MAX_FILL) : 0;
  const avail = Math.max(target, fill) - top - PAD - captionH;
  const labelTop = wide ? 0 : Math.ceil(f.band * 1.3) + 4;
  const minBand = wide ? Math.ceil((f.band + f.count) * 1.25 + 8) : 0;
  const bandH = (n: number, s: number): number => {
    const g = grid(n, regionW, s);
    return Math.max(minBand, labelTop + Math.max(1, g.rows) * s + 6);
  };
  // Few agents have the room to be seen as such: larger, and further apart.
  const few = wide && total <= FEW;
  const sMax = few ? 44 : wide ? 30 : 18;
  const sMin = 7;
  let s = sMax;
  while (s > sMin && specs.reduce((sum, b) => sum + bandH(b.n, s), 0) > avail) s -= 0.5;
  const r = dense ? clamp(s * 0.27, 1.8, 4.5) : clamp(s * 0.28, 2.2, few ? 11 : 7);

  const heights = specs.map((b) => bandH(b.n, s));
  const bandsH = heights.reduce((sum, h) => sum + h, 0);
  const masterSlot = 2 * mR + f.master * 1.3 + 8;
  const wLabelH = f.worker * 1.3;
  const gateSlot = wSize + wLabelH + 10;
  const k = Math.max(1, workerNames.length);
  const contentH = Math.max(bandsH, 5 * masterSlot, k * 12 + gateSlot, fill - top - PAD - captionH);
  // Spare height spreads the bands over the core (as gaps between them, or around a lone band).
  // A band stays as tall as its neurons need: stretching its box would leave a sparse cluster
  // floating in a tall empty rectangle when the card is much taller than the drawing.
  const spare = contentH - bandsH;
  const gap = specs.length > 0 ? Math.max(0, spare) / specs.length : 0;
  const start = top + gap / 2;

  // ---- Bands ----
  const bands: BandGeom[] = [];
  let y = start;
  specs.forEach((b, i) => {
    const n = Math.max(0, b.n);
    const h = heights[i] ?? 0;
    const g = grid(n, regionW, s);
    const midY = y + labelTop + (h - labelTop) / 2;
    // A small team stands further apart, so that the links to it and from it do not run into one.
    const sx = clamp((regionW - s - 6) / Math.max(1, g.cols - 1), s, s * APART);
    const slots = gridSlots(g, n, x0 + regionW / 2, midY, s, sx);
    let name: Label;
    let count: Label;
    if (wide) {
      const lx = x1 + 12;
      name = label(fitText(b.name, labelW, f.band, false, true), lx, midY - 3, f.band, 'start', false, true);
      count = label(countText(n), lx, midY + f.count + 3, f.count, 'start', true);
    } else {
      const base = y + 2 + f.band + 1;
      count = label(countText(n), x1 - 6, base, f.count, 'end', true);
      const room = regionW - 12 - count.box.w - 8;
      name = label(fitText(b.name, room, f.band, false, true), x0 + 6, base, f.band, 'start', false, true);
    }
    bands.push({ id: b.id, master: b.master, rect: { x: r1(x0), y: r1(y + 2), w: r1(regionW), h: r1(h - 4) }, name, count, slots });
    y += h + gap;
  });

  // ---- The core: the overseer and the masters, spread over the content's height ----
  const masters = MASTER_NAMES.map((name, i): CoreNode => {
    const my = top + (contentH * (i + 0.5)) / 5 - (f.master * 1.3) / 2;
    return { x: r1(xM), y: r1(my), r: mR, label: label(name, xM, my + mR + f.master + 2, f.master, 'middle') };
  });
  const oy = wide ? top + contentH / 2 : top + contentH / 2 - (f.overseer * 1.3) / 2;
  const overseer: CoreNode = {
    x: r1(xO),
    y: r1(oy),
    r: oR,
    label: wide
      ? label('Overseer', xO, oy + f.overseer * 0.36, f.overseer, 'middle', false, true)
      : label('Overseer', xO, oy + oR + f.overseer + 3, f.overseer, 'middle', false, true),
  };

  // ---- Workers, then the merge gate at the bottom ----
  const workers = workerColumn(workerNames, xW, top, contentH - gateSlot, wSize, wLabelMax, f.worker);
  const gy = top + contentH - gateSlot + 4 + wSize / 2;
  const gate: WorkerGeom = {
    name: 'gate',
    x: r1(xW),
    y: r1(gy),
    size: wSize,
    label: label('gate', xW, gy + wSize / 2 + f.worker + 2, f.worker, 'middle', true),
  };

  const height = Math.ceil(top + contentH + captionH + PAD);
  const capY = top + contentH + 18;
  const captions = wide
    ? [
        label('masters', xM, capY, f.caption, 'middle'),
        label('agents, by cluster', (x0 + x1) / 2, capY, f.caption, 'middle'),
        label('workers', xW, capY, f.caption, 'middle'),
      ]
    : [];

  return {
    width,
    height,
    wide,
    dense,
    x0: r1(x0),
    x1: r1(x1),
    s,
    r: r1(r),
    overseer,
    overseerInside: wide,
    masters,
    bands,
    workers,
    gate,
    captions,
  };
}
