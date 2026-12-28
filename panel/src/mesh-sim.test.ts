import { describe, expect, it } from 'vitest';
import { MeshSim, SIM_MAX, SIM_MIN, parseSimAgents, scaleCounts } from './mesh-sim.ts';
import { DEMO } from './test/fixtures.ts';

describe('the sample run’s simulated mesh', () => {
  it('reads ?agents= as 16 to 256, or none', () => {
    expect(parseSimAgents('64')).toBe(64);
    expect(parseSimAgents('3')).toBe(SIM_MIN);
    expect(parseSimAgents('9999')).toBe(SIM_MAX);
    expect(parseSimAgents(null)).toBeNull();
    expect(parseSimAgents('')).toBeNull();
    expect(parseSimAgents('6.5')).toBeNull();
    expect(parseSimAgents('-4')).toBeNull();
  });

  it('scales counts to a total, keeping every cluster', () => {
    const own = DEMO.clusters.map((c) => c.n);
    for (const total of [16, 64, 128, 256]) {
      const sizes = scaleCounts(own, total);
      expect(sizes.reduce((a, b) => a + b, 0)).toBe(total);
      expect(sizes.every((n) => n >= 1)).toBe(true);
    }
    expect(scaleCounts([100, 1, 1, 1], 4)).toEqual([1, 1, 1, 1]);
    expect(scaleCounts([1, 0], 3, false)).toEqual([3, 0]);
    expect(scaleCounts([0, 0], 3)).toEqual([2, 1]);
    expect(scaleCounts([], 3)).toEqual([]);
  });

  it('starts with the clusters’ own agents, or as many as asked', () => {
    expect(new MeshSim({ clusters: DEMO.clusters, agents: null }).agentCount).toBe(154);
    for (const n of [16, 64, 128, 256]) {
      const sim = new MeshSim({ clusters: DEMO.clusters, agents: n });
      expect(sim.agentCount).toBe(n);
      expect(new Set(sim.mesh().agents.map((a) => a.cluster_id)).size).toBe(9);
    }
  });

  it('moves agents on each step, never thinking past its streams, with numbered hand-offs', () => {
    const sim = new MeshSim({ clusters: DEMO.clusters, agents: 64, seed: 3 });
    const ids = new Set(sim.mesh().agents.map((a) => a.id));
    const start = sim.mesh().agents.map((a) => a.state).join();
    let last = 0;
    const kinds = new Set<string>();
    for (let k = 0; k < 120; k++) {
      sim.step();
      expect(sim.streams.in_use).toBeLessThanOrEqual(sim.pool);
      const m = sim.mesh();
      const hs = m.handoffs ?? [];
      expect(hs.length).toBeLessThanOrEqual(128);
      for (const h of hs) {
        if (h.seq <= last) continue;
        expect(h.seq).toBe(last + 1);
        last = h.seq;
        kinds.add(h.kind);
        if (h.kind === 'review') expect(h.master).toBeGreaterThanOrEqual(0);
        else expect(ids.has(h.agent ?? '')).toBe(true);
      }
    }
    expect(sim.mesh().agents.map((a) => a.state).join()).not.toBe(start);
    expect([...kinds].sort()).toEqual(['dispatch', 'escalate', 'finish', 'result', 'review', 'tool']);
  });

  it('is the same run for the same seed', () => {
    const run = (): string => {
      const sim = new MeshSim({ clusters: DEMO.clusters, agents: 32, seed: 11 });
      for (let k = 0; k < 30; k++) sim.step();
      return JSON.stringify(sim.mesh());
    };
    expect(run()).toBe(run());
  });
});
