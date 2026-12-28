// The workers table: a virtual list, as a fleet can grow to hundreds of workers and revoked ones
// stay listed. Rows follow their worker by id: a heartbeat rewrites only the texts that changed.
//
// For the keyboard it is a listbox, as the agents table is: the list holds the focus and
// `aria-activedescendant` names the active row. The arrow keys, Home, End, Page Up and Page Down
// move it; Enter or Space shows that worker. Each row reads as one sentence.

import { h, KeyedList, setAttr, setHidden, setText } from '../dom.ts';
import { KIND_LABEL, STATE_LABEL, callsText, cpuPct, ramText, sizeText, stateNote, workerChips, workerLabel } from '../fleet-model.ts';
import type { Chip, FleetWorker } from '../fleet-model.ts';
import { fmtCount, plural } from '../format.ts';
import type { UpdatesResponse } from '../types.ts';
import { VirtualList } from '../virtual-list.ts';

/** Row height in px: two lines, as the mockup's rows with a second line under the worker and kind. */
export const WORKER_ROW_H = 62;
const SKELETON_ROWS = 6;
const COLUMNS = ['Worker', 'Kind', 'Capabilities and labels', 'Calls', 'CPU', 'RAM', 'State'];

interface RowEls {
  readonly id: HTMLSpanElement;
  readonly version: HTMLSpanElement;
  readonly name: HTMLSpanElement;
  readonly kind: HTMLSpanElement;
  readonly size: HTMLSpanElement;
  readonly chips: KeyedList<Chip, HTMLSpanElement>;
  readonly calls: HTMLSpanElement;
  readonly cpu: HTMLSpanElement;
  readonly ram: HTMLSpanElement;
  readonly state: HTMLSpanElement;
  readonly note: HTMLSpanElement;
}

/** An element id for a worker's row (ids are free text in the controller). */
export function workerRowId(worker: string): string {
  return `worker-row-${worker.replace(/[^\w-]/g, '_')}`;
}

export interface WorkerListView {
  readonly el: HTMLElement;
  /** `rows: null` while loading. */
  update(rows: readonly FleetWorker[] | null, selected: string | null, now: number, updates: UpdatesResponse | null): void;
  destroy(): void;
}

function skeletonRow(): HTMLElement {
  const cell = (cls: string, text: string): HTMLElement => h('span', { class: `cell ${cls}` }, h('span', { class: 'skel' }, text));
  return h(
    'div',
    { class: 'wrow' },
    cell('c-wid', 'w-00'),
    cell('c-kind', 'Virtual machine'),
    cell('c-caps', 'agent sandboxes · label'),
    cell('c-calls', '0 / 0'),
    cell('c-cpu', '00%'),
    cell('c-ram', '00 / 00 GB'),
    cell('c-wst', 'Online'),
  );
}

