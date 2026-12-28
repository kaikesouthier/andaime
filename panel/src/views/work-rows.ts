// A row for each project of "All work": its name, how many of its goals work, how many agents are at
// work, what landed last or why nothing does, and a mark when something needs the owner. The whole
// row is the link to the project.

import { goalsText, needsOf, rowLine } from '../all-model.ts';
import { KeyedList, h, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount, pct } from '../format.ts';
import type { AllProject } from '../types.ts';

export interface WorkRowsOptions {
  readonly hrefOf: (project: string) => string;
  /** Someone points at a project's row, or moved the focus there; null: at none. */
  readonly onPoint: (project: string | null) => void;
}

export interface WorkRows {
  readonly el: HTMLElement;
  /** Whether someone points at a row or has the focus on one. */
  held(): boolean;
  update(projects: readonly AllProject[], now: number): void;
  /** Opens the project, as a click on its row does. */
  open(project: string): void;
}

interface RowEls {
  readonly link: HTMLAnchorElement;
  readonly dot: HTMLElement;
  readonly name: HTMLElement;
  readonly needs: HTMLElement;
  readonly goals: HTMLElement;
  readonly bar: HTMLElement;
  readonly works: HTMLElement;
  readonly looks: HTMLElement;
  readonly goalsText: HTMLElement;
  readonly count: HTMLElement;
  readonly head: HTMLElement;
  readonly text: HTMLElement;
}

export function createWorkRows(opts: WorkRowsOptions): WorkRows {
  const parts = new WeakMap<HTMLLIElement, RowEls>();
  let pointed = false;
  const point = (id: string | null): void => {
    pointed = id !== null;
    opts.onPoint(id);
  };
  const el = h('ul', { class: 'wr-list', 'aria-label': 'Projects' });
  const list = new KeyedList<{ readonly p: AllProject; readonly now: number }, HTMLLIElement>(el, {
    key: (x) => x.p.id,
    create: ({ p }) => {
      const dot = h('span', { class: 'dot8', 'aria-hidden': 'true' });
      const name = h('strong', { class: 'wr-name' });
      const needs = h('span', { class: 'wr-you' });
      const works = h('span', { class: 's-green' });
      const looks = h('span', { class: 'wr-looks' });
      const bar = h('span', { class: 'bar8 track', 'aria-hidden': 'true' }, works, looks);
      const goalsLine = h('span', { class: 'wr-k' });
      const goals = h('span', { class: 'wr-goals' }, bar, goalsLine);
      const count = h('strong');
      const head = h('span', { class: 'wr-h' });
      const text = h('span', { class: 'wr-t' });
      const link = h(
        'a',
        { class: 'wr', href: opts.hrefOf(p.id) },
        h('span', { class: 'wr-p' }, dot, name, needs),
        goals,
        h('span', { class: 'wr-n' }, count, h('span', { class: 'wr-k' }, ' at work')),
        h('span', { class: 'wr-l' }, head, text),
      );
      link.addEventListener('pointerenter', (ev) => {
        if (ev.pointerType !== 'touch') point(p.id);
      });
      link.addEventListener('pointerleave', () => {
        point(null);
      });
      link.addEventListener('focus', () => {
        if (link.matches(':focus-visible')) point(p.id);
      });
      link.addEventListener('blur', () => {
        point(null);
      });
      const li = h('li', null, link);
      parts.set(li, { link, dot, name, needs, goals, bar, works, looks, goalsText: goalsLine, count, head, text });
      return li;
    },
    update: (li, { p, now }) => {
      const e = parts.get(li);
      if (!e) return;
      const line = rowLine(p, now);
      setAttr(e.link, 'class', `wr is-${line.tone}`);
      setText(e.name, p.head.name);
      const n = needsOf(p);
      setText(e.needs, n === 0 ? '' : `${fmtCount(n)} ${n === 1 ? 'needs' : 'need'} you`);
      setHidden(e.needs, n === 0);
      const g = p.head.goals;
      const said = goalsText(p.head);
      setText(e.goalsText, said === '' ? 'No goals yet' : said);
      setWidthPct(e.works, g ? pct(g.works, g.total) : 0);
      setWidthPct(e.looks, g ? pct(g.looks, g.total) : 0);
      setText(e.count, fmtCount(p.head.working));
      setAttr(e.count, 'class', p.head.working === 0 ? 'wr-0' : null);
      setText(e.head, line.text === '' ? line.head : `${line.head}: `);
      setText(e.text, line.text);
      setHidden(e.text, line.text === '');
    },
  });
  return {
    el,
    held: () => pointed || el.contains(el.ownerDocument.activeElement),
    update(projects, now) {
      list.update(projects.map((p) => ({ p, now })));
    },
    open(project) {
      list.get(project)?.querySelector('a')?.click();
    },
  };
}
