import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Pop, PopTone } from './pops.ts';
import { createToasts, popSentence } from './toast.ts';

const pop = (n: number, tone: PopTone = 'good', key = `task:T-${String(n)}`): Pop => ({
  key,
  tone,
  title: `T-${String(n)} merged`,
  detail: tone === 'bad' ? 'Unit: 2 failed' : '',
  agent: null,
  target: { kind: 'agent', id: `builder-${String(n)}` },
});

function setup() {
  const open = vi.fn<(kind: 'agent' | 'worker', id: string) => void>();
  const t = createToasts({ open, demo: true, popMs: 6000, max: 5 });
  document.body.replaceChildren(t.el);
  const shown = (): HTMLElement[] => [...t.el.querySelectorAll<HTMLElement>('.toast')].filter((e) => !e.hidden && !e.classList.contains('out'));
  const more = (): HTMLElement => t.el.querySelector<HTMLElement>('.toast-more') ?? document.body;
  const said = (): string => t.el.querySelector('[role="status"]')?.textContent ?? '';
  return { t, open, shown, more, said };
}

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
});

describe('toasts', () => {
  it('pops each event with an icon and a hidden label, and reads a batch as one sentence', () => {
    const { t, shown, said } = setup();
    t.pop([pop(1), pop(2, 'bad')]);
    expect(shown().map((e) => e.className)).toEqual(['toast pop pop-good', 'toast pop pop-bad']);
    expect(shown()[1]?.querySelector('.pop-main')?.textContent).toBe('Failed: T-2 mergedUnit: 2 failed');
    expect(shown()[1]?.querySelector('svg')).not.toBeNull();
    expect(said()).toBe('Done: T-1 merged. Failed: T-2 merged: Unit: 2 failed.');
    expect(t.el.getAttribute('aria-live')).toBeNull();
    expect(t.el.querySelector('[role="status"]')?.getAttribute('aria-live')).toBe('polite');
  });

  it('shows five at most and folds the older ones into "+N more"', () => {
    const { t, shown, more } = setup();
    t.pop([1, 2, 3, 4, 5, 6, 7].map((n) => pop(n)));
    expect(shown().map((e) => e.querySelector('.pop-t')?.textContent)).toEqual(['T-3 merged', 'T-4 merged', 'T-5 merged', 'T-6 merged', 'T-7 merged']);
    expect(more().hidden).toBe(false);
    expect(more().textContent).toBe('+2 more');
    must(shown()[0]?.querySelector<HTMLButtonElement>('.pop-x')).click();
    expect(more().textContent).toBe('+1 more');
  });

  it('replaces the toast of the same key in place of adding one', () => {
    const { t, shown } = setup();
    t.pop([pop(1, 'bad', 'agent:a')]);
    t.pop([{ ...pop(2, 'bad', 'agent:a'), title: 'a paused by the watchdogs' }]);
    expect(shown().map((e) => e.querySelector('.pop-t')?.textContent)).toEqual(['a paused by the watchdogs']);
  });

  it('fades out after a few seconds, unless the pointer holds the stack', () => {
    const { t, shown } = setup();
    t.pop([pop(1)]);
    vi.advanceTimersByTime(5900);
    expect(shown()).toHaveLength(1);
    must(shown()[0]).dispatchEvent(new Event('pointerenter'));
    vi.advanceTimersByTime(20_000);
    expect(shown()).toHaveLength(1);
    must(shown()[0]).dispatchEvent(new Event('pointerleave'));
    vi.advanceTimersByTime(150);
    expect(shown()).toHaveLength(0);
    vi.advanceTimersByTime(300);
    expect(t.el.querySelectorAll('.toast')).toHaveLength(0);
  });

  it("opens the agent's window on a click, links a page keeping the sample data, and closes", () => {
    const { t, open, shown } = setup();
    t.pop([pop(1), { ...pop(2), target: { kind: 'page', path: '/tasks', params: { task: 'T-2' } } }]);
    must(shown()[0]?.querySelector<HTMLButtonElement>('button.pop-main')).click();
    expect(open).toHaveBeenCalledWith('agent', 'builder-1');
    expect(shown()).toHaveLength(1);
    expect(shown()[0]?.querySelector('a.pop-main')?.getAttribute('href')).toBe('/tasks?demo&task=T-2');
    expect(shown()[0]?.querySelector('.pop-x')?.getAttribute('aria-label')).toBe('Dismiss: T-2 merged');
  });

  it('still shows and announces plain messages', () => {
    const { t, shown, said } = setup();
    t.show('Run paused.');
    expect(shown().map((e) => e.textContent)).toEqual(['Run paused.']);
    expect(said()).toBe('Run paused.');
    vi.advanceTimersByTime(4000);
    expect(shown()).toHaveLength(0);
  });

  it('says nothing for an empty batch', () => {
    expect(popSentence([])).toBe('');
    const { t, said } = setup();
    t.pop([]);
    expect(said()).toBe('');
  });
});

function must<T>(v: T | null | undefined): T {
  if (v === null || v === undefined) throw new Error('missing');
  return v;
}
