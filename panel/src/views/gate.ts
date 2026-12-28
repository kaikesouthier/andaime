// "Merge gate": the latest tasks through the gate, one column per configured check plus the audit
// lens, and the result. Columns come from the controller, so a project's own checks show as set.
// Rows are keyed by task; a check column added or removed adds or removes one cell per row.

import { KeyedList, h, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount } from '../format.ts';
import { CHECK_CELL, gateResult } from '../task-model.ts';
import type { GateRow, GateTable } from '../types.ts';

export interface GateView {
  readonly el: HTMLElement;
  update(gate: GateTable | null, clock: (at: number) => string): void;
}

interface RowEls {
  readonly task: Text;
  readonly checks: HTMLTableCellElement[];
  readonly result: HTMLTableCellElement;
  readonly resultText: Text;
  readonly why: HTMLSpanElement;
}

const SKELETON_ROWS = 5;

/** Keeps `n` cells in `cells`, the added ones going in `row` before `end`. */
function fitCells(row: HTMLTableRowElement, cells: HTMLTableCellElement[], n: number, end: Element, make: () => HTMLTableCellElement): void {
  while (cells.length < n) {
    const c = make();
    row.insertBefore(c, end);
    cells.push(c);
  }
  while (cells.length > n) cells.pop()?.remove();
}

export function createGate(): GateView {
  const parts = new WeakMap<HTMLTableRowElement, RowEls>();
  let clock: (at: number) => string = () => '';
  const resultTh = h('th', { scope: 'col', class: 'g-res' }, 'Result');
  const headRow = h('tr', null, h('th', { scope: 'col', class: 'g-task' }, 'Task'), resultTh);
  const heads: HTMLTableCellElement[] = [];
  const body = h('tbody');
  const rows = new KeyedList<GateRow, HTMLTableRowElement>(body, {
    key: (r) => r.task,
    create: () => {
      const task = document.createTextNode('');
      const resultText = document.createTextNode('');
      const why = h('span', { class: 'sr-only' });
      const result = h('td', null, resultText, why);
      const tr = h('tr', null, h('th', { scope: 'row' }, task), result);
      parts.set(tr, { task, checks: [], result, resultText, why });
      return tr;
    },
    update: (tr, r) => {
      const e = parts.get(tr);
      if (!e) return;
      setText(e.task, `${r.task} ${r.title}`);
      fitCells(tr, e.checks, r.checks.length, e.result, () => h('td'));
      r.checks.forEach((c, i) => {
        const td = e.checks[i];
        if (!td) return;
        setAttr(td, 'class', CHECK_CELL[c]);
        setText(td, c);
      });
      const res = gateResult(r, clock);
      setAttr(e.result, 'class', res.cell);
      setAttr(e.result, 'title', r.reason === '' ? null : r.reason);
      setText(e.resultText, res.text);
      setText(e.why, r.reason === '' ? '' : `: ${r.reason}`);
    },
  });
  const skeleton = h(
    'tbody',
    { class: 'skel-rows', 'aria-hidden': 'true' },
    Array.from({ length: SKELETON_ROWS }, () =>
      h('tr', null, h('td', { colspan: 8 }, h('span', { class: 'skel' }, 'T-000 A task on its way through the gate'))),
    ),
  );
  const table = h('table', { class: 't gate-t' }, h('thead', null, headRow), body, skeleton);
  const note = h('span', { class: 'note skel' }, '0 merged · 0 sent back today');
  const empty = h('p', { class: 'empty gate-empty' }, 'Nothing has reached the merge gate yet.');
  const wrap = h('div', { class: 'tbl-x' }, table);
  const el = h(
    'section',
    { class: 'gate-sec', 'aria-labelledby': 'gate-h' },
    h(
      'div',
      { class: 'gate-head' },
      h('div', { class: 'ph' }, h('h2', { id: 'gate-h' }, 'Merge gate'), note),
      h(
        'p',
        null,
        'One merge at a time onto the latest main. Every check runs on the merged tree, not on the branch. A failure sends the task back to its owner with the log.',
      ),
    ),
    wrap,
    empty,
  );
  return {
    el,
    update(gate, at) {
      clock = at;
      el.classList.toggle('busy', gate === null);
      setAttr(el, 'aria-busy', gate === null ? 'true' : null);
      setHidden(skeleton, gate !== null);
      const cols = gate?.columns ?? [];
      fitCells(headRow, heads, cols.length, resultTh, () => h('th', { scope: 'col' }));
      // Task 26 % and Result 15 %, as in the design; the checks share the rest.
      const width = cols.length > 0 ? Math.floor((59 / cols.length) * 10) / 10 : 0;
      cols.forEach((c, i) => {
        const th = heads[i];
        if (!th) return;
        setText(th, c);
        setWidthPct(th, width);
      });
      rows.update(gate?.rows ?? []);
      if (gate) setText(note, `${fmtCount(gate.merged_today)} merged · ${fmtCount(gate.sent_back_today)} sent back today`);
      const none = gate?.rows.length === 0;
      setHidden(wrap, none);
      setHidden(empty, !none);
    },
  };
}
