import { describe, expect, it, vi } from 'vitest';
import { INITIAL_STATE, Store } from './store.ts';
import type { AppState } from './store.ts';
import { PageSync } from './sync.ts';
import { AGENTS, FLEET, PROVIDERS, TASKS, agentDetail, taskDetail } from './test/demo.ts';
import type { Watch } from './types.ts';

function setup() {
  const store = new Store<AppState>(INITIAL_STATE);
  const told: Watch[] = [];
  const sync = new PageSync({ store, tell: (w) => told.push(w) });
  return { store, sync, told };
}

describe('PageSync', () => {
  it('tells the live socket what it watches; data arrives as pushes, not HTTP reads', () => {
    const t = setup();
    t.sync.watch({ page: 'agents', detail: 'builder-17' });
    expect(t.told).toEqual([{ page: 'agents', detail: 'builder-17' }]);
    // Nothing is loaded synchronously or fetched here: the controller pushes on watch.
    expect(t.store.get().agents).toBeNull();
    expect(t.store.get().agent).toBeNull();
  });

  it('tells the socket when the page or detail changes, and nothing for the same watch', () => {
    const t = setup();
    t.sync.watch({ page: 'agents', detail: 'builder-17' });
    t.sync.watch({ page: 'agents', detail: 'builder-17' });
    t.sync.watch({ page: 'agents', detail: 'research-04' });
    t.sync.watch({ page: 'tasks', detail: null });
    expect(t.told).toEqual([
      { page: 'agents', detail: 'builder-17' },
      { page: 'agents', detail: 'research-04' },
      { page: 'tasks', detail: null },
    ]);
  });

  it('sends the first watch even for the Overview, which pushes nothing here', () => {
    const t = setup();
    t.sync.watch({ page: 'overview', detail: null });
    expect(t.told).toEqual([{ page: 'overview', detail: null }]);
  });

  it('stores pushed lists and details, and the pushes clear their errors', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-188' });
    t.store.set({ tasksError: 'old error', detailError: 'old detail error' });
    expect(t.sync.apply({ type: 'tasks', data: TASKS })).toBe(true);
    expect(t.store.get().tasks).toBe(TASKS);
    expect(t.store.get().tasksError).toBeNull();
    expect(t.sync.apply({ type: 'task', data: taskDetail('T-188') })).toBe(true);
    expect(t.store.get().task?.id).toBe('T-188');
    expect(t.store.get().detailError).toBeNull();
    t.sync.watch({ page: 'agents', detail: null });
    expect(t.sync.apply({ type: 'agents', data: AGENTS })).toBe(true);
    expect(t.store.get().agents).toBe(AGENTS);
    expect(t.sync.apply({ type: 'fleet', data: FLEET })).toBe(true);
    expect(t.store.get().fleet).toBe(FLEET);
    expect(t.sync.apply({ type: 'providers', data: PROVIDERS })).toBe(true);
    expect(t.store.get().providers).toBe(PROVIDERS);
  });

  it('applies pushes of the watched detail only', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-188' });
    expect(t.sync.apply({ type: 'task', data: taskDetail('T-212') })).toBe(true);
    expect(t.store.get().task).toBeNull();
    t.sync.apply({ type: 'task', data: taskDetail('T-188') });
    expect(t.store.get().task?.id).toBe('T-188');
    t.sync.apply({ type: 'agent', data: agentDetail('builder-17') });
    expect(t.store.get().agent).toBeNull();
    expect(t.sync.apply({ type: 'watch_error', error: 'x', status: 404 })).toBe(false);
  });

  it('shows why a page did not come on that page, over the data it had, until the next good push', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-188', project: 'hostforge' });
    t.sync.apply({ type: 'tasks', project: 'hostforge', data: TASKS });
    const failed = { type: 'page_error', project: 'hostforge', detail: null, error: 'busy', status: 500 } as const;
    const fields = { overview: 'error', agents: 'agentsError', tasks: 'tasksError', fleet: 'fleetError', providers: 'providersError' } as const;
    for (const [page, field] of Object.entries(fields)) {
      expect(t.sync.apply({ ...failed, page })).toBe(true);
      expect(t.store.get()[field], page).toBe('busy');
    }
    for (const page of ['network', 'improve', 'settings'] as const) {
      t.sync.apply({ ...failed, page });
      expect(t.store.get()[`${page}Error`]).toBe('busy');
    }
    expect(t.store.get().tasks).toBe(TASKS);
    t.sync.apply({ type: 'tasks', project: 'hostforge', data: TASKS });
    expect(t.store.get().tasksError).toBeNull();
    // Not this project's, and a page this panel does not know.
    t.sync.apply({ ...failed, page: 'tasks', project: 'linkshort' });
    t.sync.apply({ ...failed, page: 'later' });
    expect(t.store.get().tasksError).toBeNull();
  });

  it('shows why the open agent or task did not come, and drops one that is gone', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-188' });
    t.sync.apply({ type: 'task', data: taskDetail('T-188') });
    const failed = { type: 'page_error', page: 'tasks', detail: 'T-188', error: 'busy', status: 500 } as const;
    t.sync.apply(failed);
    expect(t.store.get().detailError).toBe('busy');
    expect(t.store.get().task?.id).toBe('T-188');
    t.sync.apply({ type: 'task', data: taskDetail('T-188') });
    expect(t.store.get().detailError).toBeNull();
    // About the task that was open before.
    t.sync.apply({ ...failed, detail: 'T-212' });
    expect(t.store.get().detailError).toBeNull();
    t.sync.apply({ ...failed, error: 'no such task', status: 404 });
    expect(t.store.get().detailError).toBe('no such task');
    expect(t.store.get().task).toBeNull();

    t.sync.watch({ page: 'agents', detail: 'builder-17' });
    t.sync.apply({ type: 'agent', data: agentDetail('builder-17') });
    t.sync.apply({ ...failed, page: 'agents', detail: 'builder-17', error: 'no such agent', status: 404 });
    expect(t.store.get().detailError).toBe('no such agent');
    expect(t.store.get().agent).toBeNull();
  });

  it('says on its page that a message could not be read', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-188' });
    expect(t.sync.unreadable('tasks', 'bad')).toBe(true);
    expect(t.store.get().tasksError).toBe('bad');
    expect(t.sync.unreadable('task', 'bad detail')).toBe(true);
    expect(t.store.get().detailError).toBe('bad detail');
    expect(t.sync.unreadable('transcript', 'bad')).toBe(false);
    expect(t.sync.unreadable(null, 'bad')).toBe(false);
  });

  it('clears a stale detail error when the watch changes', () => {
    const t = setup();
    t.sync.watch({ page: 'tasks', detail: 'T-999' });
    t.store.set({ detailError: 'No such task.' });
    t.sync.watch({ page: 'tasks', detail: 'T-188' });
    expect(t.store.get().detailError).toBeNull();
  });

  it('leaves the other modules’ messages alone and makes no read on reload', () => {
    const t = setup();
    const reload = vi.spyOn(t.sync, 'reload');
    t.sync.watch({ page: 'network', detail: null });
    expect(t.sync.apply({ type: 'network', data: { enforced: false, profiles: [], clusters: [], blocked: [], always_blocked: [] } })).toBe(false);
    expect(t.sync.apply({ type: 'transcript', id: 'agent:x', data: {} as never })).toBe(false);
    expect(t.sync.apply({ type: 'worker_window', id: 'worker:x', data: {} as never })).toBe(false);
    expect(t.sync.apply({ type: 'subscription_error', id: 'agent:x', error: 'no', status: 404 })).toBe(false);
    expect(t.sync.apply({ type: 'response', id: 'r1', ok: true, data: null })).toBe(false);
    t.sync.reload();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(t.store.get().network).toBeNull();
    expect(t.told).toEqual([{ page: 'network', detail: null }]);
  });

  it('compares the project in watches and drops pushes from another project', () => {
    const t = setup();
    t.sync.watch({ page: 'agents', detail: null, project: 'hostforge' });
    t.sync.watch({ page: 'agents', detail: null, project: 'linkshort' });
    t.sync.watch({ page: 'agents', detail: null, project: 'linkshort' });
    expect(t.told).toEqual([
      { page: 'agents', detail: null, project: 'hostforge' },
      { page: 'agents', detail: null, project: 'linkshort' },
    ]);
    expect(t.sync.apply({ type: 'agents', project: 'hostforge', data: AGENTS })).toBe(true);
    expect(t.store.get().agents).toBeNull();
    expect(t.sync.apply({ type: 'agents', project: 'linkshort', data: AGENTS })).toBe(true);
    expect(t.store.get().agents).toBe(AGENTS);
    expect(t.sync.apply({ type: 'tasks', project: 'hostforge', data: TASKS })).toBe(true);
    expect(t.store.get().tasks).toBeNull();
    // A legacy push without a project is still accepted.
    expect(t.sync.apply({ type: 'tasks', data: TASKS })).toBe(true);
    expect(t.store.get().tasks).toBe(TASKS);
  });
});
