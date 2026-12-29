// A neuron of the mesh: the elements of one agent, and the groups they stand in.

import { s } from '../../dom.ts';
import type { NState } from '../../mesh-model.ts';

export interface AgentEls {
  readonly band: string;
  readonly g: SVGGElement;
  readonly halo: SVGCircleElement;
  readonly dot: SVGCircleElement;
  /** Its hub to the agent. */
  readonly ml: SVGLineElement;
  /** Agent to worker, shown while on a tool. */
  readonly wl: SVGLineElement;
  state: NState | '';
  r: number;
  x: number;
  y: number;
  mx: number;
  my: number;
  wx: number;
  wy: number;
}

/** Where a band's neurons and their links are: groups of its own where bands stand apart. */
export interface Layers {
  readonly neurons: SVGGElement;
  readonly ml: SVGGElement;
  readonly wl: SVGGElement;
}

function hash(text: string): number {
  let v = 2166136261;
  for (let i = 0; i < text.length; i++) v = Math.imul(v ^ text.charCodeAt(i), 16777619);
  return v >>> 0;
}

/** The elements of an agent that is new in the drawing; nothing is placed yet. */
export function newNeuron(id: string, band: string): AgentEls {
  const halo = s('circle', { class: 'ha' });
  const dot = s('circle', { class: 'nu' });
  const g = s('g', { class: 'nr', 'data-agent': id }, halo, dot);
  // Neighbours blink out of step: each neuron starts its cycle at its own point.
  const delay = `-${(hash(id) % 1500) / 1000}s`;
  halo.style.animationDelay = delay;
  dot.style.animationDelay = delay;
  return { band, g, halo, dot, ml: s('line', { class: 'ml' }), wl: s('line', { class: 'wl' }), state: '', r: -1, x: NaN, y: NaN, mx: NaN, my: NaN, wx: NaN, wy: NaN };
}
