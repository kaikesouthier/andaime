// axe-core on the rendered Overview (sample data and a real run), the Agents, Tasks, Fleet and
// Providers pages and a dialog, the skeletons, a placeholder page with the drawer open, and the
// sign-in page, in both themes. jsdom computes no colors, so contrast is not checked here.

import axe from 'axe-core';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { SocketHandlers } from './live.ts';
import { startLogin } from './login-form.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { AGENTS, FLEET, PROVIDERS, TASKS, agentDetail, taskDetail } from './test/demo.ts';
import { polyfillDialog } from './test/dialog.ts';
import { DEMO, OUTCOMES, REAL } from './test/fixtures.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { applyTheme, startTheme } from './theme.ts';
import type { Theme, ThemeController } from './theme.ts';
import type { Overview } from './types.ts';

const LOOKS: readonly Theme[] = ['light', 'dark'];

async function violations(): Promise<string[]> {
  const result = await axe.run(document, {
    resultTypes: ['violations'],
    rules: { 'color-contrast': { enabled: false } },
  });
  return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
}

let panel: Panel | null = null;
let theme: ThemeController | null = null;

function start(path: string, fetch: (url: string) => Promise<Response>, narrow = false): { socket: () => SocketHandlers | undefined } {
  fakeScreen(narrow);
  loadPage('index');
  window.history.replaceState(null, '', path);
  const live = fakeLive((url) => fetch(url));
  theme = startTheme(window);
  panel = startPanel({
    win: window,
    theme,
    fetch,
    navigate: vi.fn(),
    socket: live.factory,
  });
  return { socket: () => live.sockets[0]?.h };
}

async function renderPanel(path: string, data: Overview, look: Theme, narrow = false): Promise<SocketHandlers | undefined> {
  const { socket } = start(path, () => Promise.resolve(new Response(JSON.stringify(data), { status: 200 })), narrow);
  applyTheme(document.documentElement, look);
  const handlers = socket();
  handlers?.open();
  await vi.waitFor(() => {
    expect(document.getElementById('app')?.classList.contains('is-loading')).toBe(false);
  });
  return handlers;
}

/** The demo controller: every `GET /api/*?demo=1` answered from the sample run. */
function demoApi(url: string): Promise<Response> {
  const path = url.replace(/\?.*$/, '');
  const agent = /^\/api\/agents\/(.+)$/.exec(path)?.[1];
  const task = /^\/api\/tasks\/(.+)$/.exec(path)?.[1];
  const pages: Readonly<Record<string, unknown>> = {
    '/api/workers': FLEET.workers,
    '/api/tokens': FLEET.tokens,
    '/api/updates': FLEET.updates,
    '/api/providers': PROVIDERS,
  };
  const body =
    pages[path] ??
    (path === '/api/agents'
      ? AGENTS
      : path === '/api/tasks'
        ? TASKS
        : agent !== undefined
          ? agentDetail(decodeURIComponent(agent))
          : task !== undefined
            ? taskDetail(decodeURIComponent(task))
            : DEMO);
  return Promise.resolve(new Response(JSON.stringify(body), { status: 200 }));
}

async function renderDemo(path: string, look: Theme, sel: string, text: string): Promise<void> {
  const { socket } = start(path, demoApi);
  applyTheme(document.documentElement, look);
  socket()?.open();
  await vi.waitFor(() => {
    expect(document.querySelector(sel)?.textContent).toBe(text);
  });
}

afterEach(() => {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
});

