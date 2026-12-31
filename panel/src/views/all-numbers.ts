// The numbers over the mesh of "All work": who is at work, how fast all agents together read and
// write, and what Andaime has used and finished. The tokens go only to who may see the providers.

import { doneToday } from '../all-model.ts';
import { h, setAttr, setHidden } from '../dom.ts';
import { fmtCount, fmtTokens, pct, plural } from '../format.ts';
import type { AllPage } from '../types.ts';
import { createCard } from './stats.ts';
import type { StatProps } from './stats.ts';

const plain = (value: string, detail: string, unit: string | null = null): StatProps => ({ value, unit, detail, up: false, bar: [], track: false });

/** What the cards say, in their order; `null` for one that this person is not shown. Pure, for tests. */
export function numberProps(page: AllPage): readonly (StatProps | null)[] {
  const sum = (of: (p: AllPage['projects'][number]) => number): number => page.projects.reduce((n, p) => n + of(p), 0);
  const [working, total] = [sum((p) => p.head.working), sum((p) => p.head.total)];
  const states = page.projects.flatMap((p) => p.agents.map((a) => a.state));
  const [thinking, tools] = [states.filter((s) => s === 'thinking').length, states.filter((s) => s === 'tool').length];
  const at = page.projects.filter((p) => p.head.working > 0).length;
  const n = page.numbers;
  return [
    { value: fmtCount(working), unit: `/ ${fmtCount(total)}`, detail: `at work in ${plural(at, 'project')}`, up: false, bar: [pct(thinking, total), pct(tools, total)], track: true },
    n && plain(fmtTokens(n.written_per_sec), 'written by all agents together'),
    n && plain(fmtTokens(n.per_min), 'read and written'),
    n && plain(fmtTokens(n.total), `${fmtTokens(n.today)} today`),
    plain(fmtCount(doneToday(page)), 'tasks that landed today'),
  ];
}

export interface AllNumbersView {
  readonly el: HTMLElement;
  update(page: AllPage | null): void;
}

export function createAllNumbers(): AllNumbersView {
  const cards = [createCard('Agents', ['s-green', 's-blue']), ...['Tokens per second', 'Tokens per minute', 'Total tokens', 'Finished'].map((label) => createCard(label, null))];
  const el = h('section', { class: 'stats all-n', 'aria-label': 'Key numbers' }, cards.map((c) => c.el));
  return {
    el,
    update(page) {
      // Its texts give the empty cards their size; they are not shown and not read out.
      el.classList.toggle('is-loading', page === null);
      setAttr(el, 'aria-hidden', page === null ? 'true' : null);
      if (page === null) {
        el.classList.remove('few');
        for (const card of cards) {
          setHidden(card.el, false);
          card.update(plain('0,000', 'not known yet'));
        }
        return;
      }
      el.classList.toggle('few', page.numbers === null);
      numberProps(page).forEach((p, i) => {
        const card = cards[i];
        if (!card) return;
        setHidden(card.el, p === null);
        if (p) card.update(p);
      });
    },
  };
}
