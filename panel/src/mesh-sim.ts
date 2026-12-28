// The sample run's mesh (`?demo`): the controller's sample overview has each cluster's counts but no
// agents, so the panel simulates them, as the design prototype does. Each step, agents whose turn is
// up move on: thinking calls a tool (now and then finishes its task or asks the overseer and
// pauses), a tool's result brings it back, a pause ends in the queue, and queued agents get a
// stream while any is free. It yields the controller's `Mesh` shape, hand-offs included, so the
// view draws the demo exactly as it draws a real run. `?demo&agents=64` scales it (16 to 256).

import { clusterWorkers, rng } from './mesh-model.ts';
import type { Cluster, HandoffKind, Mesh, MeshAgent, MeshHandoff } from './types.ts';

export const SIM_MIN = 16;
export const SIM_MAX = 256;
/** How long a step lasts, in milliseconds. */
export const SIM_STEP_MS = 300;
/** Hand-offs kept for the view, which shows each once. */
const KEEP = 128;

/** What the simulation reads of a cluster. */
export type SimCluster = Pick<Cluster, 'id' | 'master' | 'n' | 't' | 'w' | 'q' | 'p' | 'workers'>;

type SimState = 'thinking' | 'tool' | 'queued' | 'paused';

interface SimAgent {
  readonly id: string;
  readonly cluster: string;
  readonly master: number;
  readonly worker: string;
  state: SimState;
  /** The step at which it moves on. */
  until: number;
  /** When it was queued, to serve the longest waiting first. */
  since: number;
  task: number;
}

/** `?agents=`: a number of agents for the sample run, or null to keep its own. */
export function parseSimAgents(v: string | null): number | null {
  if (v === null || !/^\d+$/.test(v)) return null;
  return Math.min(SIM_MAX, Math.max(SIM_MIN, Number(v)));
}

/**
 * `counts` scaled to sum to `total`, by largest remainder; with `floor`, each at least 1 while
 * there is room, so no cluster disappears.
 */
export function scaleCounts(counts: readonly number[], total: number, floor = true): number[] {
  const sum = counts.reduce((a, b) => a + Math.max(0, b), 0);
  if (counts.length === 0) return [];
  if (sum === 0) return counts.map((_, i) => Math.floor(total / counts.length) + (i < total % counts.length ? 1 : 0));
  const exact = counts.map((c) => (Math.max(0, c) * total) / sum);
  const out = exact.map((e) => Math.max(floor && total >= counts.length ? 1 : 0, Math.floor(e)));
  let left = total - out.reduce((a, b) => a + b, 0);
  const order = exact.map((e, i) => [e - Math.floor(e), i] as const).sort((a, b) => b[0] - a[0]);
  for (let k = 0; left > 0; k = (k + 1) % order.length, left--) {
    const i = order[k]?.[1] ?? 0;
    out[i] = (out[i] ?? 0) + 1;
  }
  for (let i = out.length - 1; left < 0; i = (i - 1 + out.length) % out.length) {
    if ((out[i] ?? 0) > 1) {
      out[i] = (out[i] ?? 0) - 1;
      left++;
    }
  }
  return out;
}

/** The simulated clusters' sizes: their own, or scaled to `agents` in all. */
export function simSizes(clusters: readonly SimCluster[], agents: number | null): number[] {
  const given = clusters.map((c) => Math.max(0, c.n));
  return agents === null ? given : scaleCounts(given, agents);
}

/** The simulated run's agents, as `MeshSim` names them: "store-1", "store-2", … */
export function simAgentIds(clusters: readonly SimCluster[], agents: number | null): string[] {
  const sizes = simSizes(clusters, agents);
  return clusters.flatMap((c, i) => Array.from({ length: sizes[i] ?? 0 }, (_, k) => `${c.id}-${k + 1}`));
}

/** The simulated run's workers: the clusters' own, or three made up. */
export function simWorkers(clusters: readonly SimCluster[]): string[] {
  const named = new Set<string>();
  for (const c of clusters) for (const w of clusterWorkers(c)) named.add(w);
  return named.size > 0 ? Array.from(named).sort() : ['w-01', 'w-02', 'w-03'];
}

export interface SimOptions {
  readonly clusters: readonly SimCluster[];
  /** Agents in all; null keeps the clusters' own counts. */
  readonly agents: number | null;
  readonly seed?: number;
}

export class MeshSim {
  readonly #agents: SimAgent[] = [];
  readonly #workers: string[];
  readonly #random: () => number;
  readonly #handoffs: MeshHandoff[] = [];
  /** Model streams: at most this many agents think at once. */
  readonly pool: number;
  #now = 0;
  #seq = 0;
  #task = 100;

