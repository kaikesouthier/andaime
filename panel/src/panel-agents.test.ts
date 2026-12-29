// The Agents and Tasks pages in the running panel: what they watch, what they say when it cannot be
// read, and the one socket they share with the windows.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AGENTS, FLEET, PROVIDERS, TASKS, TRANSCRIPT, WORKER_WINDOWS, agentDetail, taskDetail } from './test/demo.ts';
import { DEMO, REAL } from './test/fixtures.ts';
import { endPanel, json, loaded, start } from './test/panel.ts';

/** The demo controller: every `GET /api/*?demo=1` answered from the sample run. */
function demoApi(url: string): Response {
  const path = url.replace(/\?.*$/, '');
  if (path === '/api/overview') return json(200, DEMO);
  if (path === '/api/agents') return json(200, AGENTS);
  if (path === '/api/tasks') return json(200, TASKS);
  const messages = /^\/api\/agents\/(.+)\/messages$/.exec(path)?.[1];
  if (messages !== undefined) return json(200, { ...TRANSCRIPT, agent: decodeURIComponent(messages) });
  const agent = /^\/api\/agents\/(.+)$/.exec(path)?.[1];
  if (agent !== undefined) return json(200, agentDetail(decodeURIComponent(agent)));
  const task = /^\/api\/tasks\/(.+)$/.exec(path)?.[1];
  if (task !== undefined) return json(200, taskDetail(decodeURIComponent(task)));
  if (path === '/api/workers') return json(200, FLEET.workers);
  if (path === '/api/tokens') return json(200, FLEET.tokens);
  if (path === '/api/updates') return json(200, FLEET.updates);
  const workerAgents = /^\/api\/workers\/(.+)\/agents$/.exec(path)?.[1];
  if (workerAgents !== undefined) {
    const w = WORKER_WINDOWS[decodeURIComponent(workerAgents)];
    return w ? json(200, w) : json(404, { error: 'Not found' });
  }
  if (path === '/api/providers') return json(200, PROVIDERS);
  return json(404, { error: 'no such thing' });
}

const watched = (send: ReturnType<typeof vi.fn<(text: string) => void>>): unknown[] =>
  send.mock.calls.map(([text]) => JSON.parse(text) as unknown);

const watches = (send: ReturnType<typeof vi.fn<(text: string) => void>>): unknown[] =>
  watched(send).filter((m) => (m as { type?: string }).type === 'watch');

beforeEach(() => {
  vi.useRealTimers();
});

afterEach(endPanel);

