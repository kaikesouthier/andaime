// What of the work the Overview shows: what works, who works, and the newest pages.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AppState } from './store.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO, NOW, OUTCOMES, REAL, withChanges, withoutOutcomes } from './test/fixtures.ts';
import { endPages, setup, state, text } from './test/overview.ts';
import type { Shot } from './types.ts';

afterEach(endPages);

describe('What works on the Overview', () => {
  it('is not there for a project without outcomes', () => {
    const { page, $ } = setup();
    for (const o of [null, withoutOutcomes(DEMO), REAL]) {
      page.update(state(o));
      expect($('.outcomes').hasAttribute('hidden')).toBe(true);
      expect($('[aria-labelledby="pg-h"]').hasAttribute('hidden')).toBe(true);
    }
  });

  it('shows how many work, and the one it is about with its steps and its task', () => {
    const { page, $ } = setup({ href: (path, params) => `${path}?task=${params?.['task'] ?? ''}` });
    page.update(state(DEMO));
    const card = $('[aria-labelledby="pg-h"]');
    expect(text(card)).toBe(
      'What works1 of 3A customer orders a plan and gets a website that answers2 of 6 steps work · builder-02 is working on itSee all 3',
    );
    const segs = (sel: string): string[] => Array.from($(sel).children, (s) => s.className);
    expect(segs('.pg-all')).toEqual(['oc-seg sg-ok', 'oc-seg sg-at', 'oc-seg sg-rest']);
    expect($('.pg-all').getAttribute('aria-label')).toBe('1 of 3 work');
    expect(segs('.pg-steps')).toHaveLength(6);
    expect(card.querySelector('a')?.getAttribute('href')).toBe('/tasks?task=T-171');
    // While it is tried there is no one to link to.
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, running: { id: 'A3', since: NOW } } })));
    expect(text($('.pg-now'))).toBe('A customer asks for help and reads the answer0 of 3 steps work · being tried now');
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, list: OUTCOMES.list.filter((o) => o.id !== 'A2') } })));
    expect(text($('.pg-now'))).toBe('A customer asks for help and reads the answerNot tried yet · research-01 writes its test');
    // Nothing left to do: only the bar stays.
    const works = OUTCOMES.list.map((x) => ({ ...x, state: 'works' }));
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, works: 3, list: works } })));
    expect(text(card)).toBe('What works3 of 3See all 3');
  });

  it('links its task in the project, and keeps "12 min ago" true while no news comes', () => {
    vi.useFakeTimers();
    try {
      let now = NOW;
      const { page, $ } = setup({ now: () => now, href: (path, params) => `/p/shop${path}?task=${params?.['task'] ?? ''}` });
      const list = OUTCOMES.list.map((o) => ({ ...o, at: o.at === null ? null : NOW - 60_000 }));
      page.update(state(withChanges(REAL, { outcomes: { ...OUTCOMES, list } })));
      expect($('.oc-do:not([hidden]) a').getAttribute('href')).toBe('/p/shop/tasks?task=T-171');
      expect(text($('.oc-line:not([hidden])'))).toBe('Works, tried 1 min ago');
      now += 5 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($('.oc-line:not([hidden])'))).toBe('Works, tried 6 min ago');
    } finally {
      vi.useRealTimers();
    }
  });

  it('bursts good news once, and none that is older than the page', () => {
    const { page, $$ } = setup();
    const news = (seq: number): Partial<AppState> => ({
      pops: {
        seq,
        list: [{ key: 'outcome:A1', tone: 'good', title: 'Works now', detail: '', agent: null, target: { kind: 'page', path: '/', params: {} }, outcome: { id: 'A1', steps: [3], works: true } }],
      },
    });
    page.update(state(DEMO, news(1)));
    expect($$('.oc-pop')).toHaveLength(0);
    page.update(state(DEMO, news(2)));
    // Folded, the full list bursts nothing: the segment of the card does.
    expect($$('.oc-pop')).toHaveLength(1);
    expect($$('.pg-all > :first-child .oc-pop')).toHaveLength(1);
    ($$('.ov-more')[0] as HTMLDetailsElement).open = true;
    page.update(state(DEMO, news(3)));
    expect($$('.oc-pop').length).toBeGreaterThan(2);
    const rings = $$('.oc-pop');
    page.update(state(DEMO, news(3)));
    expect($$('.oc-pop')).toEqual(rings);
  });
});

describe('Who works', () => {
  const seats = { total: 30, working: 8, free: 22, why: '2 goals are being built, nothing else is left to do', fault: false };

  it('is said in one line under the title, and stands out once it is a fault', () => {
    const { page, $ } = setup();
    page.update(state(withChanges(DEMO, { demo: false, seats })));
    expect(text($('.ov-seats'))).toBe('8 agents work, 22 are free: 2 goals are being built, nothing else is left to do');
    expect($('.ov-seats').classList.contains('is-fault')).toBe(false);
    page.update(state(withChanges(DEMO, { demo: false, seats: { ...seats, fault: true } })));
    expect($('.ov-seats').classList.contains('is-fault')).toBe(true);
    // A controller that does not say it leaves no empty line.
    page.update(state(withChanges(DEMO, { demo: false })));
    expect($('.ov-seats').hasAttribute('hidden')).toBe(true);
  });
});

describe('Newest pages', () => {
  const shot = (page: string, at: number, ...labels: string[]): Shot => ({
    page,
    at,
    agent: 'builder-02',
    task: 'T-171',
    pictures: labels.map((label) => ({ file: `${page.replace(/\W+/g, '')}${label.length}.jpg`, label })),
  });

  it('shows each page as it looked last, and opens it large among the others', () => {
    vi.useFakeTimers();
    try {
      let now = NOW;
      const { page, $, $$ } = setup({ project: 'shop', now: () => now });
      page.update(state(DEMO));
      expect($('.ov-shots').hasAttribute('hidden')).toBe(true);
      const shots = [
        shot('/', NOW - 60_000, '/en at 1440 px, light, in 2 columns to read from left to right', '/en at 375 px, light'),
        shot('/web-hosting', NOW - 3_600_000, '/en/web-hosting at 1440 px, light'),
      ];
      page.update(state(withChanges(DEMO, { demo: false, shots })));
      expect($$('.ov-row h2').map(text)).toEqual(['What works', 'Needs you', 'Newest pages']);
      expect($$('.shot').map(text)).toEqual(['Home1 min ago', 'Web hosting1 h ago']);
      const imgs = $$('.shot img') as HTMLImageElement[];
      // The top of a long page, which its picture lays out in columns.
      expect(imgs.map((i) => i.style.width)).toEqual(['200%', '100%']);
      expect(imgs[1]?.getAttribute('src')).toMatch(/^\/api\/pictures\/webhosting\d+\.jpg\?project=shop$/);
      now += 5 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($$('.shot')[0])).toBe('Home6 min ago');
      // One the controller no longer keeps leaves no hole.
      imgs[0]?.dispatchEvent(new Event('error'));
      expect($$('.shots > li').map((li) => li.hasAttribute('hidden'))).toEqual([true, false]);
      polyfillDialog();
      $$('.shot')[1]?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      expect(openDialogEl().querySelector('.pv-t')?.textContent).toBe('/en/web-hosting at 1440 px, light (3 of 3)');
      openDialogEl().close();
    } finally {
      vi.useRealTimers();
    }
  });
});
