// The agents table: a virtual list (there can be hundreds of agents), so only the rows in view are
// in the DOM. Rows follow their agent by id: a live update moves a row that changed place and
// rewrites only the texts that changed.
//
// For the keyboard it is a listbox: the list holds the focus and `aria-activedescendant` names the
// active row, so focus never sits on a row the virtual list recycles. The arrow keys, Home, End,
// Page Up and Page Down move the active row (scrolling it into view); Enter or Space shows it.
// The column headers are for the eye; each row reads as one sentence.

import { STATE_LABEL, agentLabel } from '../agent-model.ts';
import { h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtCount } from '../format.ts';
import type { AgentRow } from '../types.ts';
import { VirtualList } from '../virtual-list.ts';

/** Row height in px, as the design's table rows (two lines in the Agent column). */
export const ROW_H = 62;
const SKELETON_ROWS = 10;
const COLUMNS = ['Agent', 'Cluster', 'State', 'Doing now', 'Worker', 'Network', 'Turns'];

interface RowEls {
  readonly id: HTMLSpanElement;
  readonly role: HTMLSpanElement;
  readonly cluster: HTMLSpanElement;
  readonly badge: HTMLSpanElement;
  readonly doing: HTMLSpanElement;
  readonly worker: HTMLSpanElement;
  readonly network: HTMLSpanElement;
  readonly turns: HTMLSpanElement;
}

/** An element id for an agent's row (ids are free text in the controller). */
export function rowId(agent: string): string {
  return `agent-row-${agent.replace(/[^\w-]/g, '_')}`;
}

export interface AgentListView {
  readonly el: HTMLElement;
  /** `rows: null` while loading. `total` is the number of agents before filtering. */
  update(rows: readonly AgentRow[] | null, total: number, selected: string | null, empty: string): void;
  destroy(): void;
}

function skeletonRow(): HTMLElement {
  const cell = (cls: string, text: string): HTMLElement => h('span', { class: `cell ${cls}` }, h('span', { class: 'skel' }, text));
  return h(
    'div',
    { class: 'arow' },
    cell('c-agent', 'builder-00'),
    cell('c-cl', 'Cluster'),
    cell('c-st', 'state'),
    cell('c-doing', 'What the agent is doing now'),
    cell('c-w', 'w-00'),
    cell('c-n', 'profile'),
    cell('c-t', '000'),
  );
}

