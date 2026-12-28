import { describe, expect, it, vi } from 'vitest';
import { DEMO_OFF, act, clusterChoices, dialogAct } from './actions.ts';
import { UnauthorizedError } from './api.ts';
import { AGENTS } from './test/demo.ts';
import { DEMO } from './test/fixtures.ts';
import { testContext } from './test/page.ts';

describe('actions', () => {
  it('send a change and toast the outcome', async () => {
    const ctx = testContext('/agents');
    expect(await act(ctx, () => Promise.resolve(), 'Done.', 'Could not')).toBe(true);
    expect(ctx.toast).toHaveBeenLastCalledWith('Done.');
    expect(await act(ctx, () => Promise.reject(new Error('boom')), 'Done.', 'Could not')).toBe(false);
    expect(ctx.toast).toHaveBeenLastCalledWith('Could not: boom');
    expect(await act(ctx, () => Promise.reject(new UnauthorizedError()), 'Done.', 'Could not')).toBe(false);
    expect(ctx.toast).toHaveBeenCalledTimes(2);
  });

  it('send nothing in the demo', async () => {
    const ctx = testContext('/agents', { demo: true });
    const run = vi.fn(() => Promise.resolve('Done.'));
    expect(await act(ctx, run, 'Done.', 'Could not')).toBe(false);
    await dialogAct(ctx, run);
    expect(run).not.toHaveBeenCalled();
    expect(ctx.toast.mock.calls).toEqual([[DEMO_OFF], [DEMO_OFF]]);
  });

  it('a dialog action toasts what it returns, and rejects on failure', async () => {
    const ctx = testContext('/agents');
    await dialogAct(ctx, () => Promise.resolve('Sent.'));
    expect(ctx.toast).toHaveBeenLastCalledWith('Sent.');
    await expect(dialogAct(ctx, () => Promise.reject(new Error('no')))).rejects.toThrow('no');
  });

  it('take the clusters from the overview, else from the agents without the center', () => {
    expect(clusterChoices(DEMO, [])).toEqual(DEMO.clusters.map((c) => [c.id, c.name]));
    expect(clusterChoices(null, AGENTS.agents).map(([id]) => id)).toEqual(['store', 'panel', 'prov', 'bill', 'research', 'audit', 'ops', 'improve']);
    expect(clusterChoices({ ...DEMO, clusters: [] }, [])).toEqual([]);
  });
});