  constructor(opts: SimOptions) {
    this.#random = rng(opts.seed ?? 7);
    const { clusters } = opts;
    const sizes = simSizes(clusters, opts.agents);
    this.#workers = simWorkers(clusters);
    const total = sizes.reduce((a, b) => a + b, 0);
    this.pool = Math.max(4, Math.round(total * 0.4));
    let thinking = 0;
    clusters.forEach((c, ci) => {
      const size = sizes[ci] ?? 0;
      const own = clusterWorkers(c);
      const workers = own.length > 0 ? own : this.#workers;
      // Start from the cluster's own mix of states, scaled to its size.
      const mix = scaleCounts([c.t, c.w, c.q, c.p], size, false);
      const states: SimState[] = [];
      (['thinking', 'tool', 'queued', 'paused'] as const).forEach((s, k) => {
        for (let j = 0; j < (mix[k] ?? 0); j++) states.push(s);
      });
      for (let k = states.length - 1; k > 0; k--) {
        const j = Math.floor(this.#random() * (k + 1));
        [states[k], states[j]] = [states[j] ?? 'queued', states[k] ?? 'queued'];
      }
      for (let k = 0; k < size; k++) {
        let state = states[k] ?? 'queued';
        if (state === 'thinking' && thinking >= this.pool) state = 'queued';
        if (state === 'thinking') thinking++;
        this.#agents.push({
          id: `${c.id}-${k + 1}`,
          cluster: c.id,
          master: c.master,
          worker: workers[k % workers.length] ?? 'w-01',
          state,
          until: this.#roll(state),
          since: this.#random(),
          task: ++this.#task,
        });
      }
    });
  }

  get agentCount(): number {
    return this.#agents.length;
  }

  /** Model streams in use: the thinking agents. */
  get streams(): { readonly in_use: number; readonly total: number } {
    return { in_use: this.#agents.filter((a) => a.state === 'thinking').length, total: this.pool };
  }

  /** The run now, as the controller would send it. */
  mesh(): Mesh {
    const agents = this.#agents.map(
      (a): MeshAgent => ({ id: a.id, cluster_id: a.cluster, state: a.state, worker: a.worker, task: `T-${a.task}` }),
    );
    return { agents, workers: [...this.#workers], handoffs: [...this.#handoffs] };
  }

  step(): void {
    const now = ++this.#now;
    let thinking = this.#agents.filter((a) => a.state === 'thinking').length;
    for (const a of this.#agents) {
      if (a.until > now) continue;
      if (a.state === 'thinking') {
        thinking--;
        const r = this.#random();
        if (r < 0.015) {
          this.#move(a, 'paused');
          this.#record('escalate', a);
        } else if (r < 0.09) {
          this.#move(a, 'queued');
          this.#record('finish', a);
          a.task = ++this.#task;
        } else {
          this.#move(a, 'tool');
          this.#record('tool', a, a.worker);
        }
      } else if (a.state === 'tool') {
        this.#record('result', a, a.worker);
        if (thinking < this.pool && this.#random() < 0.5) {
          this.#move(a, 'thinking');
          thinking++;
        } else {
          this.#move(a, 'queued');
        }
      } else if (a.state === 'paused') {
        this.#move(a, 'queued');
      }
    }
    const waiting = this.#agents.filter((a) => a.state === 'queued').sort((x, y) => x.since - y.since);
    for (const a of waiting) {
      if (thinking >= this.pool) break;
      this.#move(a, 'thinking');
      this.#record('dispatch', a);
      thinking++;
    }
    if (now % 40 === 0) this.#record('review', null, null, Math.floor(this.#random() * 5));
  }

  #roll(state: SimState): number {
    const span = (lo: number, hi: number): number => this.#now + lo + Math.floor(this.#random() * (hi - lo + 1));
    switch (state) {
      case 'thinking':
        return span(6, 24);
      case 'tool':
        return span(3, 14);
      case 'paused':
        return span(30, 80);
      case 'queued':
        return 0;
    }
  }

  #move(a: SimAgent, state: SimState): void {
    a.state = state;
    a.until = this.#roll(state);
    if (state === 'queued') a.since = this.#now + this.#random();
  }

  #record(kind: HandoffKind, a: SimAgent | null, worker: string | null = null, master: number | null = null): void {
    this.#handoffs.push({ seq: ++this.#seq, kind, agent: a?.id ?? null, master, worker, at: this.#now * SIM_STEP_MS });
    if (this.#handoffs.length > KEEP) this.#handoffs.splice(0, this.#handoffs.length - KEEP);
  }
}
