// The running panel in a tab that is hidden, shown again, or thrown away by the browser.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { REAL } from './test/fixtures.ts';
import { endPanel, json, loaded, panel, start } from './test/panel.ts';
import type { Overview } from './types.ts';

beforeEach(() => {
  vi.useRealTimers();
});

afterEach(endPanel);

describe('the panel in a tab that is hidden and shown', () => {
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
