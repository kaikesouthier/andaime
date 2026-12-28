// A long list shown as a listbox: a virtual list (only the rows in view are in the DOM, so a list
// of thousands stays light), whose rows follow their item by key, so a live update moves a row
// instead of refilling it and rewrites only the texts that changed. The Network page's blocked
// requests and the Settings page's enrollment tokens use it.
//
// For the keyboard it is the Agents list's pattern: the list holds the focus and
// `aria-activedescendant` names the active row, so focus never sits on a row the virtual list
// recycles. The arrow keys, Home, End, Page Up and Page Down move the active row; Enter or Space,
// or a click, picks it. The column heads are for the eye; each row reads as one sentence.

import { h, setAttr, setHidden, setText } from '../dom.ts';
import { VirtualList } from '../virtual-list.ts';

export interface ListCell<T> {
  /** The cell's class, which places it in the row's grid. */
  readonly cls: string;
  readonly text: (item: T) => string;
  /** A badge's class (`badge b-…`): the text is drawn as a badge. */
  readonly badge?: (item: T) => string;
}

export interface ListboxOptions<T> {
  /** The listbox's accessible name. */
  readonly label: string;
  /** Row element ids start with it, so two lists on a page never share one. */
  readonly idPrefix: string;
  /** The section's class, which sets the rows' grid. */
  readonly className: string;
  readonly rowHeight: number;
  /** Column heads; empty for a list without them. */
  readonly heads: readonly string[];
  readonly cells: readonly ListCell<T>[];
  readonly key: (item: T) => string;
  /** What a screen reader says for a row. */
  readonly rowLabel: (item: T) => string;
  readonly onPick: (item: T) => void;
  /** Placeholder texts for the loading rows, one per cell. */
  readonly skeleton: readonly string[];
}

export interface ListboxView<T> {
  readonly el: HTMLElement;
  /** `items: null` while loading; `empty` is said when there are none. */
  update(items: readonly T[] | null, empty: string): void;
  destroy(): void;
}

const SKELETON_ROWS = 6;

/** An element id for a row: keys are free text. */
export function listRowId(prefix: string, key: string): string {
  return `${prefix}-${key.replace(/[^\w-]/g, '_')}`;
}

