// What the live mesh draws, from whatever the controller sends. With `Overview.mesh`, every agent
// is drawn as itself; without it (older controllers), each cluster's counts are spread over its
// neurons, moving as few neurons as possible when the counts change. Hand-offs come from the
// controller when it records them; otherwise they are derived from one agent's state changing
// between two overviews: queued to thinking is a turn dispatched, thinking to a tool a tool call,
// back again its result, a finished task a hand-off to the merge gate, a pause an escalation.

import type { AgentState, Cluster, HandoffKind, Mesh, MeshHandoff } from './types.ts';

/** A neuron's state: thinking, on a tool, queued, paused, idle (or stopped). */
export type NState = 't' | 'w' | 'q' | 'p' | 'i';

export const NSTATES: readonly NState[] = ['t', 'w', 'q', 'p', 'i'];

export interface Neuron {
  readonly id: string;
  readonly cluster: string;
  readonly state: NState;
  readonly worker: string | null;
  readonly task: string | null;
}

/** The mesh at one moment. */
export interface Frame {
  /** Cluster by cluster, in the overview's order; by id within a cluster. */
  readonly neurons: readonly Neuron[];
  /** The worker column, top to bottom: never empty. */
  readonly workers: readonly string[];
  /** The controller's latest hand-offs, or null when it sends none and they are derived. */
  readonly handoffs: readonly MeshHandoff[] | null;
}

/** A hand-off to draw: a spike along the link it travels. */
export interface Spike {
  readonly kind: HandoffKind;
  readonly agent: string | null;
  readonly master: number | null;
  readonly worker: string | null;
}

/** The worker the column shows when none is known: tools then run in the controller. */
export const CONTROL = 'control';

export function neuronState(s: AgentState): NState {
  switch (s) {
    case 'thinking':
      return 't';
    case 'tool':
      return 'w';
    case 'queued':
      return 'q';
    case 'paused':
      return 'p';
    case 'idle':
    case 'stopped':
      return 'i';
  }
}

const collator = new Intl.Collator('en', { numeric: true });
const byId = (a: { readonly id: string }, b: { readonly id: string }): number => collator.compare(a.id, b.id);

/** The workers a cluster names: "w-03, w-04", or none for "none online". */
export function clusterWorkers(c: Pick<Cluster, 'workers'>): string[] {
  return c.workers
    .split(',')
    .map((w) => w.trim())
    .filter((w) => w !== '' && !/\s/.test(w));
}

/** The worker column: the workers online, then any other an agent names, else the controller. */
function workerColumn(online: readonly string[], neurons: readonly Neuron[]): string[] {
  const names = [...online];
  const extra = new Set<string>();
  for (const n of neurons) if (n.worker !== null && !names.includes(n.worker)) extra.add(n.worker);
  names.push(...Array.from(extra).sort((a, b) => collator.compare(a, b)));
  return names.length > 0 ? names : [CONTROL];
}

/** The frame of the controller's `mesh`: agents of unknown clusters (the center) are left out. */
export function frameFromMesh(clusters: readonly Pick<Cluster, 'id'>[], mesh: Mesh): Frame {
  const groups = new Map<string, Neuron[]>(clusters.map((c) => [c.id, []]));
  for (const a of mesh.agents) {
    groups.get(a.cluster_id)?.push({ id: a.id, cluster: a.cluster_id, state: neuronState(a.state), worker: a.worker, task: a.task });
  }
  const neurons = Array.from(groups.values()).flatMap((g) => g.sort(byId));
  return { neurons, workers: workerColumn(mesh.workers, neurons), handoffs: mesh.handoffs ?? null };
}

// ---- Counts only: spread each cluster's counts over its neurons -------------------------------

type Want = Readonly<Record<NState, number>>;

/** The state a neuron moves to, by preference, when its own is over-represented. */
const NEXT: Readonly<Record<NState, readonly NState[]>> = {
  t: ['w', 'q', 'p', 'i'],
  w: ['t', 'q', 'p', 'i'],
  q: ['t', 'p', 'i', 'w'],
  p: ['q', 't', 'i', 'w'],
  i: ['t', 'q', 'w', 'p'],
};

/** A small deterministic generator (mulberry32), for spreads that stay put between loads. */
export function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function hash(text: string): number {
  let h = 2166136261;
  for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
  return h >>> 0;
}

/**
 * `slots` changed as little as possible to hold `want` of each state: missing slots are added,
 * extra ones dropped from the end, and a state's surplus moves to the states that lack, each neuron
 * to its most natural next state. `start` rotates where the walk begins, so the same neurons do not
 * always move.
 */
export function rebalance(slots: readonly NState[], want: Want, start = 0): NState[] {
  const n = NSTATES.reduce((sum, s) => sum + Math.max(0, Math.floor(want[s])), 0);
  const out: (NState | null)[] = slots.slice(0, n);
  while (out.length < n) out.push(null);
  const have: Record<NState, number> = { t: 0, w: 0, q: 0, p: 0, i: 0 };
  for (const s of out) if (s !== null) have[s]++;
  const lack = (s: NState): number => Math.max(0, Math.floor(want[s])) - have[s];
  // Free the surplus: walk from `start`, freeing neurons of over-represented states.
  for (let k = 0; k < out.length; k++) {
    const j = (start + k) % out.length;
    const s = out[j];
    if (s === undefined || s === null || lack(s) >= 0) continue;
    const to = NEXT[s].find((x) => lack(x) > 0);
    have[s]--;
    if (to === undefined) {
      out[j] = null;
    } else {
      out[j] = to;
      have[to]++;
    }
  }
  // Fill the new or freed neurons with what still lacks.
  for (let j = 0; j < out.length; j++) {
    if (out[j] !== null) continue;
    const to = NSTATES.find((x) => lack(x) > 0) ?? 'q';
    out[j] = to;
    have[to]++;
  }
  return out.filter((s): s is NState => s !== null);
}

