// The page "All work": its head, its rows, what needs the owner in any project, and the full mesh:
// who a dot is under the pointer, on the keyboard and after a tap.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { createAll } from './all.ts';
import { DEMO_NOW } from './format.ts';
import type { Page } from './page.ts';
import { adminMe } from './test/api.ts';
import { ALL } from './test/demo-pages.ts';
import { $, $$, appState, flush, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { AllPage } from './types.ts';

let page: Page | null = null;

function open(all: AllPage | null, over: { readonly allError?: string; readonly can?: (perm: string) => boolean } = {}): { readonly ctx: TestContext; readonly el: HTMLElement; readonly show: (next: AllPage | null, allError?: string | null) => void } {
  const ctx = { ...testContext('/all'), now: () => DEMO_NOW, ...(over.can ? { can: over.can } : {}) } as TestContext;
  const made = createAll(ctx);
  page = made;
  document.body.replaceChildren(made.el);
  const show = (next: AllPage | null, allError: string | null = over.allError ?? null): void => {
    made.update(appState({ all: next, allError, me: adminMe() }));
  };
  show(all);
  return { ctx, el: made.el, show };
}

const see = (now: boolean): void => {
  vi.spyOn(document, 'hidden', 'get').mockReturnValue(!now);
  document.dispatchEvent(new Event('visibilitychange'));
};

afterEach(() => {
  page?.destroy();
  page = null;
  vi.restoreAllMocks();
  document.body.replaceChildren();
});

describe('All work', () => {
  it('says how many are at work, what is done and what needs the owner, and has a row for each project', () => {
    const { el } = open(ALL);
    expect(visibleText($(el, '.hdr'))).toBe('All work 94 agents at work in 3 projects 3 things need you');
    const rows = $$(el, '.wr');
    expect(rows.map((r) => r.getAttribute('href'))).toEqual(['clinic', 'hostforge', 'bakery', 'ledger', 'kingdoms'].map((id) => `/p/${id}/`));
    expect(visibleText(rows[0])).toMatch(/^Riverside Clinic 3 need you 17 of 21 goals work 8 at work Landed .+ ago: Doctors see their week on one page$/);
    expect(visibleText(rows[4])).toBe('Paper Kingdoms 4 of 22 goals work 0 at work Paused');
  });

  it('answers a question in the project it belongs to', async () => {
    const { ctx, el } = open(ALL);
    const cards = $$(el, '.all-desk .dq');
    expect(cards).toHaveLength(3);
    expect(cards.every((c) => visibleText(c).startsWith('Riverside Clinic'))).toBe(true);
    const yes = must(Array.from(el.querySelectorAll<HTMLButtonElement>('.dq-o button')).find((b) => b.textContent.startsWith('Yes, with an email')));
    yes.click();
    await flush();
    expect(ctx.api.decide).toHaveBeenCalledWith(43, 'a', undefined, 'clinic');

    const ask = must(cards[2]);
    $(ask, 'button.self-start').click();
    must(ask.querySelector('textarea')).value = 'The one on the site';
    $(ask, 'form').dispatchEvent(new Event('submit', { cancelable: true, bubbles: true }));
    await flush();
    expect(ctx.api.answerOutcome).toHaveBeenCalledWith('R7', 'The one on the site', 'clinic');
  });

  it('says one calm line when nothing needs the owner, and what is missing while nothing came', () => {
    const calm = { ...ALL, projects: ALL.projects.filter((p) => p.id === 'bakery') };
    const { el, show } = open(null);
    expect(el.getAttribute('aria-busy')).toBe('true');
    expect($$(el, '.wr')).toHaveLength(0);
    show(calm);
    expect(el.getAttribute('aria-busy')).toBeNull();
    expect($$(el, '.wr')).toHaveLength(1);
    expect(visibleText(el)).toContain('Needs you Nothing needs you right now.');
    show({ projects: [], workers: [], numbers: null });
    expect($(el, '.ov-now').textContent).toBe('No projects yet');
  });

  it('shows the numbers skeleton while loading, hides it on an error with no data, and shows the numbers once they arrive', () => {
    const { el, show } = open(null);
    const nums = $(el, '.stats.all-n');
    expect(nums.hidden).toBe(false);
    expect(nums.classList.contains('is-loading')).toBe(true);
    expect(nums.getAttribute('aria-hidden')).toBe('true');
    expect($$(nums, '.card').every((c) => !c.hidden)).toBe(true);
    show(null, 'the store is full');
    expect(nums.hidden).toBe(true);
    show(null, null);
    expect(nums.hidden).toBe(false);
    expect(nums.classList.contains('is-loading')).toBe(true);
    show(ALL);
    expect(nums.hidden).toBe(false);
    expect(nums.classList.contains('is-loading')).toBe(false);
    expect(nums.getAttribute('aria-hidden')).toBeNull();
    expect(visibleText(nums)).toContain('Agents');
    // With the numbers already on screen, a failed refresh keeps them.
    show(ALL, 'refresh failed');
    expect(nums.hidden).toBe(false);
    expect(visibleText(nums)).toContain('Agents');
  });

  it('shows why it did not come, with a way to try again', () => {
    const { ctx, el } = open(null, { allError: 'the store is full' });
    expect(visibleText(el)).toContain('the store is full');
    expect(el.getAttribute('aria-busy')).toBeNull();
    must(Array.from(el.querySelectorAll('button')).find((b) => /again|retry/i.test(b.textContent))).click();
    expect(ctx.retry).toHaveBeenCalledOnce();
  });

  it('draws nothing while nobody sees the tab, and all of it once they do', () => {
    const { el, show } = open(ALL);
    see(false);
    show({ ...ALL, projects: ALL.projects.slice(0, 2) });
    expect($$(el, '.wr')).toHaveLength(5);
    expect($$(el, '.band')).toHaveLength(5);
    see(true);
    expect($$(el, '.wr')).toHaveLength(2);
    expect($$(el, '.band')).toHaveLength(2);
  });
});

describe('the full mesh', () => {
  const stage = (el: HTMLElement): HTMLElement => $(el, '.mesh-box');
  const key = (el: HTMLElement, k: string): void => {
    stage(el).dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true }));
  };
  const tip = (el: HTMLElement): string => visibleText($(el, '.m-tip'));

  it('has a band and an overseer for each project, every agent, and the workers once', () => {
    const { el } = open(ALL);
    expect($$(el, '.nr')).toHaveLength(ALL.projects.reduce((n, p) => n + p.agents.length, 0));
    expect($$(el, '.blab').map((g) => visibleText(g))).toEqual(['Sunday Bakery 34 of 44', 'Riverside Clinic 8 of 20', 'hostforge 52 of 64', 'Ledger CLI 0 of 12', 'Paper Kingdoms paused']);
    expect($$(el, '.hub')).toHaveLength(5);
    expect($$(el, '.wk').map((g) => g.getAttribute('data-worker'))).toEqual(ALL.workers.map((w) => w.id));
    expect($$(el, '.wk-off').map((g) => g.getAttribute('data-worker'))).toEqual(['w-07']);
    const rows = $$(el, '.all-mesh table tbody tr').map((tr) => visibleText(tr));
    expect(rows).toHaveLength(5);
    expect(rows[4]).toBe('Paper Kingdoms paused 16 0 0 0 0 0');
  });

  it('tells the keyboard who a dot is, and opens the agent in its own project', () => {
    const { ctx, el } = open(ALL);
    key(el, 'Home');
    expect(tip(el)).toMatch(/^Overseer Sunday Bakery Thinking/);
    key(el, 'ArrowRight');
    expect(tip(el)).toBe('audit-01 Sunday Bakery Free');
    while (!tip(el).startsWith('builder-01')) key(el, 'ArrowRight');
    expect(tip(el)).toBe('builder-01 Sunday Bakery Thinking T-102 · A customer can choose a pick-up hour');
    expect($(el, '.mesh-box .sr-only[aria-live]').textContent).toBe('builder-01, Sunday Bakery, Thinking, T-102 · A customer can choose a pick-up hour');
    key(el, 'Enter');
    expect(ctx.openWindow).toHaveBeenLastCalledWith('agent', 'bakery_builder-01', 'bakery');
    key(el, 'End');
    expect(tip(el)).toContain('w-07 worker Offline');
    key(el, 'Escape');
    expect($(el, '.m-tip').hidden).toBe(true);
  });

  it('makes the others step back while someone points at a project', () => {
    const { el } = open(ALL);
    const row = must($$(el, '.wr')[1]);
    row.dispatchEvent(new MouseEvent('pointerenter'));
    const back = (): (string | null)[] => $$(el, '.band[data-back]').map((b) => b.getAttribute('data-id'));
    expect(back()).toEqual(['bakery', 'clinic', 'ledger', 'kingdoms']);
    row.dispatchEvent(new MouseEvent('pointerleave'));
    expect(back()).toEqual([]);
  });
});
