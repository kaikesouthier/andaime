import { describe, expect, it } from 'vitest';
import {
  CONTROL,
  CountFrames,
  changeSpikes,
  clusterWorkers,
  countStates,
  deriveSpikes,
  frameFromMesh,
  neuronState,
  newHandoffs,
  rebalance,
} from './mesh-model.ts';
import type { NState, Neuron } from './mesh-model.ts';
import { DEMO } from './test/fixtures.ts';
import type { Cluster, Mesh, MeshAgent } from './types.ts';

const agent = (id: string, cluster_id: string, state: MeshAgent['state'], worker: string | null = 'w-01', task: string | null = null): MeshAgent => ({
  id,
  cluster_id,
  state,
  worker,
  task,
});

const neuron = (state: NState, task: string | null = 'T-1', worker: string | null = 'w-02'): Neuron => ({ id: 'b-1', cluster: 'c', state, worker, task });

const tally = (states: readonly NState[]): Record<NState, number> => {
  const out: Record<NState, number> = { t: 0, w: 0, q: 0, p: 0, i: 0 };
  for (const s of states) out[s]++;
  return out;
};

function cluster(id: string, t: number, w: number, q: number, p: number, workers = 'w-01'): Cluster {
  const base = DEMO.clusters[0];
  if (!base) throw new Error('no demo cluster');
  return { ...base, id, name: id, n: t + w + q + p, t, w, q, p, workers };
}

describe('mesh frames from the controller', () => {
  it('maps agent states to neuron states', () => {
    expect((['thinking', 'tool', 'queued', 'paused', 'idle', 'stopped'] as const).map(neuronState)).toEqual(['t', 'w', 'q', 'p', 'i', 'i']);
  });

  it('orders neurons by cluster, then by id in natural order, and leaves out the center', () => {
    const mesh: Mesh = {
      agents: [
        agent('builder-10', 'store', 'tool', 'w-02'),
        agent('overseer', 'center', 'thinking'),
        agent('research-1', 'research', 'queued'),
        agent('builder-9', 'store', 'thinking'),
        agent('ghost-1', 'gone', 'thinking'),
      ],
      workers: ['w-01'],
    };
    const f = frameFromMesh(DEMO.clusters, mesh);
    expect(f.neurons.map((n) => [n.id, n.cluster, n.state])).toEqual([
      ['research-1', 'research', 'q'],
      ['builder-9', 'store', 't'],
      ['builder-10', 'store', 'w'],
    ]);
    // Workers online first, then any other an agent names.
    expect(f.workers).toEqual(['w-01', 'w-02']);
    expect(f.handoffs).toBeNull();
  });

  it('shows the controller as the only worker when none is known, and keeps its hand-offs', () => {
    const f = frameFromMesh(DEMO.clusters, {
      agents: [agent('a-1', 'store', 'thinking', null)],
      workers: [],
      handoffs: [{ seq: 3, kind: 'tool', agent: 'a-1', master: null, worker: 'control', at: 1 }],
    });
    expect(f.workers).toEqual([CONTROL]);
    expect(f.handoffs).toHaveLength(1);
  });

  it('reads the workers a cluster names', () => {
    expect(clusterWorkers({ workers: 'w-03, w-04' })).toEqual(['w-03', 'w-04']);
    expect(clusterWorkers({ workers: 'none online' })).toEqual([]);
    expect(clusterWorkers({ workers: '' })).toEqual([]);
  });
});

