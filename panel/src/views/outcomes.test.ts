import { afterEach, describe, expect, it, vi } from 'vitest';
import { DEMO_NOW } from '../format.ts';
import { OUTCOMES } from '../test/fixtures.ts';
import type { Outcome, Outcomes } from '../types.ts';
import { POP_MS } from './mesh-view.ts';
import { createOutcomes } from './outcomes.ts';

function setup() {
  const view = createOutcomes({ taskHref: (id) => `/tasks?demo&task=${id}` });
  document.body.replaceChildren(view.el);
  const show = (o: Outcomes | undefined): boolean => view.update(o, DEMO_NOW);
  const row = (says: string): HTMLElement => {
    const li = Array.from(view.el.querySelectorAll<HTMLElement>('.oc')).find((x) => x.querySelector('.oc-says')?.textContent.startsWith(says));
    if (!li) throw new Error(`no row "${says}"`);
    return li;
  };
  const button = (li: HTMLElement): HTMLButtonElement => {
    const b = li.querySelector<HTMLButtonElement>('.oc-b');
    if (!b) throw new Error('no button');
    return b;
  };
  return { view, show, row, button };
}

/** What a person sees or hears: the text without hidden parts, with white space collapsed. */
function text(el: Element | null): string {
  const walk = (n: Node): string =>
    n instanceof Element ? (n.hasAttribute('hidden') ? '' : Array.from(n.childNodes, walk).join('')) : (n.textContent ?? '');
  return el ? walk(el).replace(/\s+/g, ' ').trim() : '';
}

const change = (id: string, over: Partial<Outcome>, all: Partial<Outcomes> = {}): Outcomes => ({
  ...OUTCOMES,
  ...all,
  list: OUTCOMES.list.map((o) => (o.id === id ? { ...o, ...over } : o)),
});

/** `n` outcomes, all of them working but the last. */
const many = (n: number): Outcomes => {
  const [works, , untested] = OUTCOMES.list;
  if (!works || !untested) throw new Error('the sample run has three outcomes');
  const list = Array.from({ length: n - 1 }, (_, i) => ({ ...works, id: `W${String(i)}`, says: `Thing ${String(i)} works` }));
  return { ...OUTCOMES, works: n - 1, total: n, list: [...list, untested] };
};

afterEach(() => {
  vi.useRealTimers();
});

