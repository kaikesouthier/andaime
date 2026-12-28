// The run's phases as a pill: done ones with a check, the current one highlighted. When the pill
// is wider than its room it scrolls inside itself (and becomes focusable, so keyboards can scroll
// it), with the current phase kept in view.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import type { Phase } from '../types.ts';

interface PhaseEls {
  readonly li: HTMLLIElement;
  readonly check: HTMLSpanElement;
  readonly label: Text;
  readonly done: HTMLSpanElement;
}

export interface PhasesView {
  readonly el: HTMLOListElement;
  update(phases: readonly Phase[]): void;
  destroy(): void;
}

export function createPhases(): PhasesView {
  const el = h('ol', { class: 'phases sk-pill', 'aria-label': 'Phases' });
  const parts = new WeakMap<HTMLLIElement, PhaseEls>();
  const list = new KeyedList<Phase, HTMLLIElement>(el, {
    key: (p) => p.id,
    create: () => {
      const check = h('span', { 'aria-hidden': 'true' }, '✓ ');
      const label = document.createTextNode('');
      const done = h('span', { class: 'sr-only' }, ' (done)');
      const li = h('li', null, check, label, done);
      parts.set(li, { li, check, label, done });
      return li;
    },
    update: (li, p) => {
      const e = parts.get(li);
      if (!e) return;
      setText(e.label, p.label);
      setHidden(e.check, p.state !== 'done');
      setHidden(e.done, p.state !== 'done');
      li.classList.toggle('done', p.state === 'done');
      setAttr(li, 'aria-current', p.state === 'current' ? 'step' : null);
    },
  });

  const fit = (): void => {
    const scrolls = el.scrollWidth > el.clientWidth + 1;
    setAttr(el, 'tabindex', scrolls ? 0 : null);
    el.classList.toggle('scrolls', scrolls);
    const cur = el.querySelector<HTMLElement>('[aria-current="step"]');
    if (scrolls && cur) el.scrollLeft = cur.offsetLeft - (el.clientWidth - cur.offsetWidth) / 2;
  };
  const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(fit);
  observer?.observe(el);

  let last = '';
  return {
    el,
    update(phases) {
      const key = JSON.stringify(phases);
      if (key === last) return;
      last = key;
      list.update(phases);
      fit();
    },
    destroy() {
      observer?.disconnect();
    },
  };
}
