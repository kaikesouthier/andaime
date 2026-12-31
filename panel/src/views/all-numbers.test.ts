import { describe, expect, it } from 'vitest';
import type { AllPage, AllProject } from '../types.ts';
import { createAllNumbers, numberProps } from './all-numbers.ts';

function project(id: string, working: number, total: number, states: readonly ('thinking' | 'tool' | 'idle')[]): AllProject {
  return {
    id,
    head: { name: id, status: 'running', error: null, total, working, goals: null, done_today: 3, news: null, why: '', overseer: null },
    desk: { cards: [], asks: [] },
    agents: states.map((state, n) => ({ id: `${id}-${String(n)}`, state, worker: null, task: null, title: '' })),
  };
}

const page: AllPage = {
  projects: [project('bakery', 3, 6, ['thinking', 'thinking', 'tool', 'idle']), project('clinic', 1, 4, ['tool']), project('rests', 0, 2, ['idle'])],
  workers: [],
  numbers: { written_per_sec: 1234, per_min: 2_150_000, total: 8_412_000_000, today: 640_000_000 },
};

const texts = (el: HTMLElement): string[] => [...el.children].filter((c) => !(c as HTMLElement).hidden).map((c) => c.textContent.replace(/\s+/g, ' ').trim());

describe('the numbers of all work', () => {
  it('add up every project', () => {
    const view = createAllNumbers();
    view.update(page);
    expect(texts(view.el)).toEqual([
      'Agents4 / 12at work in 2 projects',
      'Tokens per second1.2 k written by all agents together',
      'Tokens per minute2.2 M read and written',
      'Total tokens8.4 B 640 M today',
      'Finished9 tasks that landed today',
    ]);
    expect(numberProps(page)[0]?.bar).toEqual([16.7, 16.7]);
  });

  it('keep the tokens from who may not see them', () => {
    const view = createAllNumbers();
    view.update({ ...page, numbers: null });
    expect(texts(view.el).map((t) => t.replace(/\d.*/, ''))).toEqual(['Agents', 'Finished']);
  });

  it('wait for the first page', () => {
    const view = createAllNumbers();
    view.update(null);
    expect(view.el.getAttribute('aria-hidden')).toBe('true');
    view.update(page);
    expect(view.el.getAttribute('aria-hidden')).toBeNull();
    expect(texts(view.el)[0]).toBe('Agents4 / 12at work in 2 projects');
  });

  it('shows every card again as a skeleton while waiting after a page without tokens', () => {
    const view = createAllNumbers();
    view.update({ ...page, numbers: null });
    expect(texts(view.el)).toHaveLength(2);
    view.update(null);
    expect(view.el.classList.contains('is-loading')).toBe(true);
    expect(view.el.getAttribute('aria-hidden')).toBe('true');
    expect(texts(view.el)).toHaveLength(5);
    view.update(page);
    expect(view.el.classList.contains('is-loading')).toBe(false);
    expect(texts(view.el)).toHaveLength(5);
  });
});
