// "Overseer reviews": what the overseer decided at each review, newest first.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtWhen, isoWhen } from '../format.ts';
import type { Review } from '../types.ts';

export interface ReviewsView {
  readonly el: HTMLElement;
  update(reviews: readonly Review[], now: Date): void;
}

export function createReviews(): ReviewsView {
  const parts = new WeakMap<HTMLLIElement, { readonly time: HTMLTimeElement; readonly text: HTMLSpanElement }>();
  let now = new Date();
  // Focusable: on wide screens the list scrolls within the chart's height (app.css: .ov-rv).
  const listEl = h('ol', { class: 'rv', tabindex: '0', 'aria-labelledby': 'rv-h' });
  const list = new KeyedList<Review, HTMLLIElement>(listEl, {
    key: (r) => `${r.at}|${r.text}`,
    create: () => {
      const time = h('time', { class: 'mono sk' });
      const text = h('span', { class: 'sk' });
      const li = h('li', null, time, text);
      parts.set(li, { time, text });
      return li;
    },
    update: (li, r) => {
      const e = parts.get(li);
      if (!e) return;
      setText(e.time, fmtWhen(r.at, now));
      setAttr(e.time, 'datetime', isoWhen(r.at));
      setText(e.text, r.text);
    },
  });
  const empty = h('p', { class: 'empty' }, 'No reviews yet. The overseer reviews the run every 15 minutes once agents work.');
  const el = h(
    'section',
    { class: 'panel reviews', 'aria-labelledby': 'rv-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'rv-h' }, 'Overseer reviews'), h('span', { class: 'note' }, 'every 15 min')),
    listEl,
    empty,
  );
  return {
    el,
    update(reviews, at) {
      now = at;
      list.update(reviews);
      setHidden(listEl, reviews.length === 0);
      setHidden(empty, reviews.length > 0);
    },
  };
}
