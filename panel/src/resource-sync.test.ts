import { describe, expect, it } from 'vitest';
import { ResourceSync, isResourcePage } from './resource-sync.ts';
import { INITIAL_STATE, Store } from './store.ts';
import type { AppState } from './store.ts';
import { IMPROVE, NETWORK, SETTINGS } from './test/demo-pages.ts';

function setup() {
  const store = new Store<AppState>(INITIAL_STATE);
  return { store, sync: new ResourceSync({ store }) };
}

describe('ResourceSync', () => {
  it('knows its pages', () => {
    expect(['network', 'improve', 'settings'].every((p) => isResourcePage(p as 'network'))).toBe(true);
    expect(isResourcePage('agents')).toBe(false);
  });

  it('fills a page from live pushes; watching or reloading makes no HTTP read', () => {
    const t = setup();
    t.sync.watch('network');
    t.sync.watch('network');
    t.sync.reload();
    expect(t.store.get().network).toBeNull();
    expect(t.sync.apply({ type: 'network', data: NETWORK })).toBe(true);
    expect(t.store.get().network).toBe(NETWORK);
    t.sync.watch('improve');
    t.sync.apply({ type: 'improve', data: IMPROVE });
    expect(t.store.get().improve).toBe(IMPROVE);
    t.sync.watch('settings');
    t.sync.apply({ type: 'settings', data: SETTINGS });
    expect(t.store.get().settings).toBe(SETTINGS);
  });

  it('applies live pushes of its pages and leaves the others', () => {
    const t = setup();
    expect(t.sync.apply({ type: 'settings', data: SETTINGS })).toBe(true);
    expect(t.store.get().settings).toBe(SETTINGS);
    expect(t.sync.apply({ type: 'watch_error', error: 'x', status: 404 })).toBe(false);
    t.store.set({ networkError: 'old', improveError: 'old', settingsError: 'old' });
    t.sync.apply({ type: 'network', data: NETWORK });
    t.sync.apply({ type: 'improve', data: IMPROVE });
    t.sync.apply({ type: 'settings', data: SETTINGS });
    expect(t.store.get().networkError).toBeNull();
    expect(t.store.get().improveError).toBeNull();
    expect(t.store.get().settingsError).toBeNull();
  });

  it('scopes resource pushes to the watched project', () => {
    const t = setup();
    t.sync.watch('network', 'hostforge');
    expect(t.sync.apply({ type: 'network', project: 'linkshort', data: NETWORK })).toBe(true);
    expect(t.store.get().network).toBeNull();
    expect(t.sync.apply({ type: 'network', project: 'hostforge', data: NETWORK })).toBe(true);
    expect(t.store.get().network).toBe(NETWORK);
    t.sync.watch('network', 'linkshort');
    expect(t.store.get().network).toBe(NETWORK);
  });
});
