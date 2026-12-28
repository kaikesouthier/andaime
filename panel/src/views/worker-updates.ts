// "Worker updates": which signed release is ready for how many workers, the roll-out under way
// worker by worker, and why one failed. Hidden while the controller holds no release and rolled
// none out. What a worker says of itself is only ever text here.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import type { UpdateRow, UpdatesSummary } from '../fleet-model.ts';

export type UpdatesButton = 'update-all' | 'stop';

export interface UpdatesView {
  readonly el: HTMLElement;
  /** `null` while there is nothing to show. `denied` is why the owner's buttons are off, if they are. */
  update(s: UpdatesSummary | null, busy: ReadonlySet<string>, denied: string | null): void;
}

export function createUpdates(onAction: (b: UpdatesButton) => void): UpdatesView {
  const badge = h('span', { class: 'badge' });
  const lead = h('p', { class: 'aw-note', role: 'status' });
  const listEl = h('ul', { class: 'toks', 'aria-label': 'The update, worker by worker' });
  const list = new KeyedList<UpdateRow, HTMLLIElement>(listEl, {
    key: (r) => r.id,
    create: () => h('li', { class: 'tok upd' }, h('span', { class: 'tok-l mono' }), h('span', { class: 'upd-t' }), h('span', { class: 'badge' })),
    update: (li, r) => {
      const [id, text, state] = Array.from(li.children);
      if (!id || !text || !state) return;
      setText(id, r.id);
      setText(text, r.text);
      setText(state, r.label);
      setAttr(state, 'class', `badge ${r.badge}`);
    },
  });
  const manual = h('p', { class: 'note' });
  const button = (b: UpdatesButton, label: string, cls: string): HTMLButtonElement => {
    const el = h('button', { class: cls, type: 'button' }, label);
    el.addEventListener('click', () => {
      onAction(b);
    });
    return el;
  };
  const all = button('update-all', 'Update all', 'btn btn-ink');
  const stop = button('stop', 'Stop the update', 'btn');
  const el = h(
    'section',
    { class: 'panel', 'aria-labelledby': 'updates-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'updates-h' }, 'Worker updates'), badge),
    lead,
    listEl,
    manual,
    h('div', { class: 'ad-actions' }, all, stop),
  );
  setHidden(el, true);
  return {
    el,
    update(s, busy, denied) {
      setHidden(el, s === null);
      if (!s) return;
      setText(badge, s.label);
      setAttr(badge, 'class', `badge ${s.badge}`);
      setText(lead, s.lead);
      list.update(s.rows);
      setHidden(listEl, s.rows.length === 0);
      setText(manual, s.manual);
      setHidden(manual, s.manual === '');
      setHidden(all, s.ready === 0);
      setHidden(stop, !s.running);
      for (const [btn, off] of [
        [all, busy.has('update-all')],
        [stop, busy.has('stop') || s.stopping],
      ] as const) {
        setAttr(btn, 'aria-disabled', off || denied !== null ? 'true' : null);
        setAttr(btn, 'title', denied);
        setAttr(btn, 'aria-describedby', denied === null ? null : 'ro-note');
      }
    },
  };
}
