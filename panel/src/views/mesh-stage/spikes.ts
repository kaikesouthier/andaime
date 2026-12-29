// The spikes of the mesh: how many there are, how each kind looks, and where it travels.

import type { Drawing, Point } from '../../mesh.ts';
import type { Spike } from '../../mesh-model.ts';
import type { HandoffKind } from '../../types.ts';
import type { AgentEls } from './neurons.ts';

/** Spikes in flight at most; a busier moment reuses the oldest. */
export const SPIKE_POOL = 64;
/** A push's hand-offs are spread over this long, so they do not all fire at once. */
export const SPREAD_MS = 450;

export const KIND_CLASS: Readonly<Record<HandoffKind, string>> = {
  dispatch: 'mk-d',
  tool: 'mk-t',
  result: 'mk-r',
  finish: 'mk-f',
  escalate: 'mk-e',
  review: 'mk-v',
};

/** Where a hand-off travels: from, to. Where bands stand apart, all goes through their overseers. */
export function ends(sp: Spike, l: Drawing, agents: ReadonlyMap<string, AgentEls>): readonly [Point, Point] | null {
  if (sp.kind === 'review') {
    const m = l.masters[sp.master ?? 0];
    return m && l.overseer ? [l.overseer, m] : null;
  }
  const e = sp.agent === null ? undefined : agents.get(sp.agent);
  if (!e || Number.isNaN(e.x)) return null;
  const a: Point = { x: e.x, y: e.y };
  const hub: Point = { x: e.mx, y: e.my };
  const w: Point = (sp.worker !== null ? l.workers.find((x) => x.name === sp.worker) : undefined) ?? { x: e.wx, y: e.wy };
  switch (sp.kind) {
    case 'dispatch':
      return [hub, a];
    case 'tool':
      return [a, w];
    case 'result':
      return [w, a];
    case 'finish':
      return [a, l.gate ?? hub];
    case 'escalate':
      return [a, l.overseer ?? hub];
  }
}
