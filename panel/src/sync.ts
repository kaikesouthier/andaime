// The data of the Agents, Tasks, Fleet and Providers pages: the panel tells the live socket what
// page and detail it watches, and the controller pushes their current data immediately on watch
// and again on reconnect. The pushes keep it current; this module only puts them in the store.
// Everything lands in the store; pages only read it. Why a page or a detail could not be sent
// lands there too, for every page (`fail`), beside the data it last had.

import { mergeAll } from './all-model.ts';
import type { AppState, Store } from './store.ts';
import type { LiveMessage, Watch, WatchPage } from './types.ts';

/** Where each page reads why it could not be loaded. */
const PAGE_ERRORS = {
  overview: 'error',
  agents: 'agentsError',
  tasks: 'tasksError',
  fleet: 'fleetError',
  providers: 'providersError',
  network: 'networkError',
  improve: 'improveError',
  settings: 'settingsError',
  all: 'allError',
} as const satisfies Readonly<Record<WatchPage, keyof AppState>>;

function isWatchPage(page: string): page is WatchPage {
  return Object.hasOwn(PAGE_ERRORS, page);
}

export interface SyncOptions {
  readonly store: Store<AppState>;
  /** Tells the live socket what the panel watches. */
  readonly tell: (w: Watch) => void;
}

export class PageSync {
  readonly #o: SyncOptions;
  /** `null` until the first page is mounted, so its watch always goes out. */
  #watch: Watch | null = null;

  constructor(opts: SyncOptions) {
    this.#o = opts;
  }

  get current(): Watch | null {
    return this.#watch;
  }

  /** Watches a page and detail: tells the live socket, which pushes their current data. */
  watch(w: Watch): void {
    const before = this.#watch;
    if (before?.page === w.page && before.detail === w.detail && before.project === w.project) return;
    this.#watch = w;
    if (this.#o.store.get().detailError !== null) this.#o.store.set({ detailError: null });
    this.#o.tell(w);
  }

  /**
   * Retained for Retry and reconnect callers: no HTTP read is made here. The panel asks the live
   * socket to refresh (re-sending its watch and subscriptions); a reconnect resends them too.
   */
  reload(): void {
    // Nothing to fetch: the controller pushes the watched page and detail on watch.
  }

  /**
   * Shows why a page, or the agent or task open on it, did not come. The data it had stays on
   * screen, except a detail that is gone (404); the next good push clears the error.
   */
  fail(page: string, detail: string | null, error: string, status: number): void {
    if (!isWatchPage(page)) return;
    const { store } = this.#o;
    if (detail === null) {
      store.set({ [PAGE_ERRORS[page]]: error });
      return;
    }
    // About an earlier selection.
    if (this.#watch?.page !== page || this.#watch.detail !== detail) return;
    if (status !== 404) store.set({ detailError: error });
    else if (page === 'agents') store.set({ agent: null, detailError: error });
    else store.set({ task: null, detailError: error });
  }

  /**
   * Shows that a live message of `type` could not be read, on the page it was for. Returns
   * `false` for a message of no page.
   */
  unreadable(type: string | null, error: string): boolean {
    if (type === 'agent' || type === 'task') {
      this.fail(`${type}s`, this.#watch?.detail ?? null, error, 0);
      return true;
    }
    if (type === 'all_changes') type = 'all';
    if (type === null || !isWatchPage(type)) return false;
    this.fail(type, null, error, 0);
    return true;
  }

  /** Applies a live push; returns whether it was one of this module's messages. */
  apply(msg: LiveMessage): boolean {
    const { store } = this.#o;
    const w = this.#watch ?? { page: 'overview', detail: null };
    // A push stamped with another project belongs to a project the panel has switched away from.
    const stale = 'project' in msg && w.project !== undefined && msg.project !== w.project;
    switch (msg.type) {
      case 'agents':
        if (!stale) store.set({ agents: msg.data, agentsError: null });
        return true;
      case 'tasks':
        if (!stale) store.set({ tasks: msg.data, tasksError: null });
        return true;
      case 'agent':
        if (!stale && w.page === 'agents' && w.detail === msg.data.id) {
          store.set({ agent: msg.data, detailError: null });
        }
        return true;
      case 'task':
        if (!stale && w.page === 'tasks' && w.detail === msg.data.id) {
          store.set({ task: msg.data, detailError: null });
        }
        return true;
      case 'fleet':
        if (!stale) store.set({ fleet: msg.data, fleetError: null });
        return true;
      case 'providers':
        if (!stale) store.set({ providers: msg.data, providersError: null });
        return true;
      case 'page_error':
        if (!stale) this.fail(msg.page, msg.detail, msg.error, msg.status);
        return true;
      case 'all':
        store.set({ all: msg.data, allError: null });
        return true;
      case 'all_changes': {
        // Before the whole came there is nothing to change.
        const { all } = store.get();
        if (all) store.set({ all: mergeAll(all, msg.data), allError: null });
        return true;
      }
      case 'overview':
      case 'transcript':
      case 'worker_window':
      case 'subscription_error':
      case 'response':
      case 'projects':
      case 'me':
      case 'watch_error':
        return false;
      // The Network, Playbooks and Settings pages' data: `resource-sync.ts`.
      case 'network':
      case 'improve':
      case 'settings':
        return false;
    }
  }
}