export function createAgentList(onPick: (id: string) => void): AgentListView {
  const parts = new WeakMap<HTMLElement, RowEls>();
  let rows: readonly AgentRow[] = [];
  let selected: string | null = null;
  /** The row the keyboard is on. */
  let active: string | null = null;

  const head = h(
    'div',
    { class: 'arow ahead', 'aria-hidden': 'true' },
    COLUMNS.map((c) => h('span', { class: 'cell' }, c)),
  );
  const scroller = h('div', { class: 'alist', role: 'listbox', tabindex: 0, 'aria-label': 'Agents' });
  const skeleton = h('div', { class: 'alist-sk busy', 'aria-hidden': 'true' }, Array.from({ length: SKELETON_ROWS }, skeletonRow));
  const emptyEl = h('p', { class: 'alist-empty' });
  const footer = h('span', { class: 'skel' }, 'Showing 0 of 0 · sorted by state, then cluster');
  const table = h('div', { class: 'tbl' }, head, scroller, skeleton, emptyEl);
  const el = h(
    'section',
    { class: 'agents-sec', 'aria-label': 'Agent list' },
    h('div', { class: 'tbl-x' }, table),
    h('div', { class: 'tfoot' }, footer),
  );

  const syncActive = (): void => {
    const index = active === null ? -1 : rows.findIndex((a) => a.id === active);
    const row = index >= 0 ? list.rendered.get(index) : undefined;
    setAttr(scroller, 'aria-activedescendant', row ? rowId(active ?? '') : null);
  };

  const list: VirtualList<AgentRow> = new VirtualList<AgentRow>({
    scroller,
    rowHeight: ROW_H,
    key: (a) => a.id,
    createRow: () => {
      const id = h('span', { class: 'aid' });
      const role = h('span', { class: 'arole' });
      const cluster = h('span', { class: 'cell c-cl' });
      const badge = h('span', { class: 'badge' });
      const doing = h('span', { class: 'cell c-doing' });
      const worker = h('span', { class: 'cell c-w mono' });
      const network = h('span', { class: 'cell c-n mono' });
      const turns = h('span', { class: 'cell c-t mono' });
      const row = h(
        'div',
        { class: 'arow', role: 'option' },
        h('span', { class: 'cell c-agent' }, id, role),
        cluster,
        h('span', { class: 'cell c-st' }, badge),
        doing,
        worker,
        network,
        turns,
      );
      parts.set(row, { id, role, cluster, badge, doing, worker, network, turns });
      return row;
    },
    renderRow: (row, a, i) => {
      const e = parts.get(row);
      if (!e) return;
      setAttr(row, 'id', rowId(a.id));
      setAttr(row, 'data-key', a.id);
      setAttr(row, 'aria-label', agentLabel(a));
      setAttr(row, 'aria-selected', a.id === selected ? 'true' : 'false');
      setAttr(row, 'aria-posinset', i + 1);
      setAttr(row, 'aria-setsize', rows.length);
      row.classList.toggle('is-active', a.id === active);
      setText(e.id, a.id);
      setText(e.role, a.role);
      setText(e.cluster, a.cluster);
      setAttr(e.badge, 'class', `badge b-${a.state}`);
      setText(e.badge, STATE_LABEL[a.state]);
      setText(e.doing, a.doing === '' ? '—' : a.doing);
      setText(e.worker, a.worker ?? '—');
      setText(e.network, a.network);
      setText(e.turns, fmtCount(a.turns));
    },
    onRender: syncActive,
  });

  const moveTo = (index: number): void => {
    const a = rows[Math.max(0, Math.min(rows.length - 1, index))];
    if (!a) return;
    active = a.id;
    list.scrollToIndex(rows.indexOf(a));
    list.refresh(true);
  };

  scroller.addEventListener('focus', () => {
    if (active !== null && rows.some((a) => a.id === active)) return;
    const start = rows.findIndex((a) => a.id === selected);
    moveTo(start >= 0 ? start : 0);
  });

  scroller.addEventListener('keydown', (ev) => {
    const at = rows.findIndex((a) => a.id === active);
    const page = Math.max(1, Math.floor(scroller.clientHeight / ROW_H) - 1);
    let to: number | null = null;
    if (ev.key === 'ArrowDown') to = at + 1;
    else if (ev.key === 'ArrowUp') to = at - 1;
    else if (ev.key === 'Home') to = 0;
    else if (ev.key === 'End') to = rows.length - 1;
    else if (ev.key === 'PageDown') to = at + page;
    else if (ev.key === 'PageUp') to = at - page;
    else if ((ev.key === 'Enter' || ev.key === ' ') && active !== null) {
      ev.preventDefault();
      onPick(active);
      return;
    }
    if (to === null) return;
    ev.preventDefault();
    moveTo(to);
  });

  scroller.addEventListener('click', (ev) => {
    const row = ev.target instanceof Element ? ev.target.closest('[data-key]') : null;
    const id = row?.getAttribute('data-key');
    if (id === null || id === undefined) return;
    active = id;
    onPick(id);
  });

  let fitted = -1;
  /** What the list shows, so an update that changes nothing does nothing. */
  let shown: readonly [readonly AgentRow[] | null, number, string | null, string] | null = null;
  /**
   * The list's scroll bar width, as `--bar`: the header leaves room for it so the columns line up,
   * and the table grows by it so the rows keep the full width of the design.
   */
  const fitHeader = (): void => {
    const bar = scroller.offsetWidth - scroller.clientWidth;
    if (bar === fitted) return;
    fitted = bar;
    table.style.setProperty('--bar', `${bar}px`);
  };
  // The list's height follows the window: render the rows a taller list shows.
  const resized = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => {
    list.refresh();
    fitHeader();
  });
  resized?.observe(scroller);

  return {
    el,
    update(next, total, sel, empty) {
      if (shown?.[0] === next && shown[1] === total && shown[2] === sel && shown[3] === empty) return;
      // Measuring the scroll bar forces a layout: only when the rows may have brought or taken it.
      const resize = next?.length !== shown?.[0]?.length;
      shown = [next, total, sel, empty];
      const loading = next === null;
      rows = next ?? [];
      selected = sel;
      setHidden(skeleton, !loading);
      setHidden(scroller, loading || rows.length === 0);
      setHidden(emptyEl, loading || rows.length > 0);
      setText(emptyEl, empty);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      footer.classList.toggle('skel', loading);
      el.classList.toggle('busy', loading);
      setText(footer, `Showing ${fmtCount(rows.length)} of ${fmtCount(total)} · sorted by state, then cluster`);
      list.setItems(rows);
      if (resize) fitHeader();
    },
    destroy() {
      resized?.disconnect();
      list.destroy();
    },
  };
}
