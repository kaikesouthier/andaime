// The words in a mesh: how wide they are, how they are cut short, and where they stand.

import { r1 } from '../format.ts';
import type { Drawing, Label } from './drawing.ts';

interface Fonts {
  readonly overseer: number;
  readonly master: number;
  readonly band: number;
  readonly count: number;
  readonly worker: number;
  readonly caption: number;
}

export const WIDE_FONTS: Fonts = { overseer: 12, master: 12, band: 13, count: 11, worker: 11, caption: 11 };
export const NARROW_FONTS: Fonts = { overseer: 11, master: 11, band: 12, count: 10.5, worker: 10, caption: 11 };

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

export function label(text: string, x: number, y: number, size: number, anchor: Label['anchor'], mono = false, bold = false): Label {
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

/** Every label the layout places, for the collision checks. */
export function allLabels(l: Drawing): Label[] {
  return [
    ...[l.overseer, ...l.masters, ...l.workers, l.gate].flatMap((node) => (node?.label ? [node.label] : [])),
    ...l.bands.flatMap((b) => [b.name, b.count]),
    ...l.captions,
  ];
}
