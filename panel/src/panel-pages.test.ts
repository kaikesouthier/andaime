// The Network, Playbooks, Skills and Settings pages in the running panel: each loads its data
// from the controller, watches its page on the live socket, and follows the pushes.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { NETWORK, pagesApi } from './test/demo-pages.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { startTheme } from './theme.ts';
import type { ThemeController } from './theme.ts';

let panel: Panel | null = null;
let theme: ThemeController | null = null;

function start(path: string, respond: (url: string) => Response | Promise<Response> = pagesApi) {
  fakeScreen(false);
  loadPage('index');
  window.history.replaceState(null, '', path);
  const fetch = vi.fn<FetchFn>((url) => Promise.resolve(respond(url)));
  const live = fakeLive((url) => respond(url));
  const sockets = live.sockets;
  const navigate = vi.fn<(url: string) => void>();
  theme = startTheme(window);
  panel = startPanel({
    win: window,
    theme,
    fetch,
    navigate,
    socket: live.factory,
  });
  const socket = () => {
    const s = sockets.at(-1);
    if (!s) throw new Error('no socket');
    return s;
  };
  const watched = (): unknown[] => socket().send.mock.calls.map(([text]) => JSON.parse(text) as unknown);
  const watchFrames = (): unknown[] => watched().filter((m) => (m as { type?: string }).type === 'watch');
  return { fetch, socket, sockets, navigate, watched, watchFrames };
}

afterEach(() => {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
});

const text = (sel: string): string | null | undefined => document.querySelector(sel)?.textContent;

describe('these pages in the panel', () => {
  it('Network loads its page from the live watch, and follows the pushes', async () => {
    const { fetch, socket, watched } = start('/network?demo');
    socket().h.open();
    expect(watched()).toEqual([{ type: 'watch', page: 'network', detail: null }]);
    await vi.waitFor(() => {
      expect(text('#pd-h')).toBe('research-pool');
    });
    expect(fetch).not.toHaveBeenCalled();
    expect(document.title).toBe('Andaime · Network');
    socket().h.message(JSON.stringify({ type: 'network', data: { ...NETWORK, profiles: NETWORK.profiles.slice(1) } }));
    expect(text('#pd-h')).toBe('builders-allowlist');
  });

  it('Playbooks loads its page and its texts over the live socket', async () => {
    const { fetch, socket, watched } = start('/improve?demo');
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.pb-text')?.textContent).toMatch(/^Build web pages/);
    });
    expect(fetch).not.toHaveBeenCalled();
    const requests = watched().filter((m) => (m as { type: string; op?: string }).type === 'request' && (m as { op?: string }).op === 'playbook_text');
    expect(requests).toHaveLength(2);
    for (const r of requests) expect((r as { args: { name: string } }).args.name).toBe('build-web');
  });

  it('Skills are asked for, and say so when they cannot load', async () => {
    let down = true;
    const { fetch, socket } = start('/skills?demo', (url) => (down && url.startsWith('/api/skills') ? new Response('{"error":"database is locked"}', { status: 500 }) : pagesApi(url)));
    socket().h.open();
    await vi.waitFor(() => {
      expect(text('.page-skills .alert')).toBe('Could not load the skills.database is lockedRetry');
    });
    expect(document.title).toBe('Andaime · Skills');
    down = false;
    document.querySelector<HTMLButtonElement>('.page-skills .alert button')?.click();
    await vi.waitFor(() => {
      expect(text('.sk-card h3')).toBe('Backend');
    });
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/api/skills?demo=1', '/api/skills?demo=1']);
  });

  it('a skill that is not there is said to be missing', async () => {
    const { socket } = start('/skills?demo&skill=cooking');
    socket().h.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.page-skills > .empty:not([hidden])')?.textContent).toMatch(/^There is no skill of this name\./);
    });
  });

  it('Settings loads its page from the watch, and signs out as the sidebar does', async () => {
    const { fetch, socket, navigate, watchFrames } = start('/settings');
    socket().h.open();
    expect(watchFrames()).toEqual([{ type: 'watch', page: 'settings', detail: null }]);
    await vi.waitFor(() => {
      expect(text('.set-run dd')).toBe('hostforge');
    });
    const signOut = Array.from(document.querySelectorAll<HTMLButtonElement>('.set-owner button')).find((b) => b.textContent === 'Sign out');
    signOut?.click();
    await vi.waitFor(() => {
      expect(navigate).toHaveBeenCalledWith('/login');
    });
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/api/logout']);
  });

  it('Retry asks the live socket to watch the page again', async () => {
    let first = true;
    const { socket, watched, watchFrames } = start('/settings', (url) => {
      if (url === '/api/settings' && first) {
        first = false;
        return new Promise<Response>(() => undefined);
      }
      return pagesApi(url);
    });
    socket().h.open();
    await vi.waitFor(() => {
      expect(watchFrames()).toEqual([{ type: 'watch', page: 'settings', detail: null }]);
    });
    panel?.store.set({ settingsError: 'Database locked.' });
    await vi.waitFor(() => {
      expect(text('.page-settings .alert span')).toBe('Database locked.');
    });
    const before = watched().length;
    Array.from(document.querySelectorAll<HTMLButtonElement>('.page-settings .alert button'))[0]?.click();
    await vi.waitFor(() => {
      expect(text('.set-run dd')).toBe('hostforge');
    });
    expect(watched().length).toBeGreaterThan(before);
    expect(watchFrames().at(-1)).toEqual({ type: 'watch', page: 'settings', detail: null });
    expect(document.querySelector<HTMLElement>('.page-settings .alert')?.hidden).toBe(true);
  });

  it('re-sends the watch after a reconnect, with no HTTP page reads', async () => {
    const { fetch, socket, sockets, watched } = start('/improve');
    socket().h.open();
    await vi.waitFor(() => {
      expect(text('#pb-h')).toBe('build-web');
    });
    expect(fetch.mock.calls.filter(([url]) => url === '/api/improve')).toEqual([]);
    socket().h.close();
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => {
      expect(sockets).toHaveLength(2);
    });
    socket().h.open();
    expect(watched()).toContainEqual({ type: 'watch', page: 'improve', detail: null });
    expect(fetch.mock.calls.filter(([url]) => url === '/api/improve')).toEqual([]);
  });
});
