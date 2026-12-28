// "Scheduler queue": the next agent turns waiting for an API stream and a request token, with
// their priority after aging, how long they have waited, and what holds them back.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtWait, plural } from '../format.ts';
import { href } from '../routes.ts';
import { PRIORITY_LABEL, queueText, queueView, whyWaiting } from '../task-model.ts';
import type { QueueEntry, TasksPage } from '../types.ts';

export interface QueueViewEl {
  readonly el: HTMLElement;
  update(page: TasksPage | null): void;
}

interface EntryEls {
  readonly prio: HTMLSpanElement;
  readonly text: HTMLSpanElement;
  readonly wait: HTMLSpanElement;
}

export function createQueue(demo: boolean): QueueViewEl {
  const parts = new WeakMap<HTMLLIElement, EntryEls>();
  const listEl = h('ol', { class: 'queue' });
  const list = new KeyedList<QueueEntry, HTMLLIElement>(listEl, {
    key: (e) => `${e.agent}|${e.what}`,
    create: () => {
      const prio = h('span', { class: 'prio' });
      const text = h('span', { class: 'q-what' });
      const wait = h('span', { class: 'mono q-wait' });
      const li = h('li', null, prio, text, wait);
      parts.set(li, { prio, text, wait });
      return li;
    },
    update: (li, e) => {
      const p = parts.get(li);
      if (!p) return;
      setAttr(p.prio, 'class', `prio p-${e.priority}`);
      setText(p.prio, PRIORITY_LABEL[e.priority]);
      setText(p.text, queueText(e));
      setText(p.wait, fmtWait(e.waited_ms));
    },
  });
  const count = h('span', { class: 'note skel' }, '00 turns waiting');
  const empty = h('p', { class: 'empty' }, 'No turns waiting: every agent that is ready to think has a stream.');
  const why = h('a', { class: 'why', href: href('/providers', demo) });
  const skeleton = h(
    'div',
    { class: 'queue-sk', 'aria-hidden': 'true' },
    Array.from({ length: 5 }, () => h('span', { class: 'skel' })),
  );
  const el = h(
    'section',
    { class: 'panel queue-sec', 'aria-labelledby': 'queue-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'queue-h' }, 'Scheduler queue'), count),
    h(
      'p',
      { class: 'q-lead' },
      'Agent turns waiting for an API stream and a request token. The control lane always goes first; then the critical path.',
    ),
    listEl,
    skeleton,
    empty,
    why,
  );
  return {
    el,
    update(page) {
      el.classList.toggle('busy', page === null);
      setHidden(skeleton, page !== null);
      const q = page ? queueView(page.queue) : { entries: [], total: 0 };
      list.update(q.entries);
      setText(count, `${plural(q.total, 'turn')} waiting`);
      setHidden(listEl, q.entries.length === 0);
      setHidden(empty, page === null || q.entries.length > 0);
      const reason = page ? whyWaiting(page.rate, page.queue) : null;
      setHidden(why, reason === null || q.total === 0);
      if (reason !== null) setText(why, reason);
    },
  };
}
