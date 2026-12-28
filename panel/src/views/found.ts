// "Found and confirmed" on the Overview: how many findings there are of each state, and the newest.
// A project without `docs/findings/*.jsonl` has no card.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtCount } from '../format.ts';
import { STATES, newsText } from '../results-model.ts';
import type { FindingState, Findings } from '../results-model.ts';
import { createFaults, createFindingsList, stateMark } from './findings-list.ts';

export interface FoundView {
  readonly el: HTMLElement;
  /** Shows the findings; no card without any. */
  update(f: Findings | null, now: Date): void;
  /** They could not be loaded; what was shown stays. */
  failed(why: string): void;
}

export function createFound(opts: {
  readonly utc: boolean;
  /** The page with all of them, narrowed down to these. */
  readonly href: (params?: Readonly<Record<string, string>>) => string;
  readonly copy: (text: string) => void;
}): FoundView {
  const news = h('span', { class: 'note' });
  const fault = h('p', { class: 'rs-fault', hidden: true });
  const counts = new KeyedList<{ readonly id: FindingState; readonly label: string; readonly n: number }, HTMLLIElement>(h('ul', { class: 'fo-counts' }), {
    key: (c) => c.id,
    create: (c) => h('li', null, h('a', { class: 'fo-c', href: opts.href({ state: c.id }) }, stateMark(c.id), h('strong'), ' ', h('span', null, c.label.toLowerCase()))),
    update: (li, c) => {
      const n = li.querySelector('strong');
      if (n) setText(n, fmtCount(c.n));
    },
  });
  const list = createFindingsList({ utc: opts.utc, heading: 'h3', questionHref: (question) => opts.href({ question }), copy: opts.copy });
  const faults = createFaults();
  const all = h('a', { class: 'btn self-start', href: opts.href() });
  const body = h('div', { class: 'fo-body' }, counts.parent, list.el, faults.el, all);
  const el = h('section', { class: 'panel', 'aria-labelledby': 'fo-h' }, h('div', { class: 'rs-h' }, h('h2', { id: 'fo-h' }, 'Found and confirmed'), news), fault, body);
  setHidden(el, true);
  let shown = false;
  return {
    el,
    update(f, now) {
      shown = f !== null;
      setHidden(el, !shown);
      setHidden(fault, true);
      setHidden(body, false);
      if (!f) return;
      counts.update(STATES.map((s) => ({ ...s, n: f.states[s.id] })).filter((c) => c.n > 0));
      list.update(f.list, now);
      faults.update(f);
      const says = newsText(f);
      setText(news, says);
      setHidden(news, says === '');
      setText(all, f.total === 1 ? 'Open the list' : `Show all ${fmtCount(f.total)}`);
      setAttr(all, 'href', opts.href());
    },
    failed(why) {
      setHidden(el, false);
      setHidden(body, !shown);
      setHidden(fault, false);
      setText(fault, `The findings could not be loaded: ${why} They are asked for again.`);
    },
  };
}