describe('accessibility (axe-core)', () => {
  for (const look of LOOKS) {
    it(`Overview with the sample run, ${look}`, async () => {
      await renderPanel('/?demo', DEMO, look);
      expect(await violations()).toEqual([]);
    });

    it(`what works, with a try going on, rows open and a fold, ${look}`, async () => {
      const more = ['B1', 'B2', 'B3'].map((id) => ({ ...OUTCOMES.list[0], id }));
      const outcomes = { ...OUTCOMES, works: 4, total: 6, resting: true, running: { id: 'A3', since: 0 }, list: [...OUTCOMES.list, ...more] } as Overview['outcomes'];
      await renderPanel('/?demo', { ...DEMO, ...(outcomes ? { outcomes } : {}) }, look);
      const fold = document.querySelector<HTMLDetailsElement>('.oc-fold');
      if (fold) fold.open = true;
      document.querySelectorAll<HTMLButtonElement>('.oc-b').forEach((b) => {
        b.click();
      });
      expect(document.querySelectorAll('.oc-b[aria-expanded="true"]')).toHaveLength(6);
      expect(await violations()).toEqual([]);
    });

    it(`Overview of a young real run, ${look}`, async () => {
      await renderPanel('/', REAL, look);
      expect(await violations()).toEqual([]);
    });

    it(`the Overview with the drawer open, ${look}`, async () => {
      await renderPanel('/?demo', DEMO, look, true);
      document.querySelector<HTMLButtonElement>('.menu-btn')?.click();
      expect(document.querySelector('.menu-btn')?.getAttribute('aria-expanded')).toBe('true');
      expect(await violations()).toEqual([]);
    });

    it(`sign-in page, ${look}`, async () => {
      loadPage('login');
      applyTheme(document.documentElement, look);
      startLogin({ doc: document, fetch: vi.fn(), go: vi.fn() });
      expect(await violations()).toEqual([]);
    });
  }

  for (const look of LOOKS) {
    it(`Agents page with the sample run, ${look}`, async () => {
      await renderDemo('/agents?demo', look, '.adetail h2', 'builder-17');
      expect(await violations()).toEqual([]);
    });

    it(`Tasks page with the sample run, ${look}`, async () => {
      await renderDemo('/tasks?demo', look, '.tdetail h2', 'Checkout page');
      expect(await violations()).toEqual([]);
    });

    it(`Fleet page with the sample run, ${look}`, async () => {
      await renderDemo('/fleet?demo', look, '.wdetail h2', 'w-01');
      expect(document.querySelectorAll('.wlist .wrow').length).toBeGreaterThan(0);
      expect(await violations()).toEqual([]);
    });

    it(`Fleet page on a narrow screen with the drawer open, ${look}`, async () => {
      fakeScreen(true);
      await renderDemo('/fleet?demo&worker=w-05', look, '.wdetail h2', 'w-05');
      document.querySelector<HTMLButtonElement>('.menu-btn')?.click();
      expect(await violations()).toEqual([]);
    });

    it(`Providers page with the sample run, ${look}`, async () => {
      await renderDemo('/providers?demo', look, '.pv-set h2', 'driftwood settings');
      expect(await violations()).toEqual([]);
    });

    it(`a dialog over the Fleet page, ${look}`, async () => {
      polyfillDialog();
      await renderDemo('/fleet?demo&worker=w-02', look, '.wdetail h2', 'w-02');
      Array.from(document.querySelectorAll<HTMLButtonElement>('.wdetail .btn')).find((b) => b.textContent === 'Revoke')?.click();
      expect(document.querySelector('dialog[open]')).not.toBeNull();
      expect(await violations()).toEqual([]);
    });

    it(`a dialog over the Agents page, ${look}`, async () => {
      polyfillDialog();
      await renderDemo('/agents?demo', look, '.adetail h2', 'builder-17');
      Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent === 'New agent')?.click();
      expect(document.querySelector('dialog[open]')).not.toBeNull();
      expect(await violations()).toEqual([]);
    });
  }

  it('the Agents, Tasks, Fleet and Providers skeletons before data', async () => {
    for (const path of ['/agents', '/tasks', '/fleet', '/providers']) {
      start(path, () => new Promise<Response>(() => undefined));
      expect(document.querySelector('.busy')).not.toBeNull();
      expect(await violations()).toEqual([]);
      panel?.stop();
    }
  });

  it('the error banner when a page cannot load', async () => {
    const { socket } = start('/', () => Promise.resolve(new Response('{"error":"database is locked"}', { status: 500 })));
    socket()?.open();
    await vi.waitFor(() => {
      expect(document.querySelector('.alert:not([hidden])')).not.toBeNull();
    });
    expect(await violations()).toEqual([]);
  });

  it('the Overview skeleton before data', async () => {
    start('/', () => new Promise<Response>(() => undefined));
    expect(document.getElementById('app')?.classList.contains('is-loading')).toBe(true);
    expect(await violations()).toEqual([]);
  });
});