/** A cluster's states, spread in a fixed random order (so a band is not sorted by color). */
function initial(c: Cluster, want: Want): NState[] {
  const states: NState[] = [];
  for (const s of NSTATES) for (let k = 0; k < want[s]; k++) states.push(s);
  const next = rng(hash(c.id));
  for (let k = states.length - 1; k > 0; k--) {
    const j = Math.floor(next() * (k + 1));
    const a = states[k];
    const b = states[j];
    if (a !== undefined && b !== undefined) {
      states[k] = b;
      states[j] = a;
    }
  }
  return states;
}

const count = (v: number): number => Math.max(0, Math.floor(v));

/** The frames of a controller that sends only each cluster's counts. */
export class CountFrames {
  readonly #slots = new Map<string, NState[]>();
  #turn = 0;

  frame(clusters: readonly Cluster[]): Frame {
    const neurons: Neuron[] = [];
    const online: string[] = [];
    this.#turn++;
    for (const c of clusters) {
      const want: Want = { t: count(c.t), w: count(c.w), q: count(c.q), p: count(c.p), i: Math.max(0, count(c.n) - count(c.t) - count(c.w) - count(c.q) - count(c.p)) };
      const before = this.#slots.get(c.id);
      const slots = before ? rebalance(before, want, this.#turn * 7) : initial(c, want);
      this.#slots.set(c.id, slots);
      const workers = clusterWorkers(c);
      for (const w of workers) if (!online.includes(w)) online.push(w);
      slots.forEach((state, k) => {
        neurons.push({ id: `${c.id}#${k + 1}`, cluster: c.id, state, worker: workers[k % Math.max(1, workers.length)] ?? null, task: null });
      });
    }
    for (const id of this.#slots.keys()) if (!clusters.some((c) => c.id === id)) this.#slots.delete(id);
    online.sort((a, b) => collator.compare(a, b));
    return { neurons, workers: workerColumn(online, neurons), handoffs: null };
  }
}

// ---- Hand-offs ---------------------------------------------------------------------------------

/** The hand-offs one agent's change implies, as the module comment lists them. */
export function changeSpikes(before: Neuron, after: Neuron): Spike[] {
  const a = before.state;
  const b = after.state;
  const agent = after.id;
  const finished = before.task !== null && after.task !== before.task && (a === 't' || a === 'w');
  if (a === b && !finished) return [];
  const spike = (kind: HandoffKind, worker: string | null = null): Spike => ({ kind, agent, master: null, worker });
  if (b === 'p') return a === 'p' ? [] : [spike('escalate')];
  if (finished) return [spike('finish')];
  if (a === 't' && b === 'w') return [spike('tool', after.worker)];
  if (a === 'w' && (b === 't' || b === 'q')) return [spike('result', before.worker)];
  if (b === 't' && (a === 'q' || a === 'p' || a === 'i')) return [spike('dispatch')];
  return [];
}

/** The hand-offs between two frames of the same agents; new and gone agents fire nothing. */
export function deriveSpikes(before: ReadonlyMap<string, Neuron>, after: readonly Neuron[]): Spike[] {
  const out: Spike[] = [];
  for (const n of after) {
    const b = before.get(n.id);
    if (b) out.push(...changeSpikes(b, n));
  }
  return out;
}

/** The controller's hand-offs newer than `seen`, as spikes, and the newest number seen. */
export function newHandoffs(handoffs: readonly MeshHandoff[], seen: number): { readonly spikes: Spike[]; readonly seen: number } {
  const spikes: Spike[] = [];
  let last = seen;
  for (const h of handoffs) {
    if (h.seq <= seen) continue;
    spikes.push({ kind: h.kind, agent: h.agent, master: h.master, worker: h.worker });
    last = Math.max(last, h.seq);
  }
  return { spikes, seen: last };
}

// ---- Counts -------------------------------------------------------------------------------------

export type Counts = Record<NState, number> & { n: number };

export const emptyCounts = (): Counts => ({ t: 0, w: 0, q: 0, p: 0, i: 0, n: 0 });

/** Agents by state, per cluster, and over all. */
export function countStates(neurons: readonly Neuron[]): { readonly all: Counts; readonly byCluster: ReadonlyMap<string, Counts> } {
  const all = emptyCounts();
  const byCluster = new Map<string, Counts>();
  for (const n of neurons) {
    let c = byCluster.get(n.cluster);
    if (!c) {
      c = emptyCounts();
      byCluster.set(n.cluster, c);
    }
    c[n.state]++;
    c.n++;
    all[n.state]++;
    all.n++;
  }
  return { all, byCluster };
}
