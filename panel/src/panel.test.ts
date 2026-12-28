import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { AGENTS, FLEET, PROVIDERS, TASKS, TRANSCRIPT, WORKER_WINDOWS, agentDetail, taskDetail } from './test/demo.ts';
import { DEMO, REAL } from './test/fixtures.ts';
import type { MeshAgent, Overview, RecentEvent } from './types.ts';
import { polyfillDialog } from './test/dialog.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { startTheme } from './theme.ts';
import type { ThemeController } from './theme.ts';

const json = (status: number, body: unknown): Response => new Response(JSON.stringify(body), { status });

let panel: Panel | null = null;
let theme: ThemeController | null = null;

function start(path: string, respond: (url: string, init: RequestInit) => Response | Promise<Response>, narrow = false) {
  const screen = fakeScreen(narrow);
  loadPage('index');
  window.history.replaceState(null, '', path);
  localStorage.clear();
  vi.spyOn(window, 'scrollTo').mockImplementation(() => undefined);
  const fetch = vi.fn<FetchFn>((url, init) => Promise.resolve(respond(url, init)));
  const live = fakeLive((url) => Promise.resolve(respond(url, { method: 'GET' })));
  const sockets = live.sockets;
  const navigate = vi.fn<(url: string) => void>();
  const started = startTheme(window);
  theme = started;
  panel = startPanel({
    win: window,
    theme,
    fetch,
    navigate,
    socket: live.factory,
  });
  const $ = (sel: string): HTMLElement => {
    const el = document.querySelector<HTMLElement>(sel);
    if (!el) throw new Error(`no ${sel}`);
    return el;
  };
  const socket = () => {
    const s = sockets[sockets.length - 1];
    if (!s) throw new Error('no socket');
    return s;
  };
  return { fetch, sockets, socket, navigate, screen, $, theme: started };
}

const loaded = async (): Promise<void> => {
  await vi.waitFor(() => {
    expect(document.getElementById('app')?.classList.contains('is-loading')).toBe(false);
  });
};

beforeEach(() => {
  vi.useRealTimers();
});

afterEach(() => {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
});

