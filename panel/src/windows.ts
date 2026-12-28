// The floating windows the pages open: one per agent (its transcript, pushed over the live socket)
// and one per worker (its agents, pushed when they change). A window subscribes to one id on the
// panel's single WebSocket and unsubscribes when it closes; the controller re-sends subscriptions
// after a reconnect. Opening one that is open brings it to the front. They live outside the pages,
// so they stay open while the owner moves between pages.

import { FloatLayer } from './float.ts';
import { DEMO_NOW, fmtClock } from './format.ts';
import type { LiveMessage, Subscribe, WorkerWindow } from './types.ts';
import { createAgentWindow } from './views/agent-window.ts';
import { createWorkerWindow } from './views/worker-window.ts';

/** How often a worker window repaints its relative "for" times locally, with no network. */
export const WORKER_TICK_MS = 30_000;

export type WindowKind = 'agent' | 'worker';

/** The live socket operations a window needs; the panel passes its one `Live` instance. */
export interface WindowLive {
  subscribe(sub: Subscribe): void;
  unsubscribe(id: string): void;
}

export interface Windows {
  /** An agent is the selected project's unless another `project` is named. */
  readonly open: (kind: WindowKind, id: string, project?: string) => void;
  readonly closeAll: () => void;
  /** Applies a subscription push; returns whether it belonged to a window. */
  readonly apply: (msg: LiveMessage) => boolean;
}

/** Why a subscription failed, in the window's words. */
function failure(error: string, status: number, what: string): string {
  if (status === 401) return 'Signed out.';
  if (status === 404) return `There is no ${what} in this run.`;
  return `Could not read ${what}: ${error}. Trying again.`;
}

interface WindowEntry {
  readonly front: () => void;
  readonly close: () => void;
  readonly apply: (msg: LiveMessage) => void;
  readonly id: string;
  readonly project: string | null;
}

function windowKey(kind: WindowKind, id: string, project: string | null): string {
  return kind === 'agent' && project !== null ? `agent:${project}:${id}` : `${kind}:${id}`;
}

export function createWindows(opts: {
  readonly doc: Document;
  readonly demo: boolean;
  readonly live: WindowLive;
  /** The project new agent windows subscribe to; null in demo and legacy mode. */
  readonly project?: () => string | null;
}): Windows {
  const layer = new FloatLayer(opts.doc);
  const open = new Map<string, WindowEntry>();
  const now = (): number => (opts.demo ? DEMO_NOW : Date.now());
  const clock = (at: number): string => fmtClock(at, new Date(now()), opts.demo);

  const windows: Windows = {
    open(kind, id, of) {
      const project = of ?? opts.project?.() ?? null;
      const key = windowKey(kind, id, project);
      const had = open.get(key);
      if (had) {
        had.front();
        return;
      }
      let closed = false;
      let ticker: ReturnType<typeof setInterval> | undefined;
      const live = opts.live;
      const win = layer.create({
        key,
        name: id,
        ...(kind === 'worker' ? { tall: 440 } : {}),
        // However it closes: from here, with its button or with Escape.
        onClose: () => {
          closed = true;
          clearInterval(ticker);
          live.unsubscribe(key);
          open.delete(key);
        },
      });
      win.el.classList.add(kind === 'agent' ? 'fw-agent' : 'fw-worker');

      let entry: WindowEntry;
      if (kind === 'agent') {
        // An `<img>` sends no header of ours: the project goes in the address.
        const query = project === null ? '' : `?project=${encodeURIComponent(project)}`;
        const view = createAgentWindow(win.head, win.body, clock, (file) => `/api/pictures/${encodeURIComponent(file)}${query}`);
        const subscribe: Subscribe = {
          type: 'subscribe',
          id: key,
          what: 'agent',
          agent: id,
          ...(project === null ? {} : { project }),
        };
        live.subscribe(subscribe);
        entry = {
          id: key,
          project,
          front: () => {
            win.front();
            win.el.focus({ preventScroll: true });
          },
          close: win.close,
          apply(msg) {
            if (closed) return;
            const otherProject = 'project' in msg && project !== null && msg.project !== project;
            if (msg.type === 'transcript' && msg.id === key) {
              if (!otherProject) view.update(msg.data);
            } else if (msg.type === 'subscription_error' && msg.id === key) {
              view.fail(failure(msg.error, msg.status, `agent ${id}`));
              if (msg.status === 404 || msg.status === 401 || msg.status === 403) live.unsubscribe(key);
            }
          },
        };
      } else {
        const view = createWorkerWindow(win, (agent) => {
          windows.open('agent', agent);
        });
        const subscribe: Subscribe = {
          type: 'subscribe',
          id: key,
          what: 'worker',
          worker: id,
          ...(project === null ? {} : { project }),
        };
        let last: WorkerWindow | null = null;
        // Relative "for" times age even when no worker_window push arrives.
        ticker = setInterval(() => {
          if (!closed && !opts.doc.hidden && last !== null) view.update(last, now());
        }, WORKER_TICK_MS);
        live.subscribe(subscribe);
        entry = {
          id: key,
          project,
          front: () => {
            win.front();
            win.el.focus({ preventScroll: true });
          },
          close: win.close,
          apply(msg) {
            if (closed) return;
            if (msg.type === 'worker_window' && msg.id === key) {
              last = msg.data;
              view.update(last, now());
            } else if (msg.type === 'subscription_error' && msg.id === key) {
              view.fail(failure(msg.error, msg.status, `worker ${id}`));
              if (msg.status === 404 || msg.status === 401 || msg.status === 403) {
                clearInterval(ticker);
                live.unsubscribe(key);
              }
            }
          },
        };
      }
      open.set(key, entry);
    },
    closeAll() {
      for (const w of [...open.values()]) w.close();
    },
    apply(msg) {
      if (msg.type !== 'transcript' && msg.type !== 'worker_window' && msg.type !== 'subscription_error') return false;
      const entry = open.get(msg.id);
      if (!entry) return false;
      if (msg.type === 'transcript' && entry.project !== null && msg.project !== undefined && msg.project !== entry.project) {
        return true;
      }
      entry.apply(msg);
      return true;
    },
  };
  return windows;
}