describe('mesh frames from counts only', () => {
  it('gives each cluster its counts, spread in a fixed order', () => {
    const frames = new CountFrames();
    const f = frames.frame(DEMO.clusters);
    const { byCluster, all } = countStates(f.neurons);
    for (const c of DEMO.clusters) expect(byCluster.get(c.id)).toMatchObject({ n: c.n, t: c.t, w: c.w, q: c.q, p: c.p, i: 0 });
    expect(all.n).toBe(154);
    // Not sorted by color: a band mixes its states.
    const store = f.neurons.filter((n) => n.cluster === 'store').map((n) => n.state);
    expect(store.join('')).not.toBe([...store].sort().join(''));
    // The same spread on a second load.
    expect(new CountFrames().frame(DEMO.clusters).neurons).toEqual(f.neurons);
    expect(f.workers).toEqual(['w-01', 'w-02', 'w-03', 'w-04', 'w-05', 'w-06', 'w-07', 'w-08']);
  });

  it('moves as few neurons as the counts need, and nothing when they stay', () => {
    const frames = new CountFrames();
    const a = frames.frame([cluster('x', 6, 4, 3, 1)]);
    const same = frames.frame([cluster('x', 6, 4, 3, 1)]);
    expect(same.neurons).toEqual(a.neurons);
    // One agent goes from thinking to a tool: one neuron changes, from t to w, and fires one tool spike.
    const b = frames.frame([cluster('x', 5, 5, 3, 1)]);
    const changed = b.neurons.filter((n, i) => n.state !== a.neurons[i]?.state);
    expect(changed).toHaveLength(1);
    expect(changed[0]?.state).toBe('w');
    const spikes = deriveSpikes(new Map(a.neurons.map((n) => [n.id, n])), b.neurons);
    expect(spikes).toEqual([{ kind: 'tool', agent: changed[0]?.id, master: null, worker: 'w-01' }]);
  });

  it('rebalances to the wanted counts, growing and shrinking', () => {
    const slots: NState[] = ['t', 't', 'w', 'q', 'p'];
    const grow = rebalance(slots, { t: 3, w: 2, q: 1, p: 1, i: 0 });
    expect(grow).toHaveLength(7);
    expect(tally(grow)).toEqual({ t: 3, w: 2, q: 1, p: 1, i: 0 });
    expect(grow.slice(0, 5)).toEqual(slots);
    const shrink = rebalance(slots, { t: 1, w: 1, q: 1, p: 0, i: 0 });
    expect(tally(shrink)).toEqual({ t: 1, w: 1, q: 1, p: 0, i: 0 });
    // Each over-represented neuron takes its most natural next state: a thinking one calls a tool.
    expect(rebalance(['t', 't', 'q'], { t: 1, w: 1, q: 1, p: 0, i: 0 })).toEqual(['w', 't', 'q']);
    expect(rebalance([], { t: 0, w: 0, q: 0, p: 0, i: 0 })).toEqual([]);
  });

  it('drops a cluster that is gone and starts it afresh when it comes back', () => {
    const frames = new CountFrames();
    frames.frame([cluster('x', 2, 2, 0, 0), cluster('y', 1, 0, 0, 0)]);
    expect(frames.frame([cluster('y', 1, 0, 0, 0)]).neurons.map((n) => n.cluster)).toEqual(['y']);
    expect(frames.frame([cluster('x', 1, 0, 0, 0)]).neurons).toHaveLength(1);
  });
});

describe('hand-offs', () => {
  it('derives each hand-off from one agent’s change', () => {
    const kinds = (a: Neuron, b: Neuron): string[] => changeSpikes(a, b).map((s) => `${s.kind}${s.worker ? `@${s.worker}` : ''}`);
    expect(kinds(neuron('q'), neuron('t'))).toEqual(['dispatch']);
    expect(kinds(neuron('i'), neuron('t'))).toEqual(['dispatch']);
    expect(kinds(neuron('t'), neuron('w'))).toEqual(['tool@w-02']);
    expect(kinds(neuron('w'), neuron('t'))).toEqual(['result@w-02']);
    expect(kinds(neuron('w'), neuron('q'))).toEqual(['result@w-02']);
    expect(kinds(neuron('t', 'T-1'), neuron('q', 'T-2'))).toEqual(['finish']);
    expect(kinds(neuron('t', 'T-1'), neuron('i', null))).toEqual(['finish']);
    expect(kinds(neuron('t'), neuron('q'))).toEqual([]);
    expect(kinds(neuron('t'), neuron('p'))).toEqual(['escalate']);
    expect(kinds(neuron('q'), neuron('p'))).toEqual(['escalate']);
    expect(kinds(neuron('p'), neuron('p'))).toEqual([]);
    expect(kinds(neuron('p'), neuron('q'))).toEqual([]);
    expect(kinds(neuron('t'), neuron('t'))).toEqual([]);
  });

  it('fires nothing for agents that are new or gone', () => {
    const before = new Map([['a', { ...neuron('q'), id: 'a' }]]);
    expect(deriveSpikes(before, [{ ...neuron('t'), id: 'b' }])).toEqual([]);
    expect(deriveSpikes(before, [])).toEqual([]);
    expect(deriveSpikes(before, [{ ...neuron('t'), id: 'a' }])).toHaveLength(1);
  });

  it('shows each controller hand-off once, by number', () => {
    const list = [1, 2, 3].map((seq) => ({ seq, kind: 'tool' as const, agent: 'a', master: null, worker: 'w-01', at: seq }));
    expect(newHandoffs(list, 1)).toEqual({
      seen: 3,
      spikes: [
        { kind: 'tool', agent: 'a', master: null, worker: 'w-01' },
        { kind: 'tool', agent: 'a', master: null, worker: 'w-01' },
      ],
    });
    expect(newHandoffs(list, 3)).toEqual({ seen: 3, spikes: [] });
  });
});

describe('counts', () => {
  it('counts agents by state, per cluster and over all', () => {
    const { all, byCluster } = countStates([
      { ...neuron('t'), cluster: 'a' },
      { ...neuron('w'), cluster: 'a' },
      { ...neuron('i'), cluster: 'b' },
    ]);
    expect(all).toEqual({ t: 1, w: 1, q: 0, p: 0, i: 1, n: 3 });
    expect(byCluster.get('a')).toEqual({ t: 1, w: 1, q: 0, p: 0, i: 0, n: 2 });
  });
});