describe('panel', () => {
  it('loads the overview from the live socket, then follows it', async () => {
    const { $, socket, fetch } = start('/?demo', () => json(200, DEMO));
    expect(document.title).toBe('Andaime · Overview');
    expect($('.health').textContent).toBe('Connecting…');
    expect(socket().url).toBe('ws://localhost:3000/api/live?demo=1');
    socket().h.open();
    await loaded();
    // No HTTP GET for the overview: it arrives as the watch's push. What the project keeps in files
    // of its own is asked for once the overview says that there are some.
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/api/progress?demo=1', '/api/findings?demo=1&limit=10']);
    expect($('.proj-v').textContent).toBe('hostforge · run 3');
    expect($('.foot .mono').textContent).toBe('4 cores · 8 GB · v0.1.0');
    expect($('.nv[aria-current="page"]').textContent).toBe('Overview');
    expect($('.sample').hidden).toBe(false);
    expect($('.health').textContent).toBe('Controller healthy');

    socket().h.message(JSON.stringify({ type: 'overview', data: { ...DEMO, gate: { ...DEMO.gate, waiting: 11 } } }));
    expect(document.querySelectorAll('.card-v')[3]?.textContent).toBe('11 waiting');
    socket().h.message(JSON.stringify({ type: 'overview', data: { ...DEMO, controller: { ...DEMO.controller, mem_gb: null } } }));
    expect($('.foot .mono').textContent).toBe('4 cores · v0.1.0');

  });

  it('surfaces a live message it cannot read, once, and keeps the connection and the page', async () => {
    const { $, socket, sockets } = start('/', () => json(200, REAL));
    socket().h.open();
    await loaded();
    const bad = JSON.stringify({ type: 'overview', data: { ...REAL, elapsed_ms: 'soon' } });
    socket().h.message(bad);
    socket().h.message(bad);
    expect($('.toasts').textContent).toContain('The controller sent a message this panel could not read');
    expect(document.querySelectorAll('.toast')).toHaveLength(1);
    expect($('.alert').hidden).toBe(false);
    expect($('.health').textContent).toBe('Controller healthy');
    expect(sockets).toHaveLength(1);
    socket().h.message(JSON.stringify({ type: 'overview', data: REAL }));
    expect($('.alert').hidden).toBe(true);
  });

  it('says the overview could not be built over the last one it had', async () => {
    const { $, socket } = start('/', () => json(200, REAL));
    socket().h.open();
    await loaded();
    const chip = $('.proj-v').textContent;
    socket().h.message(JSON.stringify({ type: 'page_error', page: 'overview', detail: null, error: 'internal error', status: 500 }));
    expect($('.alert').hidden).toBe(false);
    expect($('.alert').textContent).toContain('internal error');
    expect($('.proj-v').textContent).toBe(chip);
    expect($('#app').classList.contains('load-failed')).toBe(false);
    socket().h.message(JSON.stringify({ type: 'overview', data: REAL }));
    expect($('.alert').hidden).toBe(true);
  });

  describe('in a tab that is hidden and shown', () => {
    let hidden = false;
    const show = (on: boolean): void => {
      hidden = !on;
      document.dispatchEvent(new Event('visibilitychange'));
    };
    beforeEach(() => {
      hidden = false;
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });
    });
    afterEach(() => {
      Reflect.deleteProperty(document, 'hidden');
      Reflect.deleteProperty(document, 'wasDiscarded');
      sessionStorage.clear();
      vi.useRealTimers();
    });
    /** A loaded panel on fake timers, and what it told the controller since. */
    const loadedPanel = async (path = '/', data: Overview = REAL) => {
      const t = start(path, () => json(200, data));
      t.socket().h.open();
      await loaded();
      vi.useFakeTimers();
      t.socket().send.mockClear();
      const said = (): unknown[] => t.socket().send.mock.calls.map(([text]) => JSON.parse(text) as unknown);
      const push = (o: Overview): void => {
        t.socket().h.message(JSON.stringify({ type: 'overview', data: o }));
      };
      return { ...t, said, push };
    };

    it('keeps its socket for an hour, tells the controller, and is itself again at once', async () => {
      const { $, socket, sockets, said, push, fetch } = await loadedPanel();
      fetch.mockClear();
      // A short look at another tab changes nothing.
      show(false);
      await vi.advanceTimersByTimeAsync(9000);
      show(true);
      expect(said().filter((m) => JSON.stringify(m).includes('visible'))).toEqual([]);

      show(false);
      push(REAL);
      await vi.advanceTimersByTimeAsync(10_000);
      expect(said().at(-1)).toEqual({ type: 'visible', on: false });
      const chip = $('.proj-v').textContent;
      for (let s = 0; s < 3600; s += 10) {
        socket().h.message(JSON.stringify({ type: 'alive' }));
        await vi.advanceTimersByTimeAsync(10_000);
      }
      show(true);
      window.dispatchEvent(new Event('focus'));
      expect(said().slice(-2)).toEqual([{ type: 'ping' }, { type: 'visible', on: true }]);
      expect($('.health').textContent).toBe('Controller healthy');
      expect($('.proj-v').textContent).toBe(chip);
      socket().h.message(JSON.stringify({ type: 'pong' }));
      await vi.advanceTimersByTimeAsync(10_000);
      expect($('.health').textContent).toBe('Controller healthy');
      expect(sockets).toHaveLength(1);
      expect(fetch).not.toHaveBeenCalled();
    });

    it('connects at once when the connection died meanwhile, and says so only when it takes long', async () => {
      const { $, socket, sockets } = await loadedPanel();
      const chip = $('.proj-v').textContent;
      show(false);
      socket().h.close();
      await vi.advanceTimersByTimeAsync(0);
      const before = sockets.length;
      show(true);
      window.dispatchEvent(new Event('focus'));
      window.dispatchEvent(new Event('pageshow'));
      expect(sockets).toHaveLength(before + 1);
      await vi.advanceTimersByTimeAsync(1999);
      expect($('.health').textContent).toBe('Controller healthy');
      expect($('.proj-v').textContent).toBe(chip);
      await vi.advanceTimersByTimeAsync(1);
      expect($('.health').textContent).toBe('Reconnecting…');
      expect($('.top-live').textContent).toBe('Reconnecting…');
      expect(document.querySelector('#app > [role="status"].sr-only')?.textContent).toBe('Reconnecting…');
      expect($('.proj-v').textContent).toBe(chip);
      socket().h.open();
      expect($('.health').textContent).toBe('Controller healthy');
    });

    it('says nothing of a reconnect that is over in time', async () => {
      const { $, socket } = await loadedPanel();
      const seen: (string | null)[] = [];
      const watch = panel?.store.subscribe((s) => seen.push(s.connection));
      socket().h.close();
      window.dispatchEvent(new Event('online'));
      await vi.advanceTimersByTimeAsync(1500);
      socket().h.open();
      await vi.advanceTimersByTimeAsync(5000);
      expect(new Set(seen)).toEqual(new Set(['open']));
      expect($('.health').textContent).toBe('Controller healthy');
      watch?.();
    });

    it('makes one pop of an hour of news, and bursts nothing late', async () => {
      const { push } = await loadedPanel();
      const at = (merged: number, id: number): Overview => ({
        ...REAL,
        gate: { ...REAL.gate, merged },
        recent: [{ id, at: id, level: 'info', kind: 'gate', subject: `T-${String(id)}`, title: `T-${String(id)} merged`, detail: '', link: 'tasks' }],
      });
      push(at(10, 1));
      show(false);
      const size = document.querySelectorAll('*').length;
      for (let i = 1; i <= 120; i++) {
        push(at(10 + i, 1 + i));
        await vi.advanceTimersByTimeAsync(30_000);
      }
      expect(document.querySelectorAll('.toast, .m-pop')).toHaveLength(0);
      expect(document.querySelectorAll('*').length).toBeLessThan(size + 50);
      show(true);
      push(at(131, 122));
      expect([...document.querySelectorAll('.toast.pop')].map((e) => [e.querySelector('.pop-t')?.textContent, e.querySelector('.pop-d')?.textContent])).toEqual([
        ['While you were away', '121 tasks merged'],
      ]);
      push(at(132, 123));
      expect(document.querySelectorAll('.toast.pop')).toHaveLength(2);
    });

    it('shows what it had when the browser threw the tab away, before any answer', async () => {
      const first = await loadedPanel();
      const chip = first.$('.proj-v').textContent;
      show(false);
      vi.useRealTimers();
      const kept = Object.entries(sessionStorage);
      panel?.stop();
      hidden = false;
      // The page loads anew when the tab is looked at.
      const again = start('/', () => new Promise<Response>(() => undefined));
      expect(again.$('.proj-v').textContent).not.toBe(chip);
      panel?.stop();
      for (const [k, v] of kept) sessionStorage.setItem(k, String(v));
      Object.defineProperty(document, 'wasDiscarded', { configurable: true, value: true });
      const back = start('/', () => new Promise<Response>(() => undefined));
      expect(back.$('.proj-v').textContent).toBe(chip);
      expect(back.$('#app').classList.contains('is-loading')).toBe(false);
      expect(back.$('.health').textContent).toBe('Connecting…');
      expect(document.querySelectorAll('.toast')).toHaveLength(0);
      expect(sessionStorage).toHaveLength(0);
    });
  });

  it('says that it reconnects once that takes a while', async () => {
    const { $, socket } = start('/?demo', () => json(200, DEMO));
    socket().h.open();
    await loaded();
    vi.useFakeTimers();
    try {
      socket().h.close();
      expect($('.health').textContent).toBe('Controller healthy');
      await vi.advanceTimersByTimeAsync(2000);
      expect($('.health').textContent).toBe('Reconnecting…');
    } finally {
      vi.useRealTimers();
    }
  });

  it('disposes the theme listeners when the panel stops', () => {
    const t = start('/?demo', () => json(200, DEMO));
    const spy = vi.spyOn(t.theme, 'dispose');
    panel?.stop();
    expect(spy).toHaveBeenCalledTimes(1);
    panel = null;
  });

  it('pops what happens while it watches, not what happened before or while it was away', async () => {
    const builder: MeshAgent = { id: 'builder-01', cluster_id: 'core', state: 'tool', worker: 'w-01', task: 'T-074' };
    const old: RecentEvent = { id: 5, at: 1, level: 'warn', kind: 'watch', subject: 'builder-01', title: 'builder-01 paused by the watchdogs', detail: '', link: 'agents' };
    const at = (agent: MeshAgent, ...recent: RecentEvent[]): Overview => ({ ...REAL, mesh: { agents: [agent], workers: ['w-01'] }, recent: [...recent, old] });
    let now = at(builder);
    const { $, socket, sockets } = start('/', () => json(200, now));
    socket().h.open();
    await loaded();
    const push = (o: Overview): void => {
      now = o;
      socket().h.message(JSON.stringify({ type: 'overview', data: o }));
    };
    const titles = (): (string | null)[] => [...document.querySelectorAll('.toast.pop:not(.out) .pop-t')].map((e) => e.textContent);
    push(now);
    expect(titles()).toEqual([]);

    const merged: RecentEvent = { id: 6, at: 2, level: 'info', kind: 'gate', subject: 'T-074', title: 'T-074 merged', detail: 'Checkout', link: 'tasks' };
    push(at({ ...builder, state: 'idle', task: null }, merged));
    expect(titles()).toEqual(['builder-01 finished T-074', 'T-074 merged · builder-01']);
    expect($('.toasts [role="status"]').textContent).toBe('Done: builder-01 finished T-074. Done: T-074 merged · builder-01: Checkout.');
    expect(document.querySelector('[data-agent="builder-01"] .m-pop-good')).not.toBeNull();

    // Away: what happened meanwhile is not news when it comes back.
    socket().h.close();
    const missed: RecentEvent = { ...merged, id: 7, subject: 'T-075', title: 'T-075 merged' };
    now = at({ ...builder, state: 'stopped', task: null }, missed, merged);
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => {
      expect(sockets).toHaveLength(2);
    });
    socket().h.open();
    push(now);
    expect(titles()).toEqual(['builder-01 finished T-074', 'T-074 merged · builder-01']);
    const held: RecentEvent = { id: 8, at: 3, level: 'warn', kind: 'gate', subject: 'T-076', title: 'T-076 held by the gate for the overseer', detail: 'Sent back 3 times', link: 'tasks' };
    push(at({ ...builder, state: 'stopped', task: null }, held, missed, merged));
    expect(titles()).toEqual(['builder-01 finished T-074', 'T-074 merged · builder-01', 'T-076 held by the gate for the overseer']);
    expect($('.toast.pop-bad a.pop-main').getAttribute('href')).toBe('/tasks?task=T-076');
  });

  it('shows the error banner when the overview push reports one, and Retry asks the socket again', async () => {
    let fail = true;
    const { $, socket } = start('/', () => (fail ? json(500, { error: 'database is locked' }) : json(200, REAL)));
    socket().h.open();
    await vi.waitFor(() => {
      expect($('.alert').hidden).toBe(false);
    });
    expect($('.alert').textContent).toContain('database is locked');
    expect($('#app').classList.contains('load-failed')).toBe(true);
    fail = false;
    $('.alert button').click();
    await loaded();
    expect($('.alert').hidden).toBe(true);
  });

  it('opens a re-auth dialog on 401 and signs out to the sign-in page, remembering the page', async () => {
    polyfillDialog();
    const { navigate, socket, $ } = start('/fleet', () => json(401, { error: 'sign in first' }));
    socket().h.close();
    window.dispatchEvent(new Event('online'));
    // The controller refuses the socket of a session that has ended.
    socket().h.close();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open]')).not.toBeNull();
    });
    expect(document.querySelector('dialog[open] h2')?.textContent).toBe('Session expired');
    expect(panel?.store.get().sessionExpired).toBe(true);
    const signOut = Array.from(document.querySelectorAll<HTMLButtonElement>('dialog[open] button')).find((b) => b.textContent === 'Sign out');
    signOut?.click();
    await vi.waitFor(() => {
      expect(navigate).toHaveBeenCalledWith('/login?next=%2Ffleet');
    });
    expect($('.health').textContent).toBe('Signed out');
  });

  it('moves between pages without reloading or HTTP reads, and Back works', async () => {
    const { $, fetch, socket } = start('/', () => json(200, REAL));
    socket().h.open();
    await loaded();
    const calls = fetch.mock.calls.length;
    $('.nv[href="/fleet"]').click();
    expect(window.location.pathname).toBe('/fleet');
    expect(document.title).toBe('Andaime · Fleet');
    expect($('h1').textContent).toBe('Fleet');
    expect(document.activeElement).toBe($('h1'));
    expect($('.nv[aria-current="page"]').textContent).toBe('Fleet');
    await vi.waitFor(() => {
      expect(document.querySelector('.wlist')).not.toBeNull();
    });
    // Changing pages only changes the watch; no page data is fetched over HTTP.
    expect(fetch.mock.calls.slice(calls)).toEqual([]);

    window.history.back();
    await vi.waitFor(() => {
      expect($('h1').textContent).toBe('Overview');
    });
    expect($('.nv[aria-current="page"]').textContent).toBe('Overview');
    expect(fetch.mock.calls.slice(calls)).toEqual([]);
  });

  it('signs out', async () => {
    const { $, navigate, fetch, socket } = start('/', (url) => json(200, url === '/api/logout' ? { ok: true } : REAL));
    socket().h.open();
    await loaded();
    $('.linkbtn').click();
    await vi.waitFor(() => {
      expect(navigate).toHaveBeenCalledWith('/login');
    });
    const logout = fetch.mock.calls.find(([url]) => url === '/api/logout');
    expect(logout?.[1].headers).toMatchObject({ 'X-Andaime-Request': '1' });
  });

  it('opens the drawer as a modal: focus inside, Tab wraps, Esc and the backdrop close it', async () => {
    const { $, screen, socket } = start('/', () => json(200, REAL), true);
    socket().h.open();
    await loaded();
    const menu = $('.menu-btn');
    const side = $('#sidebar');
    expect(menu.getAttribute('aria-expanded')).toBe('false');
    expect(menu.getAttribute('aria-controls')).toBe('sidebar');

    menu.click();
    expect(menu.getAttribute('aria-expanded')).toBe('true');
    expect(side.getAttribute('role')).toBe('dialog');
    expect(side.getAttribute('aria-modal')).toBe('true');
    expect($('main').hasAttribute('inert')).toBe(true);
    expect(document.activeElement).toBe($('.nv[aria-current="page"]'));

    const focusables = Array.from(side.querySelectorAll<HTMLElement>('a[href], button:not([tabindex="-1"])'));
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    last?.focus();
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true }));
    expect(document.activeElement).toBe(first);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true }));
    expect(document.activeElement).toBe(last);

    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(menu.getAttribute('aria-expanded')).toBe('false');
    expect(side.hasAttribute('role')).toBe(false);
    expect($('main').hasAttribute('inert')).toBe(false);
    expect(document.activeElement).toBe(menu);

    menu.click();
    $('.backdrop').click();
    expect(menu.getAttribute('aria-expanded')).toBe('false');

    // Following a link closes it and moves focus to the new page.
    menu.click();
    $('.nv[href="/tasks"]').click();
    expect(menu.getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe($('h1'));

    // Widening the screen past the breakpoint closes it.
    menu.click();
    screen.setNarrow(false);
    expect(menu.getAttribute('aria-expanded')).toBe('false');
    expect($('main').hasAttribute('inert')).toBe(false);
  });

  it('never opens the drawer on a wide screen, where the sidebar is always shown', async () => {
    const { $, socket } = start('/', () => json(200, REAL));
    socket().h.open();
    await loaded();
    $('.menu-btn').click();
    expect($('.menu-btn').getAttribute('aria-expanded')).toBe('false');
    expect($('main').hasAttribute('inert')).toBe(false);
  });

  it('switches the theme with the radio group and the arrow keys', async () => {
    const { $, socket } = start('/', () => json(200, REAL));
    socket().h.open();
    await loaded();
    const radios = Array.from(document.querySelectorAll<HTMLButtonElement>('.themes [role="radio"]'));
    expect(radios.map((r) => r.getAttribute('aria-checked'))).toEqual(['false', 'false', 'true']);
    expect(radios.map((r) => r.tabIndex)).toEqual([-1, -1, 0]);
    radios[2]?.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
    expect(document.documentElement.classList.contains('th-light')).toBe(true);
    expect(document.activeElement).toBe(radios[0]);
    expect(localStorage.getItem('andaime-theme')).toBe('light');
    radios[0]?.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }));
    expect(document.activeElement).toBe(radios[2]);
    radios[2]?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }));
    radios[0]?.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    expect(document.documentElement.className).toContain('th-dark');
    expect(radios.map((r) => r.getAttribute('aria-checked'))).toEqual(['false', 'true', 'false']);
    expect($('.skip-link').getAttribute('href')).toBe('#main');
    expect($('main').id).toBe('main');
  });
});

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
