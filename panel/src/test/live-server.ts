// A fake `/api/live` controller for panel tests: it answers `watch`, `subscribe` and `request`
// messages from the HTTP responder a test already gives the panel, pushing the matching live
// messages back on the same SocketHandlers. Tests still drive `open` and `close` themselves.

import { vi } from 'vitest';
import type { Mock } from 'vitest';
import type { SocketFactory, SocketHandlers } from '../live.ts';
import type { LiveMessage, Subscribe, Watch } from '../types.ts';

export interface FakeSocket {
  readonly url: string;
  readonly h: SocketHandlers;
  readonly send: Mock<(text: string) => void>;
  readonly close: Mock<() => void>;
}

export type Respond = (url: string) => Response | Promise<Response>;

interface Fetched {
  readonly ok: boolean;
  readonly status: number;
  readonly body: unknown;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function errorText(body: unknown, status: number): string {
  if (isRecord(body) && typeof body['error'] === 'string') return body['error'];
  return `The controller answered ${String(status)}.`;
}

export function fakeLive(respond: Respond): { readonly sockets: FakeSocket[]; readonly factory: SocketFactory } {
  const sockets: FakeSocket[] = [];
  const factory: SocketFactory = (url, h) => {
    const q = url.includes('?demo=1') ? '?demo=1' : '';
    const get = async (path: string): Promise<Fetched> => {
      try {
        const res = await respond(`${path}${q}`);
        let body: unknown = null;
        try {
          body = await res.json();
        } catch {
          body = null;
        }
        return { ok: res.ok || (res.status >= 200 && res.status < 300), status: res.status, body };
      } catch {
        return { ok: false, status: 0, body: null };
      }
    };
    const push = (msg: LiveMessage): void => {
      queueMicrotask(() => {
        h.message(JSON.stringify(msg));
      });
    };
    const withProject = (path: string, project: string | null): string =>
      project === null ? path : `${path}${path.includes('?') ? '&' : '?'}project=${encodeURIComponent(project)}`;
    const projectField = (project: string | null): { readonly project?: string } => (project === null ? {} : { project });
    const answer = async (text: string): Promise<void> => {
      let raw: unknown;
      try {
        raw = JSON.parse(text);
      } catch {
        return;
      }
      if (!isRecord(raw)) return;
      const type = raw['type'];
      const frameProject = typeof raw['project'] === 'string' ? raw['project'] : null;
      if (type === 'watch') {
        const w = raw as unknown as Watch;
        await onWatch(w);
      } else if (type === 'subscribe' && typeof raw['id'] === 'string') {
        const sub = raw as unknown as Subscribe;
        const project = sub.project ?? frameProject;
        if (sub.what === 'agent') {
          const r = await get(withProject(`/api/agents/${encodeURIComponent(sub.agent)}/messages`, project));
          if (r.status >= 200 && r.status < 300) push({ type: 'transcript', id: sub.id, ...projectField(project), data: r.body as never });
          else push({ type: 'subscription_error', id: sub.id, ...projectField(project), error: errorText(r.body, r.status), status: r.status });
        } else {
          const r = await get(withProject(`/api/workers/${encodeURIComponent(sub.worker)}/agents`, project));
          if (r.status >= 200 && r.status < 300) push({ type: 'worker_window', id: sub.id, ...projectField(project), data: r.body as never });
          else push({ type: 'subscription_error', id: sub.id, ...projectField(project), error: errorText(r.body, r.status), status: r.status });
        }
      } else if (type === 'request' && typeof raw['id'] === 'string' && typeof raw['op'] === 'string') {
        const id = raw['id'];
        const op = raw['op'];
        const args = isRecord(raw['args']) ? raw['args'] : {};
        const project = typeof raw['project'] === 'string' ? raw['project'] : null;
        let path: string | null = null;
        let global = false;
        if (op === 'projects') {
          path = '/api/projects';
          global = true;
        } else if (op === 'me') {
          path = '/api/auth/me';
          global = true;
        } else if (op === 'playbook_text' && typeof args['name'] === 'string' && typeof args['hash'] === 'string') {
          path = `/api/playbooks/${encodeURIComponent(args['name'])}/${encodeURIComponent(args['hash'])}`;
        } else if (op === 'agents') {
          path = '/api/agents';
        }
        if (path === null) {
          push({ type: 'response', id, ok: false, error: `Unknown op ${op}.`, status: 404 });
          return;
        }
        const r = await get(global ? path : withProject(path, project));
        if (r.ok) push({ type: 'response', id, ...(global ? {} : projectField(project)), ok: true, data: r.body });
        else push({ type: 'response', id, ...(global ? {} : projectField(project)), ok: false, error: errorText(r.body, r.status), status: r.status });
      }
    };

    const onWatch = async (w: Watch): Promise<void> => {
      const project = w.project ?? null;
      const pf = projectField(project);
      const at = (path: string): Promise<Fetched> => get(withProject(path, project));
      /** The page, or the detail open on it, could not be built. Without an answer nothing comes. */
      const failed = (r: Fetched, detail: string | null = null): void => {
        if (r.status !== 0) push({ type: 'page_error', ...pf, page: w.page, detail, error: errorText(r.body, r.status), status: r.status });
      };
      if (w.page === 'all') {
        // It shows no single project: neither the page nor its error names one.
        const r = await get('/api/all');
        if (r.ok) push({ type: 'all', data: r.body as never });
        else if (r.status !== 0) push({ type: 'page_error', page: 'all', detail: null, error: errorText(r.body, r.status), status: r.status });
        return;
      }
      if (w.page === 'overview') {
        const r = await at('/api/overview');
        if (r.ok) push({ type: 'overview', ...pf, data: r.body as never });
        else failed(r);
        return;
      }
      if (w.page === 'agents') {
        const page = await at('/api/agents');
        if (page.ok) push({ type: 'agents', ...pf, data: page.body as never });
        else failed(page);
        if (w.detail !== null) {
          const d = await at(`/api/agents/${encodeURIComponent(w.detail)}`);
          if (d.ok) push({ type: 'agent', ...pf, data: d.body as never });
          else failed(d, w.detail);
        }
        return;
      }
      if (w.page === 'tasks') {
        const page = await at('/api/tasks');
        if (page.ok) push({ type: 'tasks', ...pf, data: page.body as never });
        else failed(page);
        if (w.detail !== null) {
          const d = await at(`/api/tasks/${encodeURIComponent(w.detail)}`);
          if (d.ok) push({ type: 'task', ...pf, data: d.body as never });
          else failed(d, w.detail);
        }
        return;
      }
      if (w.page === 'fleet') {
        const [workers, tokens, updates] = await Promise.all([at('/api/workers'), at('/api/tokens'), at('/api/updates')]);
        const bad = [workers, tokens, updates].find((r) => !r.ok);
        if (bad) failed(bad);
        else push({ type: 'fleet', ...pf, data: { workers: workers.body, tokens: tokens.body, updates: updates.body } as never });
        return;
      }
      if (w.page === 'providers') {
        const r = await at('/api/providers');
        if (r.ok) push({ type: 'providers', ...pf, data: r.body as never });
        else failed(r);
        return;
      }
      const r = await at(`/api/${w.page}`);
      if (r.ok) push({ type: w.page, ...pf, data: r.body as never });
      else failed(r);
    };

    const send = vi.fn<(text: string) => void>((text) => {
      void answer(text);
    });
    const close = vi.fn<() => void>();
    sockets.push({ url, h, send, close });
    return { send, close };
  };
  return { sockets, factory };
}
