// The three figures at the top of the Skills page and of an opened skill.

import { h, setHidden, setText } from '../dom.ts';
import type { Figure } from '../skills-model.ts';

export interface FiguresView {
  readonly el: HTMLElement;
  /** `null` while loading. */
  update(list: readonly Figure[] | null): void;
}

export function createFigures(label: string): FiguresView {
  const cards = [0, 1, 2].map(() => {
    const k = h('span', { class: 'card-k skel' }, 'Skills in use');
    const v = h('span', { class: 'skel' }, '12');
    const u = h('span', { class: 'card-u' });
    const d = h('span', { class: 'card-d skel' }, 'What it is made of');
    return { k, v, u, d, el: h('li', { class: 'card' }, k, h('span', { class: 'card-v' }, v, ' ', u), d) };
  });
  const el = h('ul', { class: 'stats stats-3', 'aria-label': label }, cards.map((c) => c.el));
  return {
    el,
    update(list) {
      el.classList.toggle('busy', list === null);
      cards.forEach((c, i) => {
        const f = list?.[i];
        if (!f) return;
        setText(c.k, f.label);
        setText(c.v, f.value);
        setText(c.u, f.unit);
        setHidden(c.u, f.unit === '');
        setText(c.d, f.note);
      });
    },
  };
}