describe('What works', () => {
  it('shows no card without outcomes', () => {
    const { view, show } = setup();
    expect(show(undefined)).toBe(false);
    expect(view.el.hidden).toBe(true);
    expect(show({ ...OUTCOMES, works: 0, total: 0, list: [] })).toBe(false);
    expect(view.el.hidden).toBe(true);
    expect(show(OUTCOMES)).toBe(true);
    expect(view.el.hidden).toBe(false);
  });

  it('says at a glance how many work, where each stands and who is on it', () => {
    const { view, show, row } = setup();
    show(OUTCOMES);
    expect(text(view.el.querySelector('.ph'))).toBe('What works, one by one1 of 3 work');
    expect(Array.from(view.el.querySelectorAll('.oc-b'), text)).toEqual([
      'Works: A visitor makes an account and is still signed in after a restart',
      'Does not work yet: A customer orders a plan and gets a website that answers',
      'Not tried yet: A customer asks for help and reads the answer',
    ]);
    expect(text(row('A visitor').querySelector('.oc-m'))).toBe('Works, tried 12 min ago');
    const order = row('A customer orders');
    expect(text(order.querySelector('.oc-m'))).toBe(
      'Step 3 of 6 does not work yet: Picking a plan opens the checkout with that plan in it' +
        'Tried 8 min ago with a stand-in for Stripe' +
        'T-171 Plan picker · builder-02 is working on it',
    );
    expect(order.querySelector('.oc-do a')?.getAttribute('href')).toBe('/tasks?demo&task=T-171');
    expect(Array.from(order.querySelectorAll('.oc-seg'), (s) => s.className)).toEqual(['ok', 'ok', 'at', 'rest', 'rest', 'rest'].map((m) => `oc-seg sg-${m}`));
    expect(order.querySelector('.oc-bar')?.getAttribute('aria-label')).toBe('2 of 6 steps work');
    expect(text(row('A customer asks').querySelector('.oc-m'))).toBe('Not tried yetT-174 Write the test of A3: A customer asks for help and reads the answer · research-01 writes its test');
  });

  it('says when one is being tried, next to how it went last', () => {
    const { show, row } = setup();
    show({ ...OUTCOMES, running: { id: 'A2', since: DEMO_NOW - 40_000 } });
    expect(text(row('A customer orders').querySelector('.oc-m'))).toContain('Being tried now, started 40 s agoStep 3 of 6');
    show({ ...OUTCOMES, running: { id: 'A3', since: DEMO_NOW } });
    expect(text(row('A customer asks').querySelector('.oc-m'))).toBe('Being tried now, started just nowT-174 Write the test of A3: A customer asks for help and reads the answer · research-01 writes its test');
    expect(row('A customer orders').querySelector<HTMLElement>('.oc-live')?.hidden).toBe(true);
  });

  it('says that it rests, and marks the day everything works', () => {
    const { view, show } = setup();
    show(change('A2', { state: 'stuck', why: 'Two ways failed' }, { resting: true }));
    expect(text(view.el.querySelector('.oc-rest'))).toBe('Taking a break: some of what is left is tried again by itself, the rest waits for you.');
    show(OUTCOMES);
    expect(view.el.querySelector<HTMLElement>('.oc-rest')?.hidden).toBe(true);
    expect(view.el.querySelector('.oc-n')?.className).toBe('oc-n');
    show({ ...OUTCOMES, works: 3 });
    expect(view.el.querySelector('.oc-n')?.className).toBe('oc-n all');
  });

  it('opens to every step with its mark, what went wrong and what the product printed', () => {
    const { show, row, button } = setup();
    show(OUTCOMES);
    const li = row('A customer orders');
    const b = button(li);
    const body = document.getElementById(b.getAttribute('aria-controls') ?? '');
    expect(b.getAttribute('aria-expanded')).toBe('false');
    expect(body?.hidden).toBe(true);
    b.click();
    expect(b.getAttribute('aria-expanded')).toBe('true');
    expect(body?.hidden).toBe(false);
    const steps = Array.from(li.querySelectorAll('.oc-steps li'));
    expect(steps.map(text)).toEqual([
      '1The home page leads to the plans: works',
      '2Every plan shows its monthly price: works',
      '3Picking a plan opens the checkout with that plan in it: does not work yetThe checkout opened, but it was empty: it said "No plan selected" after the plan Starter was picked.',
      '4Paying with a test card confirms the order: not reached yet',
      '5The new website answers at its own address: not reached yet',
      '6The order shows on the first bill: not reached yet',
    ]);
    // Each mark is a shape of its own: a check, a bang, an empty ring.
    const shapes = steps.map((s) => s.querySelector('.oc-mk')?.innerHTML ?? '');
    expect(shapes[0]).toBe(shapes[1]);
    expect(new Set([shapes[0], shapes[2], shapes[3]]).size).toBe(3);
    const log = li.querySelector('.callbox');
    expect(log?.getAttribute('tabindex')).toBe('0');
    expect(log?.textContent).toContain('unknown plan "starter"');
    expect(text(li.querySelector('.oc-facts'))).toBe('A stand-in plays Stripe: the real service is not used. Tried on version 4f2a91c. Its test was tried on 9 wrong products and noticed every one.');
    b.click();
    expect(b.getAttribute('aria-expanded')).toBe('false');
    expect(body?.hidden).toBe(true);
  });

  it('puts what is about the start above the steps, and leaves an empty log out', () => {
    const { show, row, button } = setup();
    show(change('A3', { state: 'to_do', result: 'not_started', at: DEMO_NOW, detail: 'The program ended with code 1.' }));
    const li = row('A customer asks');
    button(li).click();
    expect(text(li.querySelector('.oc-d > .oc-dt'))).toBe('The program ended with code 1.');
    expect(li.querySelectorAll('.oc-steps .oc-dt:not([hidden])')).toHaveLength(0);
    expect(li.querySelector<HTMLElement>('.oc-log')?.hidden).toBe(true);
  });

  it('keeps a row open, and its elements and focus, through live updates', () => {
    const { view, show, row, button } = setup();
    show(OUTCOMES);
    const li = row('A customer orders');
    const b = button(li);
    b.focus();
    b.click();
    const before = Array.from(view.el.querySelectorAll('*'));
    const [first, second, third, ...rest] = OUTCOMES.list[1]?.steps ?? [];
    if (!first || !second || !third) throw new Error('the sample order has steps');
    show(change('A2', { steps: [first, second, { ...third, ok: true }, ...rest.map((s, i) => (i === 0 ? { ...s, ok: false } : s))], detail: 'The card was refused.', at: DEMO_NOW }));
    expect(b.getAttribute('aria-expanded')).toBe('true');
    expect(document.activeElement).toBe(b);
    expect(row('A customer orders')).toBe(li);
    expect(text(li.querySelectorAll('.oc-steps li')[3] ?? null)).toBe('4Paying with a test card confirms the order: does not work yetThe card was refused.');
    expect(text(li.querySelectorAll('.oc-steps li')[2] ?? null)).toBe('3Picking a plan opens the checkout with that plan in it: works');
    // Only the marks were redrawn.
    expect(before.filter((el) => !el.isConnected).every((el) => el instanceof SVGElement)).toBe(true);
  });

  it('touches nothing when nothing changed', async () => {
    const { view, show, row, button } = setup();
    show(OUTCOMES);
    button(row('A customer orders')).click();
    const records: MutationRecord[] = [];
    const observer = new MutationObserver((r) => records.push(...r));
    observer.observe(view.el, { subtree: true, childList: true, attributes: true, characterData: true });
    show(OUTCOMES);
    await Promise.resolve();
    observer.disconnect();
    expect(records).toEqual([]);
  });

  it('folds the working ones of a long list, and keeps what is open through the fold', () => {
    const { view, show, row, button } = setup();
    show(many(5));
    const fold = view.el.querySelector<HTMLDetailsElement>('.oc-worked');
    if (!fold) throw new Error('no fold');
    expect(fold.hidden).toBe(true);
    button(row('Thing 0')).click();
    show({ ...many(6), running: { id: 'W2', since: DEMO_NOW } });
    expect(fold.hidden).toBe(false);
    expect(fold.open).toBe(false);
    expect(text(fold.querySelector('summary'))).toBe('5 more workone is being tried now');
    expect(view.el.querySelectorAll('.panel > .oc-list > .oc')).toHaveLength(1);
    expect(fold.contains(row('Thing 0'))).toBe(true);
    expect(button(row('Thing 0')).getAttribute('aria-expanded')).toBe('true');
    fold.open = true;
    show(many(6));
    expect(fold.open).toBe(true);
    expect(text(fold.querySelector('summary'))).toBe('5 more work');
  });

  it('folds what nobody tried yet, and shows one once it is being tried', () => {
    const { view, show, row } = setup();
    const untested = OUTCOMES.list[2];
    if (!untested) throw new Error('the sample run has three outcomes');
    const list = Array.from({ length: 6 }, (_, i) => ({ ...untested, id: `U${String(i)}`, says: `Thing ${String(i)} is wanted`, writing: null }));
    const all: Outcomes = { ...OUTCOMES, works: 0, total: 6, running: null, list };
    show(all);
    const later = view.el.querySelector<HTMLDetailsElement>('.oc-later');
    expect(text(later?.querySelector('summary') ?? null)).toBe('4 more not tried yet');
    expect(later?.contains(row('Thing 5'))).toBe(true);
    show({ ...all, running: { id: 'U5', since: DEMO_NOW } });
    expect(later?.contains(row('Thing 5'))).toBe(false);
    expect(text(later?.querySelector('summary') ?? null)).toBe('3 more not tried yet');
  });

  it('survives states, results and task states it does not know', () => {
    const { show, row } = setup();
    show(change('A2', { state: 'dreaming', result: 'odd', slice: { id: 'T-1', title: 'A task', state: 'dreaming', agent: null } }));
    expect(text(row('A customer orders').querySelector('.oc-m'))).toBe(
      'Step 3 of 6 does not work yet: Picking a plan opens the checkout with that plan in itTried 8 min ago with a stand-in for StripeT-1 A task',
    );
  });

  it('bursts a ring once from what began to work, and takes it away again', () => {
    vi.useFakeTimers();
    const { view, show, row } = setup();
    show(OUTCOMES);
    view.pulse([{ outcome: { id: 'A2', steps: [2, 3], works: false } }, {}, { outcome: { id: 'gone', steps: [0], works: true } }]);
    const li = row('A customer orders');
    expect(Array.from(li.querySelectorAll('.oc-seg'), (s) => s.querySelector('.oc-pop') !== null)).toEqual([false, false, true, true, false, false]);
    expect(view.el.querySelectorAll('.oc-pop')).toHaveLength(2);
    view.pulse([{ outcome: { id: 'A1', steps: [], works: true } }]);
    expect(row('A visitor').querySelector('.oc-mk .oc-pop')).not.toBeNull();
    vi.advanceTimersByTime(POP_MS);
    expect(view.el.querySelectorAll('.oc-pop')).toHaveLength(0);
    // Folded away, the news shows on the fold.
    show(many(6));
    view.pulse([{ outcome: { id: 'W1', steps: [0, 1], works: true } }]);
    expect(view.el.querySelectorAll('.oc-pop')).toHaveLength(1);
    expect(view.el.querySelector('.oc-worked > summary .oc-pop')).not.toBeNull();
  });
});
