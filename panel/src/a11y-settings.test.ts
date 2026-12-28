// axe-core on the Network, Playbooks, Skills, Settings and All work pages with the sample run, with a
// dialog open, and as skeletons, in both themes. jsdom computes no colors, so contrast is not
// checked here.

import axe from 'axe-core';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { pagesApi } from './test/demo-pages.ts';
import { polyfillDialog } from './test/dialog.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { applyTheme, startTheme } from './theme.ts';
import type { Theme, ThemeController } from './theme.ts';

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

function start(path: string, look: Theme, fetch: (url: string) => Promise<Response>, open = true): void {
  fakeScreen(false);
  loadPage('index');
  window.history.replaceState(null, '', path);
  theme = startTheme(window);
  applyTheme(document.documentElement, look);
  const live = fakeLive((url) => fetch(url));
  panel = startPanel({ win: window, theme, fetch, navigate: vi.fn(), socket: live.factory });
  if (open) live.sockets[0]?.h.open();
}

const demo = (url: string): Promise<Response> => Promise.resolve(pagesApi(url));
const button = (label: string): HTMLButtonElement | undefined =>
  Array.from(document.querySelectorAll<HTMLButtonElement>('.page button')).find((b) => b.textContent === label);

afterEach(() => {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
  document.body.replaceChildren();
});

describe('accessibility of these pages (axe-core)', () => {
  for (const look of LOOKS) {
    it(`Network with the sample run, ${look}`, async () => {
      start('/network?demo&profile=builders-allowlist', look, demo);
      await vi.waitFor(() => {
        expect(document.querySelector('#pd-h')?.textContent).toBe('builders-allowlist');
      });
      expect(await violations()).toEqual([]);
    });

    it(`All work with the sample projects, and before they came, ${look}`, async () => {
      let come: () => void = () => undefined;
      const held = new Promise<void>((r) => (come = r));
      start('/all?demo', look, (url) => (url.startsWith('/api/all') ? held.then(() => pagesApi(url)) : demo(url)));
      await vi.waitFor(() => {
        expect(document.querySelector('.page[aria-busy=true] h1')?.textContent).toBe('All work');
      });
      expect(await violations()).toEqual([]);
      come();
      await vi.waitFor(() => {
        expect(document.querySelectorAll('.wr')).toHaveLength(5);
      });
      document.querySelector<HTMLElement>('.dq summary')?.click();
      expect(await violations()).toEqual([]);
    });

    it(`Playbooks with the sample run, ${look}`, async () => {
      start('/improve?demo', look, demo);
      await vi.waitFor(() => {
        expect(document.querySelector('.pb-text')?.textContent).toMatch(/^Build web pages/);
      });
      expect(await violations()).toEqual([]);
    });

    it(`Skills with the sample run, a search and one opened with each part, ${look}`, async () => {
      start('/skills?demo', look, demo);
      await vi.waitFor(() => {
        expect(document.querySelectorAll('.sk-card h3').length).toBeGreaterThan(20);
      });
      expect(await violations()).toEqual([]);
      const input = document.querySelector<HTMLInputElement>('.search-inp');
      if (input) input.value = 'cooking';
      input?.dispatchEvent(new Event('input'));
      expect(await violations()).toEqual([]);
      if (input) input.value = '';
      input?.dispatchEvent(new Event('input'));
      Array.from(document.querySelectorAll<HTMLAnchorElement>('.sk-card a')).find((a) => a.textContent === 'Databases')?.click();
      expect(window.location.search).toBe('?demo&skill=databases');
      await vi.waitFor(() => {
        expect(document.querySelector('.md')?.textContent).toContain('Read the schema');
      });
      expect(document.activeElement?.tagName).toBe('H1');
      expect(await violations()).toEqual([]);
      button('Locks')?.click();
      expect(window.location.search).toBe('?demo&skill=databases&part=locks');
      expect(await violations()).toEqual([]);
    });

    it(`Settings with the sample run and the token dialog, ${look}`, async () => {
      polyfillDialog();
      start('/settings?demo', look, demo);
      await vi.waitFor(() => {
        expect(document.querySelector('.set-run dd')?.textContent).toBe('hostforge');
      });
      expect(await violations()).toEqual([]);
      button('New token')?.click();
      const uses = document.querySelector<HTMLInputElement>('dialog[open] input[inputmode=numeric]');
      if (uses) uses.value = '0';
      // A wrong field, as the dialog shows it.
      document.querySelector('dialog[open] form')?.dispatchEvent(new Event('submit', { cancelable: true }));
      await new Promise((r) => setTimeout(r, 0));
      expect(document.querySelector('dialog[open] [aria-invalid=true]')).not.toBeNull();
      expect(await violations()).toEqual([]);
    });
  }

  it('the pages’ skeletons before data', async () => {
    for (const path of ['/network', '/improve', '/skills', '/skills?skill=databases', '/settings']) {
      start(path, 'light', (url) => (url === '/api/overview' ? demo(url) : new Promise<Response>(() => undefined)), false);
      await vi.waitFor(() => {
        expect(document.querySelector('.page[aria-busy=true], .page [aria-busy=true]')).not.toBeNull();
      });
      expect(await violations()).toEqual([]);
      panel?.stop();
    }
  });
});