export function createListbox<T>(o: ListboxOptions<T>): ListboxView<T> {
  const parts = new WeakMap<HTMLElement, readonly HTMLElement[]>();
  let items: readonly T[] = [];
  /** The key of the row the keyboard is on. */
  let active: string | null = null;

  const head =
    o.heads.length === 0
      ? null
      : h('div', { class: 'lrow lhead', 'aria-hidden': 'true' }, o.heads.map((c, i) => h('span', { class: `cell ${o.cells[i]?.cls ?? ''}` }, c)));
  const scroller = h('div', { class: 'lbox', role: 'listbox', tabindex: 0, 'aria-label': o.label });
  const skeleton = h(
    'div',
    { class: 'lbox-sk', 'aria-hidden': 'true' },
    Array.from({ length: SKELETON_ROWS }, () =>
      h('div', { class: 'lrow' }, o.cells.map((c, i) => h('span', { class: `cell ${c.cls}` }, h('span', { class: 'skel' }, o.skeleton[i] ?? '…')))),
    ),
  );
  const emptyEl = h('p', { class: 'lbox-empty' });
  const table = h('div', { class: 'ltbl' }, head, scroller, skeleton, emptyEl);
  const el = h('div', { class: `lsec ${o.className}` }, h('div', { class: 'tbl-x' }, table));

  const keyAt = (index: number): string | null => {
    const item = items[index];
    return item === undefined ? null : o.key(item);
  };

  const syncActive = (): void => {
    const index = active === null ? -1 : items.findIndex((it) => o.key(it) === active);
    const row = index >= 0 ? list.rendered.get(index) : undefined;
    setAttr(scroller, 'aria-activedescendant', row && active !== null ? listRowId(o.idPrefix, active) : null);
  };

  const list: VirtualList<T> = new VirtualList<T>({
    scroller,
    rowHeight: o.rowHeight,
    key: (it) => o.key(it),
    createRow: () => {
      // A badge sits in its cell; the text goes in the badge.
      const texts: HTMLElement[] = [];
      const cells = o.cells.map((c) => {
        const cell = h('span', { class: `cell ${c.cls}` });
        const text = c.badge ? h('span', { class: 'badge' }) : cell;
        if (text !== cell) cell.append(text);
        texts.push(text);
        return cell;
      });
      const row = h('div', { class: 'lrow', role: 'option' }, cells);
      parts.set(row, texts);
      return row;
    },
    renderRow: (row, it, i) => {
      const cells = parts.get(row);
      if (!cells) return;
      const key = o.key(it);
      setAttr(row, 'id', listRowId(o.idPrefix, key));
      setAttr(row, 'data-key', key);
      setAttr(row, 'aria-label', o.rowLabel(it));
      setAttr(row, 'aria-selected', key === active ? 'true' : 'false');
      setAttr(row, 'aria-posinset', i + 1);
      setAttr(row, 'aria-setsize', items.length);
      row.classList.toggle('is-active', key === active);
      o.cells.forEach((c, n) => {
        const cell = cells[n];
        if (!cell) return;
        setText(cell, c.text(it));
        if (c.badge) setAttr(cell, 'class', c.badge(it));
      });
    },
    onRender: syncActive,
  });

  const moveTo = (index: number): void => {
    const at = Math.max(0, Math.min(items.length - 1, index));
    const key = keyAt(at);
    if (key === null) return;
    active = key;
    list.scrollToIndex(at);
    list.refresh(true);
  };

  const pick = (key: string): void => {
    const it = items.find((x) => o.key(x) === key);
    if (it !== undefined) o.onPick(it);
  };

  scroller.addEventListener('focus', () => {
    if (active !== null && items.some((it) => o.key(it) === active)) return;
    moveTo(0);
  });

  scroller.addEventListener('keydown', (ev) => {
    const at = items.findIndex((it) => o.key(it) === active);
    const page = Math.max(1, Math.floor(scroller.clientHeight / o.rowHeight) - 1);
    let to: number | null = null;
    if (ev.key === 'ArrowDown') to = at + 1;
    else if (ev.key === 'ArrowUp') to = at - 1;
    else if (ev.key === 'Home') to = 0;
    else if (ev.key === 'End') to = items.length - 1;
    else if (ev.key === 'PageDown') to = at + page;
    else if (ev.key === 'PageUp') to = at - page;
    else if ((ev.key === 'Enter' || ev.key === ' ') && active !== null) {
      ev.preventDefault();
      pick(active);
      return;
    }
    if (to === null) return;
    ev.preventDefault();
    moveTo(to);
  });

  scroller.addEventListener('click', (ev) => {
    const row = ev.target instanceof Element ? ev.target.closest('[data-key]') : null;
    const key = row?.getAttribute('data-key');
    if (key === null || key === undefined) return;
    active = key;
    list.refresh(true);
    pick(key);
  });

  // The list's height follows the window: render the rows a taller list shows.
  const resized = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => {
    list.refresh();
  });
  resized?.observe(scroller);

  /** What the list shows, so an update that changes nothing does nothing. */
  let shown: readonly [readonly T[] | null, string] | null = null;

  return {
    el,
    update(next, empty) {
      if (shown?.[0] === next && shown[1] === empty) return;
      shown = [next, empty];
      const loading = next === null;
      items = next ?? [];
      if (active !== null && !items.some((it) => o.key(it) === active)) active = null;
      setHidden(skeleton, !loading);
      setHidden(scroller, loading || items.length === 0);
      setHidden(emptyEl, loading || items.length > 0);
      setText(emptyEl, empty);
      el.classList.toggle('busy', loading);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      list.setItems(items);
    },
    destroy() {
      resized?.disconnect();
      list.destroy();
    },
  };
}
