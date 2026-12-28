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

export const MASTER_NAMES = ['Plan', 'Research', 'Build', 'Audit', 'Dispatch'] as const;

/** Above this many agents the mesh is dense: smaller neurons, and links only for busy agents. */
export const DENSE_ABOVE = 128;
/** Above this many, the rings of those that think stand still: they are most of what a frame costs. */
export const CROWD_ABOVE = 320;
/** Up to so many agents are drawn large. */
export const FEW = 40;
/** From this width the band labels sit right of their bands; narrower, above them. */
export const WIDE_FROM = 560;
/** Narrower containers scale the drawing down rather than squeeze it further. */
export const MIN_WIDTH = 280;

const PAD = 10;
/** The tallest a stretched mesh is drawn; past it the drawing stays centred in its card. */
export const MAX_FILL = 900;

export interface BandSpec {
  readonly id: string;
  readonly name: string;
  /** Index into the five masters. */
  readonly master: number;
  /** Agents in the band. */
  readonly n: number;
}

export interface Box {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

export interface Point {
  readonly x: number;
  readonly y: number;
}

export interface Label {
  readonly text: string;
  /** The anchor point: `x` per `anchor`, `y` the baseline. */
  readonly x: number;
  readonly y: number;
  readonly size: number;
  readonly anchor: 'start' | 'middle' | 'end';
  readonly mono: boolean;
  /** The space the text takes, as `textWidth` estimates it. */
  readonly box: Box;
}

/** What agents are linked to: a master, or a project's overseer, whose name stands with its band. */
export interface HubNode extends Point {
  readonly r: number;
  readonly label: Label | null;
}

export interface CoreNode extends HubNode {
  readonly label: Label;
}

export interface BandGeom {
  readonly id: string;
  readonly master: number;
  readonly rect: Box;
  readonly name: Label;
  readonly count: Label;
  /** Where the band's agents sit, one point per agent, in order. */
  readonly slots: readonly Point[];
}

export interface WorkerGeom extends Point {
  /** The full name: the label may be cut short. */
  readonly name: string;
  /** The node is a square this wide. */
  readonly size: number;
  /** Null when the column is too crowded to label every worker. */
  readonly label: Label | null;
}

/** What the view draws: one project's mesh, or all of them. */
export interface Drawing {
  readonly width: number;
  readonly height: number;
  /** Band labels beside the bands (wide) or above their agents. */
  readonly wide: boolean;
  /** More than `DENSE_ABOVE` agents. */
  readonly dense: boolean;
  /** The agents' column, left and right edges. */
  readonly x0: number;
  readonly x1: number;
  /** Distance between neighbouring neurons, and a neuron's radius. */
  readonly s: number;
  readonly r: number;
  /** The one overseer in front of the masters; null where each band has its own. */
  readonly overseer: CoreNode | null;
  /** Whether the overseer's label sits inside its node (wide) or under it. */
  readonly overseerInside: boolean;
  /** A band's `master` is its place in this list. */
  readonly masters: readonly HubNode[];
  readonly bands: readonly BandGeom[];
  readonly workers: readonly WorkerGeom[];
  readonly gate: WorkerGeom | null;
  /** "masters", "agents, by cluster", "workers" under the columns; none when narrow. */
  readonly captions: readonly Label[];
}

export interface MeshLayout extends Drawing {
  readonly overseer: CoreNode;
  readonly masters: readonly CoreNode[];
  readonly gate: WorkerGeom;
}

interface Fonts {
  readonly overseer: number;
  readonly master: number;
  readonly band: number;
  readonly count: number;
  readonly worker: number;
  readonly caption: number;
}

const WIDE_FONTS: Fonts = { overseer: 12, master: 12, band: 13, count: 11, worker: 11, caption: 11 };
const NARROW_FONTS: Fonts = { overseer: 11, master: 11, band: 12, count: 10.5, worker: 10, caption: 11 };

const clamp = (v: number, lo: number, hi: number): number => Math.min(hi, Math.max(lo, v));

/**
 * The width of a line of text in Schibsted Grotesk (or JetBrains Mono), estimated on the safe side
 * from classes of characters: narrow, half-narrow, wide, capitals and the rest.
 */
export function textWidth(text: string, size: number, mono = false, bold = false): number {
  if (mono) return Array.from(text).length * 0.6 * size;
  let em = 0;
  for (const ch of text) {
    if (ch === ' ') em += 0.28;
    else if ("ijl.,:;!|'".includes(ch)) em += 0.28;
    else if ('ftrI()[]·-'.includes(ch)) em += 0.42;
    else if ('mwMW'.includes(ch)) em += 0.88;
    else if (ch >= 'A' && ch <= 'Z') em += 0.7;
    else em += 0.58;
  }
  return em * size * (bold ? 1.06 : 1);
}

/** `text`, cut short with an ellipsis to fit `max` pixels. */
export function fitText(text: string, max: number, size: number, mono = false, bold = false): string {
  if (textWidth(text, size, mono, bold) <= max) return text;
  const chars = Array.from(text);
  while (chars.length > 1 && textWidth(`${chars.join('').trimEnd()}…`, size, mono, bold) > max) chars.pop();
  return `${chars.join('').trimEnd()}…`;
}

function label(text: string, x: number, y: number, size: number, anchor: Label['anchor'], mono = false, bold = false): Label {
  const w = textWidth(text, size, mono, bold);
  const left = anchor === 'start' ? x : anchor === 'middle' ? x - w / 2 : x - w;
  return {
    text,
    x: r1(x),
    y: r1(y),
    size,
    anchor,
    mono,
    box: { x: r1(left), y: r1(y - size * 0.8), w: r1(w), h: r1(size * 1.05) },
  };
}

interface Grid {
  readonly rows: number;
  readonly cols: number;
}

/** How a band of `n` agents fills `width` pixels at spacing `s`: as few rows as fit, balanced. */
function grid(n: number, width: number, s: number): Grid {
  if (n <= 0) return { rows: 0, cols: 0 };
  const most = Math.max(1, Math.floor((width - s - 6) / s) + 1);
  const rows = Math.ceil(n / most);
  return { rows, cols: Math.ceil(n / rows) };
}

/** Where a band's `n` agents sit: their grid, centred on `cx`, `cy`; `sx` apart in a row. */
function gridSlots(g: Grid, n: number, cx: number, cy: number, s: number, sx = s): Point[] {
  const x = cx - (sx * Math.max(0, g.cols - 1)) / 2;
  const y = cy - (s * Math.max(0, g.rows - 1)) / 2;
  return Array.from({ length: n }, (_, j) => ({ x: r1(x + (j % g.cols) * sx), y: r1(y + Math.floor(j / g.cols) * s) }));
}

/** The workers under each other at `x`, spread over `height`; smaller and unnamed when crowded. */
function workerColumn(names: readonly string[], x: number, top: number, height: number, wSize: number, labelMax: number, font: number): WorkerGeom[] {
  const labelH = font * 1.3;
  const slot = height / Math.max(1, names.length);
  const labelled = Math.min(wSize, slot - labelH - 12) >= 14;
  const size = labelled ? Math.min(wSize, slot - labelH - 12) : clamp(slot - 4, 4, 14);
  return names.map((name, i) => {
    const y = top + slot * i + (slot - (labelled ? labelH : 0)) / 2;
    return {
      name,
      x: r1(x),
      y: r1(y),
      size: r1(size),
      label: labelled ? label(fitText(name, labelMax, font, true), x, y + size / 2 + font + 2, font, 'middle', true) : null,
    };
  });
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
    const slots = gridSlots(g, n, x0 + regionW / 2, midY, s);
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

// ---- Every project at once ---------------------------------------------------------------------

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

/** Every label the layout places, for the collision checks. */
export function allLabels(l: Drawing): Label[] {
  return [
    ...[l.overseer, ...l.masters, ...l.workers, l.gate].flatMap((node) => (node?.label ? [node.label] : [])),
    ...l.bands.flatMap((b) => [b.name, b.count]),
    ...l.captions,
  ];
}
