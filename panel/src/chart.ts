// Geometry of "Tests passing over the run". At the design's width (560 units) the numbers are the
// mockup's; narrower charts keep one unit per pixel so their labels stay readable, and wider ones
// grow so the labels do not become giant. Pure.

import { r1 } from './format.ts';
import type { Chart } from './types.ts';

export const DESIGN_W = 560;
export const CHART_H = 180;
const MIN_W = 320;
/** Above the design width, at most this many pixels per unit. */
const MAX_SCALE = 1.25;
const X0 = 40;
const RIGHT = 20;
const Y0 = 16;
const Y1 = 150;
/** About this many units between two hour labels. */
const TICK_SPACING = 125;
const STEPS = [1, 2, 4, 6, 12, 24, 48, 96, 168] as const;

export interface BandGeom {
  readonly key: string;
  readonly x: number;
  readonly width: number;
  readonly label: string;
  readonly labelX: number;
}

export interface TickGeom {
  readonly hour: number;
  readonly x: number;
  readonly label: string;
}

export interface ChartGeom {
  readonly width: number;
  readonly height: number;
  readonly x0: number;
  readonly x1: number;
  readonly y0: number;
  readonly y1: number;
  readonly bands: readonly BandGeom[];
  /** The dashed line at the number of tests defined, if any are. */
  readonly defined: { readonly y: number; readonly labelX: number; readonly label: string } | null;
  /** `points` for the polyline and the area polygon; `null` without data. */
  readonly line: string | null;
  readonly area: string | null;
  readonly last: { readonly cx: number; readonly cy: number; readonly label: string; readonly lx: number; readonly ly: number } | null;
  readonly ticks: readonly TickGeom[];
  readonly summary: string;
}

/** The chart's width in units for a container this many pixels wide. */
export function chartWidthFor(px: number): number {
  if (!(px > 0)) return DESIGN_W;
  if (px < DESIGN_W) return Math.max(MIN_W, Math.round(px));
  return Math.max(DESIGN_W, Math.round(px / MAX_SCALE));
}

/** Hours between two labels: the smallest nice step that leaves about `TICK_SPACING` units. */
export function tickStep(hours: number, plotWidth: number): number {
  const count = Math.max(2, Math.round(plotWidth / TICK_SPACING));
  const want = hours / count;
  return STEPS.find((s) => s >= want) ?? STEPS[STEPS.length - 1] ?? 168;
}

export function chartGeometry(c: Chart, width: number = DESIGN_W): ChartGeom {
  const w = Math.max(MIN_W, width);
  const x1 = w - RIGHT;
  const hours = Math.max(c.hours, 1);
  const pts = c.points;
  const maxV = pts.reduce((m, p) => Math.max(m, p[1]), 0);
  const top = c.defined > 0 ? c.defined : Math.max(maxV, 1);
  const px = (h: number): number => r1(X0 + (h / hours) * (x1 - X0));
  const py = (v: number): number => r1(Y1 - (v / top) * (Y1 - Y0));

  const bands = c.bands.map((b, i): BandGeom => {
    const x = px(b.from);
    return {
      key: `${i}:${b.label}`,
      x,
      width: Math.max(0, Math.round(r1(((b.to - b.from) / hours) * (x1 - X0)))),
      label: b.label,
      labelX: x + 6,
    };
  });

  const defined = c.defined > 0 ? { y: Y0, labelX: x1, label: `${c.defined} defined` } : null;

  let line: string | null = null;
  let area: string | null = null;
  let last: ChartGeom['last'] = null;
  const end = pts[pts.length - 1];
  if (end) {
    const coords = pts.map((p) => `${px(p[0])},${py(p[1])}`).join(' ');
    line = coords;
    area = `${X0},${Y1} ${coords} ${px(end[0])},${Y1}`;
    const cx = px(end[0]);
    const cy = py(end[1]);
    last = { cx, cy, label: String(end[1]), lx: cx - 8, ly: r1(cy + 16.6) };
  }

  const step = tickStep(hours, x1 - X0);
  const ticks: TickGeom[] = [];
  for (let h = 0; h < hours; h += step) ticks.push({ hour: h, x: Math.round(px(h)), label: `${h}h` });

  const first = pts.find((p) => p[1] > 0);
  const summary =
    first && end
      ? `Tests passing rose from 0 at hour ${Math.round(first[0])} to ${end[1]} at hour ${Math.round(end[0])}`
      : end
        ? `No tests passing yet after ${Math.round(end[0])} hours`
        : 'No tests have run yet';

  return { width: w, height: CHART_H, x0: X0, x1, y0: Y0, y1: Y1, bands, defined, line, area, last, ticks, summary };
}
