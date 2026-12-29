// The layout of every project at once: a band for each, and the workers they share.

import { r1 } from '../format.ts';
import { DENSE_ABOVE, MAX_FILL, MIN_WIDTH, PAD, WIDE_FROM } from './drawing.ts';
import type { BandGeom, Drawing, HubNode, Label } from './drawing.ts';
import { clamp, grid, gridSlots, workerColumn } from './grid.ts';
import type { Grid } from './grid.ts';
import { NARROW_FONTS, WIDE_FONTS, fitText, label, textWidth } from './labels.ts';

export interface ProjectSpec {
  readonly id: string;
  readonly name: string;
  /** Under the name: "34 of 44", "paused". */
  readonly count: string;
  /** Its agents. */
  readonly n: number;
  /** It rests: its agents stand close together, in a slim band. */
  readonly rests: boolean;
}

/** Between two bands at least. */
const BAND_GAP = 8;
/** How much closer the rows of a project that rests stand. */
const CLOSER = 0.6;
/** So many times the least distance the agents of a row stand apart at most, to use the width. */
const APART = 2.2;
/** So much height a named worker takes, wide and narrow. */
const WORKER_SLOT = 60;
const WORKER_SLOT_NARROW = 48;

/**
 * Lays every project out `widthIn` pixels wide: its name and overseer, its agents in a band as tall
 * as the team needs, and the workers at the right. Narrow, a band has its name above its agents.
 */
export function layoutProjects(widthIn: number, specs: readonly ProjectSpec[], workerNames: readonly string[], fillH = 0): Drawing {
  const width = Math.max(MIN_WIDTH, Math.floor(widthIn));
  const wide = width >= WIDE_FROM;
  const f = wide ? { ...WIDE_FONTS, band: 14 } : NARROW_FONTS;
  const total = specs.reduce((sum, b) => sum + Math.max(0, b.n), 0);
  const dense = total > DENSE_ABOVE;

  // ---- Columns, left to right ----
  const side = wide ? PAD : 3;
  const labelW = wide
    ? clamp(Math.max(...specs.map((b) => Math.max(textWidth(b.name, f.band, false, true), textWidth(b.count, f.count, true))), 0), 60, clamp(width * 0.2, 96, 210))
    : 0;
  const hubR = wide ? 13 : 7;
  const xM = side + (wide ? labelW + 16 : 0) + hubR + (wide ? 6 : 3);
  const x0 = xM + hubR + (wide ? clamp(width * 0.07, 24, 110) : 9);
  const wSize = wide ? 40 : 24;
  const wLabelMax = wide ? 72 : 40;
  const wHalf = Math.max(wSize / 2, ...workerNames.map((n) => Math.min(wLabelMax, textWidth(n, f.worker, true)) / 2));
  const xW = width - side - wHalf;
  const x1 = xW - wHalf - (wide ? clamp(width * 0.1, 32, 170) : 14);
  const regionW = x1 - x0;

  // ---- Heights: the largest spacing at which all bands fit ----
  const top = wide ? 4 : 2;
  const captionH = wide ? 24 : 0;
  const target = wide ? clamp(width * 0.42, 340, 620) : clamp(width * 1.5, 380, 620);
  const fill = Number.isFinite(fillH) ? Math.min(Math.max(0, fillH), MAX_FILL) : 0;
  const avail = Math.max(target, fill) - top - PAD - captionH - BAND_GAP * specs.length;
  const labelTop = wide ? 0 : Math.ceil(f.band * 1.3) + 5;
  const minBand = wide ? Math.ceil((f.band + f.count) * 1.25 + 12) : labelTop + 6;
  // As few rows as the width allows, each of them over all of it: a small team stands further apart.
  const team = (b: ProjectSpec, s: number): { readonly g: Grid; readonly s: number; readonly sx: number } => {
    const own = b.rests ? s * CLOSER : s;
    const g = grid(b.n, regionW, own);
    const all = (regionW - own - 6) / Math.max(1, g.cols - 1);
    return { g, s: own, sx: Math.max(own, Math.min(all, s * APART)) };
  };
  const bandH = (b: ProjectSpec, s: number): number => {
    const t = team(b, s);
    return Math.max(minBand, b.n === 0 ? 0 : labelTop + t.g.rows * t.s + 10);
  };
  // A crowd makes the drawing taller rather than its agents too small to see.
  const least = wide ? 14 : 10;
  let s = wide ? clamp(width * 0.032, 26, 44) : 17;
  while (s > least && specs.reduce((sum, b) => sum + bandH(b, s), 0) > avail) s -= 0.5;
  const r = clamp(s * 0.28, 1.8, 8.5);

  const heights = specs.map((b) => bandH(b, s));
  const bandsH = heights.reduce((sum, h) => sum + h + BAND_GAP, 0);
  // The workers say how busy they are: they get the room for it, unless there are very many.
  const workersH = workerNames.length * (wide ? WORKER_SLOT : WORKER_SLOT_NARROW);
  const contentH = Math.max(bandsH, Math.min(workersH, target), workerNames.length * 12, fill - top - PAD - captionH);
  const gap = BAND_GAP + (specs.length > 0 ? (contentH - bandsH) / specs.length : 0);

  const masters: HubNode[] = [];
  const bands: BandGeom[] = [];
  let y = top + gap / 2;
  specs.forEach((b, i) => {
    const n = Math.max(0, b.n);
    const h = heights[i] ?? 0;
    const own = team(b, s);
    const midY = y + labelTop + (h - labelTop) / 2;
    const at = { x: r1(xM), y: r1(n === 0 ? y + h / 2 : midY) };
    let name: Label;
    let count: Label;
    if (wide) {
      name = label(fitText(b.name, labelW, f.band, false, true), side, midY - 3, f.band, 'start', false, true);
      count = label(fitText(b.count, labelW, f.count, true), side, midY + f.count + 4, f.count, 'start', true);
    } else {
      const base = y + f.band + 4;
      // Beside the name, where the fewest links pass.
      const countW = textWidth(b.count, f.count, true);
      name = label(fitText(b.name, regionW - 14 - countW - 8, f.band, false, true), x0 + 7, base, f.band, 'start', false, true);
      count = label(b.count, name.box.x + name.box.w + 8, base, f.count, 'start', true);
    }
    masters.push({ ...at, r: hubR, label: null });
    bands.push({
      id: b.id,
      master: i,
      rect: { x: r1(x0), y: r1(y), w: r1(regionW), h: r1(h) },
      name,
      count,
      slots: gridSlots(own.g, n, x0 + regionW / 2, midY, own.s, own.sx),
    });
    y += h + gap;
  });

  const capY = top + contentH + 18;
  const captions = wide
    ? [
        label('overseers', xM, capY, f.caption, 'middle'),
        label('agents by project', (x0 + x1) / 2, capY, f.caption, 'middle'),
        label('workers', xW, capY, f.caption, 'middle'),
      ]
    : [];
  return {
    width,
    height: Math.ceil(top + contentH + captionH + (wide ? PAD : 2)),
    wide,
    dense,
    x0: r1(x0),
    x1: r1(x1),
    s,
    r: r1(r),
    overseer: null,
    overseerInside: false,
    masters,
    bands,
    workers: workerColumn(workerNames, xW, top, contentH, wSize, wLabelMax, f.worker),
    gate: null,
    captions,
  };
}
