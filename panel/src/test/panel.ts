// What the tests of the running panel share: the panel in the page, on a fake live socket.

import { expect, vi } from 'vitest';
import type { Mock } from 'vitest';
import type { FetchFn } from '../api.ts';
import { startPanel } from '../panel.ts';
import type { Panel } from '../panel.ts';
import { startTheme } from '../theme.ts';
import type { ThemeController } from '../theme.ts';
import { loadPage } from './html.ts';
import { fakeLive } from './live-server.ts';
import type { FakeSocket } from './live-server.ts';
import { fakeScreen } from './media.ts';
import type { FakeScreen } from './media.ts';

export const json = (status: number, body: unknown): Response => new Response(JSON.stringify(body), { status });

export let panel: Panel | null = null;
let theme: ThemeController | null = null;

/** A started panel, and what a test does with it. */
export interface Started {
  readonly fetch: Mock<FetchFn>;
  readonly sockets: FakeSocket[];
  /** The socket opened last. */
  readonly socket: () => FakeSocket;
  readonly navigate: Mock<(url: string) => void>;
  readonly screen: FakeScreen;
  readonly $: (sel: string) => HTMLElement;
  readonly theme: ThemeController;
}

export function start(path: string, respond: (url: string, init: RequestInit) => Response | Promise<Response>, narrow = false): Started {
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

/** Until the panel shows its page. */
export const loaded = async (): Promise<void> => {
  await vi.waitFor(() => {
    expect(document.getElementById('app')?.classList.contains('is-loading')).toBe(false);
  });
};

/** Stops the panel while its test still runs. */
export function stopPanel(): void {
  panel?.stop();
  panel = null;
}

/** Ends the panel of a test, after it. */
export function endPanel(): void {
  stopPanel();
  theme?.dispose();
  theme = null;
}