describe('panel with the Agents and Tasks pages', () => {
  it('loads the agents from the live watch and watches the shown agent', async () => {
    const { $, fetch, socket } = start('/agents?demo', (url) => demoApi(url));
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    // No HTTP GETs: the page and its detail arrive as watch pushes.
    expect(fetch).not.toHaveBeenCalled();
    expect(document.title).toBe('Andaime · Agents');
    expect($('.sample').hidden).toBe(false);
    expect(watched(socket().send)).toEqual([
      { type: 'watch', page: 'agents', detail: null },
      { type: 'watch', page: 'agents', detail: 'builder-17' },
    ]);

    // A pick goes in the address (keeping ?demo) and to the controller.
    $('#agent-row-builder-23').click();
    expect(window.location.search).toBe('?demo&agent=builder-23');
    expect(watched(socket().send)).toContainEqual({ type: 'watch', page: 'agents', detail: 'builder-23' });
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-23');
    });

    // Live pushes update the page; a push for another agent is ignored.
    socket().h.message(JSON.stringify({ type: 'agents', data: { ...AGENTS, counts: { ...AGENTS.counts, all: 161 } } }));
    expect($('.tfoot').textContent).toBe('Showing 14 of 161 · sorted by state, then cluster');
    socket().h.message(JSON.stringify({ type: 'agent', data: { ...agentDetail('builder-17'), model: 'other' } }));
    expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-23');
  });

  it('watches the page it moves to, and the Overview again on the way back', async () => {
    const { $, socket } = start('/tasks?task=T-212', (url) => demoApi(url));
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.tdetail h2')?.textContent).toBe('Invoice generation');
    });
    expect(watches(socket().send)).toEqual([{ type: 'watch', page: 'tasks', detail: 'T-212' }]);
    $('.nv[href="/agents"]').click();
    expect(window.location.search).toBe('');
    $('.nv[href="/"]').click();
    // The watch changes with the page; the late agents push does not watch an agent.
    await new Promise((r) => setTimeout(r, 0));
    expect(watches(socket().send)).toEqual([
      { type: 'watch', page: 'tasks', detail: 'T-212' },
      { type: 'watch', page: 'agents', detail: null },
      { type: 'watch', page: 'overview', detail: null },
    ]);
  });

  it('says that a linked task or agent is not there instead of loading it forever', async () => {
    const gone = (url: string): Response => (/T-999|nobody/.test(url) ? json(404, { error: 'no such thing' }) : demoApi(url));
    const { $, socket } = start('/tasks?task=T-999', gone);
    socket().h.open();
    await vi.waitFor(() => {
      expect($('.tdetail').textContent).toContain('Could not load T-999: no such thing');
    });
    expect($('.page-tasks .alert').hidden).toBe(true);
    window.history.replaceState(null, '', '/agents?agent=nobody');
    window.dispatchEvent(new PopStateEvent('popstate'));
    await vi.waitFor(() => {
      expect($('.adetail').textContent).toContain('Could not load nobody: no such thing');
    });
  });

  it('shows on the page why it, or the task open on it, could not be read, over what it had', async () => {
    const { $, socket } = start('/tasks', (url) => demoApi(url));
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.tdetail h2')?.textContent).toBe('Checkout page');
    });
    const failed = { type: 'page_error', page: 'tasks', detail: null, error: 'the store is busy', status: 500 };
    const good = JSON.stringify({ type: 'tasks', data: TASKS });
    socket().h.message(JSON.stringify(failed));
    expect($('.page-tasks .alert').textContent).toContain('the store is busy');
    expect($('.page-tasks .alert').hidden).toBe(false);
    expect(document.querySelectorAll('.gnode')).toHaveLength(TASKS.tasks.length);
    socket().h.message(good);
    expect($('.page-tasks .alert').hidden).toBe(true);

    socket().h.message(JSON.stringify({ ...failed, detail: 'T-188' }));
    expect($('.page-tasks .alert').hidden).toBe(false);
    expect(document.querySelector('.tdetail h2')?.textContent).toBe('Checkout page');
    socket().h.message(JSON.stringify({ type: 'task', data: taskDetail('T-188') }));
    expect($('.page-tasks .alert').hidden).toBe(true);
  });

  it('re-sends the watch after a reconnect, with no HTTP page reads', async () => {
    const { fetch, socket, sockets } = start('/tasks', (url) => demoApi(url));
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.tdetail h2')?.textContent).toBe('Checkout page');
    });
    expect(fetch.mock.calls.filter(([url]) => url.startsWith('/api/tasks'))).toEqual([]);
    const lastWatch = watched(socket().send).filter((m) => (m as { type: string }).type === 'watch').at(-1);
    socket().h.close();
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => {
      expect(sockets).toHaveLength(2);
    });
    socket().h.open();
    expect(watched(socket().send)).toContainEqual(lastWatch);
    await vi.waitFor(() => {
      expect(document.querySelector('.tdetail h2')?.textContent).toBe('Checkout page');
    });
    // Only the reconnect probe's HTTP overview, never a page GET.
    expect(fetch.mock.calls.filter(([url]) => url.startsWith('/api/tasks'))).toEqual([]);
  });

  it('reconnects to a controller that answers but cannot build the overview, and says so', async () => {
    let status = 200;
    const { $, socket, sockets } = start('/', () => (status === 200 ? json(200, REAL) : json(status, { error: 'the store is busy' })));
    socket().h.open();
    await loaded();
    status = 503;
    socket().h.close();
    // A proxy's 503: nobody is there to connect to.
    window.dispatchEvent(new Event('online'));
    socket().h.close();
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(sockets).toHaveLength(2);
    status = 500;
    window.dispatchEvent(new Event('online'));
    socket().h.close();
    await vi.waitFor(() => {
      expect(sockets).toHaveLength(4);
    });
    socket().h.open();
    await vi.waitFor(() => {
      expect($('.alert').textContent).toContain('the store is busy');
    });
    expect($('.health').textContent).toBe('Controller healthy');
  });

  it('uses one WebSocket for page changes and floating windows', async () => {
    const { $, socket, sockets } = start('/agents?demo', (url) => demoApi(url));
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    expect(sockets).toHaveLength(1);

    // Open an agent's window: subscribe goes through the same socket.
    $('#agent-row-builder-23').click();
    await vi.waitFor(() => {
      expect(document.querySelector('.fw-agent')).not.toBeNull();
    });
    expect(watched(socket().send)).toContainEqual({ type: 'subscribe', id: 'agent:builder-23', what: 'agent', agent: 'builder-23' });
    socket().h.message(JSON.stringify({ type: 'transcript', id: 'agent:builder-23', data: { ...TRANSCRIPT, agent: 'builder-23' } }));
    expect(document.querySelector('.fw-agent .fw-role')?.textContent).toBe('Builder');
    $('.fw-x').click();
    expect(watched(socket().send)).toContainEqual({ type: 'unsubscribe', id: 'agent:builder-23' });

    // Navigate to Fleet and open a worker's window: still the same socket.
    $('.nv[data-path="/fleet"]').click();
    await vi.waitFor(() => {
      expect(document.querySelector('.wrow[data-key="w-06"]')).not.toBeNull();
    });
    document.querySelector<HTMLElement>('.wrow[data-key="w-06"]')?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('.fw-worker')).not.toBeNull();
    });
    expect(watched(socket().send)).toContainEqual({ type: 'subscribe', id: 'worker:w-06', what: 'worker', worker: 'w-06' });
    const worker = WORKER_WINDOWS['w-06'];
    if (worker) socket().h.message(JSON.stringify({ type: 'worker_window', id: 'worker:w-06', data: worker }));
    expect(document.querySelector('.fw-worker .ww-a')?.textContent).toContain('builder-23');
    $('.fw-x').click();
    expect(watched(socket().send)).toContainEqual({ type: 'unsubscribe', id: 'worker:w-06' });

    // Keep moving pages: every watch rides the original socket.
    $('.nv[data-path="/tasks"]').click();
    await vi.waitFor(() => {
      expect(document.title).toBe('Andaime · Tasks and merge gate');
    });
    $('.nv[data-path="/"]').click();
    await vi.waitFor(() => {
      expect(document.title).toBe('Andaime · Overview');
    });
    expect(sockets).toHaveLength(1);
    const sent = watched(socket().send);
    for (const page of ['agents', 'fleet', 'tasks', 'overview']) {
      expect(sent.some((m) => (m as { type: string; page?: string }).type === 'watch' && (m as { page?: string }).page === page)).toBe(true);
    }
  });
});
