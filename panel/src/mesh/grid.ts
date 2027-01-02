// Neurons in the grid of their band, and the workers in their column.

import { r1 } from '../format.ts';
import type { Point, WorkerGeom } from './drawing.ts';
import { fitText, label } from './labels.ts';

export const clamp = (v: number, lo: number, hi: number): number => Math.min(hi, Math.max(lo, v));

/** So many times the least distance the agents of a row stand apart at most, to use the width. */
export const APART = 2.2;

export interface Grid {
  readonly rows: number;
  readonly cols: number;
}

/** How a band of `n` agents fills `width` pixels at spacing `s`: as few rows as fit, balanced. */
export function grid(n: number, width: number, s: number): Grid {
  if (n <= 0) return { rows: 0, cols: 0 };
  const most = Math.max(1, Math.floor((width - s - 6) / s) + 1);
  const rows = Math.ceil(n / most);
  return { rows, cols: Math.ceil(n / rows) };
}

/** Where a band's `n` agents sit: their grid, centred on `cx`, `cy`; `sx` apart in a row. */
export function gridSlots(g: Grid, n: number, cx: number, cy: number, s: number, sx = s): Point[] {
  const x = cx - (sx * Math.max(0, g.cols - 1)) / 2;
  const y = cy - (s * Math.max(0, g.rows - 1)) / 2;
  return Array.from({ length: n }, (_, j) => ({ x: r1(x + (j % g.cols) * sx), y: r1(y + Math.floor(j / g.cols) * s) }));
}

/** The workers under each other at `x`, spread over `height`; smaller and unnamed when crowded. */
export function workerColumn(names: readonly string[], x: number, top: number, height: number, wSize: number, labelMax: number, font: number): WorkerGeom[] {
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
