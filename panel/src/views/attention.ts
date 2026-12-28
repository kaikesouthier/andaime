// "Needs you": the owner's desk. What only they can answer first (`desk-cards.ts`), then what to know:
// a line each. What stands behind a line unfolds under it. What the machine handles by itself is
// a count of its own, for the page's details.

import { h, setHidden, setText } from '../dom.ts';
import type { Attention, Desk, Outcome } from '../types.ts';
import { createDeskCards, itemList } from './desk-cards.ts';
import type { Decide, DeskGate, Reply } from './desk-cards.ts';
import type { PictureUrl } from './pictures.ts';

export type { Decide, DeskGate, Reply } from './desk-cards.ts';

const NO_DESK: Desk = { decisions: [], statuses: [], machine: 0, machine_items: [] };

export interface AttentionView {
  readonly el: HTMLElement;
  /** What the machine handles by itself, folded. */
  readonly machine: HTMLElement;
  update(items: readonly Attention[], now: Date, desk?: Desk, asks?: readonly Outcome[]): void;
}

export function createAttention(demo: boolean, url: PictureUrl, decide?: Decide, gate?: DeskGate, reply?: Reply): AttentionView {
  let now = new Date();
  const getNow = (): Date => now;
  const cards = createDeskCards({ demo, url, decide, gate, reply });

  const items = itemList(demo, getNow, 'att-list');
  const machineSummary = h('summary', null);
  const machineItems = itemList(demo, getNow, 'att-list');
  const machine = h('details', { class: 'panel fold machine' }, machineSummary, machineItems.parent);
  const empty = h('p', { class: 'empty' }, 'Nothing needs you right now.');
  const el = h('section', { class: 'panel', 'aria-labelledby': 'att-h' }, h('h2', { id: 'att-h', tabindex: -1 }, 'Needs you'), cards.decisions, cards.asks, items.parent, empty);
  return {
    el,
    machine,
    update(list, at, desk = NO_DESK, waiting = []) {
      now = at;
      cards.update(desk.decisions, waiting, at);
      // What the owner should know, after what is theirs to do.
      const know = desk.statuses.map((c): Attention => ({ level: 'note', title: c.title, detail: c.line ?? '', at: c.at, links: [] }));
      items.update([...list, ...know]);
      setHidden(items.parent as HTMLElement, list.length + know.length === 0);
      setHidden(empty, list.length + know.length + desk.decisions.length + waiting.length > 0);
      setText(machineSummary, `Handled by the machine (${String(desk.machine)})`);
      machineItems.update(desk.machine_items);
      setHidden(machine, desk.machine === 0);
    },
  };
}
