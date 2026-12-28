// The data of the pages that show one resource each and no detail: Network, Playbooks and
// improve, and Settings. The panel watches the page on the live socket; the controller sends its
// current data immediately on watch and again on reconnect, and the pushes keep it current.
// Everything lands in the store; the pages only read it.

import type { AppState, Store } from './store.ts';
import type { LiveMessage, WatchPage } from './types.ts';

export type ResourcePage = 'network' | 'improve' | 'settings';

export function isResourcePage(page: WatchPage): page is ResourcePage {
  return page === 'network' || page === 'improve' || page === 'settings';
}

export interface ResourceSyncOptions {
  readonly store: Store<AppState>;
}

export class ResourceSync {
  readonly #o: ResourceSyncOptions;
  #page: WatchPage | null = null;
  #project: string | null = null;

  constructor(opts: ResourceSyncOptions) {
    this.#o = opts;
  }

  /** The page and project the panel shows now; its data arrives as live pushes. */
  watch(page: WatchPage, project: string | null = null): void {
    if (page === this.#page && project === this.#project) return;
    this.#page = page;
    this.#project = project;
  }

  /** Retained for Retry and reconnect callers: no HTTP read is made here. */
  reload(): void {
    // Nothing to fetch: the controller pushes the watched page on watch.
  }

  /** Applies a live push; returns whether it was one of these pages' messages. */
  apply(msg: LiveMessage): boolean {
    const { store } = this.#o;
    const stale = 'project' in msg && this.#project !== null && msg.project !== this.#project;
    if (msg.type === 'network') {
      if (!stale) store.set({ network: msg.data, networkError: null });
    } else if (msg.type === 'improve') {
      if (!stale) store.set({ improve: msg.data, improveError: null });
    } else if (msg.type === 'settings') {
      if (!stale) store.set({ settings: msg.data, settingsError: null });
    } else return false;
    return true;
  }
}