export function createWorkerList(onPick: (id: string) => void): WorkerListView {
  const parts = new WeakMap<HTMLElement, RowEls>();
  let rows: readonly FleetWorker[] = [];
  let selected: string | null = null;
  let now = 0;
  let updates: UpdatesResponse | null = null;
  /** The row the keyboard is on. */
  let active: string | null = null;

  const head = h(
    'div',
    { class: 'wrow whead', 'aria-hidden': 'true' },
    COLUMNS.map((c) => h('span', { class: 'cell' }, c)),
  );
  const scroller = h('div', { class: 'wlist', role: 'listbox', tabindex: 0, 'aria-label': 'Workers' });
  const skeleton = h('div', { class: 'wlist-sk busy', 'aria-hidden': 'true' }, Array.from({ length: SKELETON_ROWS }, skeletonRow));
  const emptyEl = h('p', { class: 'wlist-empty' }, 'No workers yet. Add one below: it dials out to the controller, so it needs no open port.');
  const count = h('span', { class: 'note skel' }, '0 workers');
  const table = h('div', { class: 'wtbl' }, head, scroller, skeleton, emptyEl);
  const el = h(
    'section',
    { class: 'workers-sec', 'aria-labelledby': 'workers-h' },
    h(
      'div',
      { class: 'workers-h' },
      h('h2', { id: 'workers-h' }, 'Workers'),
      h('span', { class: 'note' }, 'capabilities come from each worker’s own check, sent when it connects'),
    ),
    h('div', { class: 'tbl-x' }, table),
    h('div', { class: 'tfoot' }, count),
  );

  const syncActive = (): void => {
    const index = active === null ? -1 : rows.findIndex((w) => w.id === active);
    const row = index >= 0 ? list.rendered.get(index) : undefined;
    setAttr(scroller, 'aria-activedescendant', row ? workerRowId(active ?? '') : null);
  };

  const list: VirtualList<FleetWorker> = new VirtualList<FleetWorker>({
    scroller,
    rowHeight: WORKER_ROW_H,
    key: (w) => w.id,
    createRow: () => {
      const id = h('span');
      const version = h('span', { class: 'wver' });
      const name = h('span', { class: 'wsub' });
      const kind = h('span', { class: 'wkind' });
      const size = h('span', { class: 'wsub' });
      const chipsEl = h('span', { class: 'cell c-caps' });
      const chips = new KeyedList<Chip, HTMLSpanElement>(chipsEl, {
        key: (c) => c.text,
        create: () => h('span', { class: 'cap' }),
        update: (span, c) => {
          setAttr(span, 'class', `cap cap-${c.level}`);
          setText(span, c.text);
        },
      });
      const calls = h('span', { class: 'cell c-calls mono' });
      const cpu = h('span', { class: 'cell c-cpu mono' });
      const ram = h('span', { class: 'cell c-ram mono' });
      const state = h('span', { class: 'wst' });
      const note = h('span', { class: 'wsub' });
      const row = h(
        'div',
        { class: 'wrow', role: 'option' },
        h('span', { class: 'cell c-wid' }, h('span', { class: 'wid mono' }, id, ' ', version), name),
        h('span', { class: 'cell c-kind' }, kind, size),
        chipsEl,
        calls,
        cpu,
        ram,
        h('span', { class: 'cell c-wst' }, state, note),
      );
      parts.set(row, { id, version, name, kind, size, chips, calls, cpu, ram, state, note });
      return row;
    },
    renderRow: (row, w, i) => {
      const e = parts.get(row);
      if (!e) return;
      setAttr(row, 'id', workerRowId(w.id));
      setAttr(row, 'data-key', w.id);
      setAttr(row, 'aria-label', workerLabel(w, now, updates));
      setAttr(row, 'aria-selected', w.id === selected ? 'true' : 'false');
      setAttr(row, 'aria-posinset', i + 1);
      setAttr(row, 'aria-setsize', rows.length);
      row.classList.toggle('is-active', w.id === active);
      row.classList.toggle('is-revoked', w.state === 'revoked');
      setText(e.id, w.id);
      setText(e.version, w.caps.build?.version ?? '');
      setText(e.name, w.name);
      setText(e.kind, KIND_LABEL[w.caps.isolation]);
      setText(e.size, sizeText(w.caps));
      e.chips.update(workerChips(w, updates));
      setText(e.calls, callsText(w));
      const cpu = w.live ? cpuPct(w.caps, w.load) : null;
      setText(e.cpu, cpu === null ? '—' : `${cpu}%`);
      setText(e.ram, w.live ? ramText(w.caps, w.load) : ramText(w.caps, {}));
      setAttr(e.state, 'class', `wst ws-${w.state}`);
      setText(e.state, STATE_LABEL[w.state]);
      const note = stateNote(w, now);
      setText(e.note, note);
      setHidden(e.note, note === '');
    },
    onRender: syncActive,
  });

  const moveTo = (index: number): void => {
    const w = rows[Math.max(0, Math.min(rows.length - 1, index))];
    if (!w) return;
    active = w.id;
    list.scrollToIndex(rows.indexOf(w));
    list.refresh(true);
  };

  scroller.addEventListener('focus', () => {
    if (active !== null && rows.some((w) => w.id === active)) return;
    const start = rows.findIndex((w) => w.id === selected);
    moveTo(start >= 0 ? start : 0);
  });

  scroller.addEventListener('keydown', (ev) => {
    const at = rows.findIndex((w) => w.id === active);
    const page = Math.max(1, Math.floor(scroller.clientHeight / WORKER_ROW_H) - 1);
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
  /** The scroll bar's width, as `--bar`, so the header's columns line up with the rows'. */
  const fitHeader = (): void => {
    const bar = scroller.offsetWidth - scroller.clientWidth;
    if (bar === fitted) return;
    fitted = bar;
    table.style.setProperty('--bar', `${bar}px`);
  };
  const resized = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => {
    list.refresh();
    fitHeader();
  });
  resized?.observe(scroller);

  let shown: readonly [readonly FleetWorker[] | null, string | null, number, UpdatesResponse | null] | null = null;

  return {
    el,
    update(next, sel, at, upd) {
      if (shown?.[0] === next && shown[1] === sel && shown[2] === at && shown[3] === upd) return;
      const resize = next?.length !== shown?.[0]?.length;
      shown = [next, sel, at, upd];
      updates = upd;
      const loading = next === null;
      rows = next ?? [];
      selected = sel;
      now = at;
      setHidden(skeleton, !loading);
      setHidden(scroller, loading || rows.length === 0);
      setHidden(emptyEl, loading || rows.length > 0);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      el.classList.toggle('busy', loading);
      count.classList.toggle('skel', loading);
      const revoked = rows.filter((w) => w.state === 'revoked').length;
      setText(count, `${plural(rows.length - revoked, 'worker')}${revoked > 0 ? ` · ${fmtCount(revoked)} revoked, listed last` : ''}`);
      list.setItems(rows);
      if (resize) fitHeader();
    },
    destroy() {
      resized?.disconnect();
      list.destroy();
    },
  };
}
