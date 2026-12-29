import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { polyfillDialog } from './test/dialog.ts';
import { DEMO, REAL } from './test/fixtures.ts';
import { endPanel, json, loaded, panel, start, stopPanel } from './test/panel.ts';
import type { MeshAgent, Overview, RecentEvent } from './types.ts';

beforeEach(() => {
  vi.useRealTimers();
});

afterEach(endPanel);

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
    stopPanel();
    expect(spy).toHaveBeenCalledTimes(1);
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
