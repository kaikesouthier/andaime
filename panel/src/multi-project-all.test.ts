// "All work" in the running panel: its address, its place in the navigation and its live changes.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { ALL } from './test/demo-pages.ts';
import { PROJECTS, boot, endPanel, json, multiApi, shown } from './test/multi-project.ts';
import { visibleText } from './test/page.ts';

afterEach(endPanel);

describe('all work', () => {
  const page = { projects: ALL.projects.filter((p) => ['hostforge', 'clinic'].includes(p.id)), workers: [], numbers: null };
  const withAll = (): ReturnType<typeof multiApi> => {
    const api = multiApi();
    return (url, init) => (url.startsWith('/api/all') ? json(200, page) : api(url, init));
  };
  const nav = (): HTMLElement | null => document.querySelector('[data-nav="all"]');

  it('has an address without a project, stands above the project’s pages, and opens a project', async () => {
    const t = boot('/all', withAll());
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(window.location.pathname).toBe('/all');
    expect(t.watchFrames().at(-1)).toMatchObject({ page: 'all' });
    expect(nav()?.hidden).toBe(false);
    expect(nav()?.compareDocumentPosition(t.$('[data-nav="project"]'))).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
    expect(t.$('[data-nav="all"] a').getAttribute('aria-current')).toBe('page');
    t.$('.wr[href="/p/hostforge/"]').click();
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(window.location.pathname).toBe('/p/hostforge/');
    t.$('[data-nav="all"] a').click();
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(window.location.pathname).toBe('/all');
  });

  it('is not in the navigation of somebody with one project', async () => {
    boot('/', multiApi({ projects: PROJECTS.slice(0, 1) }));
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(nav()?.hidden).toBe(true);
  });

  it('takes only what changed, and says so when it cannot come', async () => {
    const t = boot('/all', withAll());
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    const clinic = page.projects.find((p) => p.id === 'clinic');
    if (!clinic) throw new Error('no clinic');
    const push = (msg: unknown): void => {
      t.socket().h.message(JSON.stringify(msg));
    };
    push({ type: 'all_changes', data: { projects: [{ id: 'clinic', head: { ...clinic.head, working: 1 }, desk: { cards: [], asks: [] } }], removed: ['hostforge'] } });
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(1);
    });
    expect(t.$('.ov-now').textContent).toBe('1 agent at work in 1 project');
    expect(t.$('.all-desk').hidden).toBe(true);

    push({ type: 'page_error', page: 'all', detail: null, error: 'the store is full', status: 500 });
    await vi.waitFor(() => {
      expect(t.$('.page').textContent).toContain('the store is full');
    });
    expect(document.querySelectorAll('.wr')).toHaveLength(1);
    const before = t.watchFrames().length;
    Array.from(document.querySelectorAll<HTMLButtonElement>('.page button')).find((b) => /again|retry/i.test(b.textContent))?.click();
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(t.watchFrames().length).toBeGreaterThan(before);
    expect(visibleText(t.$('.page'))).not.toContain('the store is full');
  });
});
