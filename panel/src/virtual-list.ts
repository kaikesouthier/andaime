// A list of fixed-height rows that renders only the rows in view (plus a few on each side), for
// the long lists of the panel (agents, events). Rows are positioned with transforms and reused as
// the list scrolls, so scrolling through thousands of items touches a few dozen nodes. With a
// `key`, a row follows its item: when the list reorders, the row moves instead of being refilled.

/** Rows `[start, end)` to render, and the list's full height. */
export interface Range {
  readonly start: number;
  readonly end: number;
  readonly total: number;
}

export function visibleRange(p: {
  readonly scrollTop: number;
  readonly viewport: number;
  readonly rowHeight: number;
  readonly count: number;
  readonly overscan: number;
}): Range {
  const total = p.count * p.rowHeight;
  if (p.count <= 0 || p.rowHeight <= 0) return { start: 0, end: 0, total: 0 };
  const first = Math.floor(Math.max(0, p.scrollTop) / p.rowHeight);
  const visible = Math.ceil(Math.max(0, p.viewport) / p.rowHeight) + 1;
  const start = Math.min(p.count, Math.max(0, first - p.overscan));
  const end = Math.min(p.count, first + visible + p.overscan);
  return { start, end, total };
}

export interface VirtualListOptions<T> {
  /** The scrolling element (`overflow-y: auto` and a height, set in CSS). */
  readonly scroller: HTMLElement;
  readonly rowHeight: number;
  /** Rows rendered beyond each edge of the viewport. Default 6. */
  readonly overscan?: number;
  /** Creates an empty row element; default a `<div>`. */
  readonly createRow?: () => HTMLElement;
  /** Fills a row for an item; called again when the row is reused for another item. */
  readonly renderRow: (el: HTMLElement, item: T, index: number) => void;
  /** Schedules a scroll update; default `requestAnimationFrame`. */
  readonly schedule?: (fn: () => void) => void;
  /** The viewport height; default the scroller's `clientHeight`. */
  readonly viewportHeight?: () => number;
  /** Identifies an item (keys must be unique); default its index. */
  readonly key?: (item: T, index: number) => string | number;
  /** Called after every render pass (scroll, new items). */
  readonly onRender?: () => void;
}

export class VirtualList<T> {
  readonly #o: VirtualListOptions<T>;
  readonly #spacer: HTMLElement;
  /** Rendered rows by item index. */
  #rows = new Map<number, HTMLElement>();
  /** Rendered rows by item key. */
  #byKey = new Map<string | number, HTMLElement>();
  #items: readonly T[] = [];
  #pending = false;

  constructor(opts: VirtualListOptions<T>) {
    this.#o = opts;
    const doc = opts.scroller.ownerDocument;
    this.#spacer = doc.createElement('div');
    this.#spacer.className = 'vlist';
    this.#spacer.style.position = 'relative';
    opts.scroller.replaceChildren(this.#spacer);
    opts.scroller.addEventListener('scroll', this.#onScroll, { passive: true });
  }

  /** The rows in the DOM, by item index; for tests and focus handling. */
  get rendered(): ReadonlyMap<number, HTMLElement> {
    return this.#rows;
  }

  setItems(items: readonly T[]): void {
    this.#items = items;
    this.refresh(true);
  }

  /** Renders the rows in view; `all` re-renders rows whose item may have changed. */
  refresh(all = false): void {
    const o = this.#o;
    const range = visibleRange({
      scrollTop: o.scroller.scrollTop,
      viewport: o.viewportHeight?.() ?? o.scroller.clientHeight,
      rowHeight: o.rowHeight,
      count: this.#items.length,
      overscan: o.overscan ?? 6,
    });
    const height = `${range.total}px`;
    if (this.#spacer.style.height !== height) this.#spacer.style.height = height;
    const keyOf = o.key ?? ((_item: T, i: number) => i);
    const wanted = new Map<string | number, number>();
    for (let i = range.start; i < range.end; i++) {
      const item = this.#items[i];
      if (item !== undefined) wanted.set(keyOf(item, i), i);
    }
    const free: HTMLElement[] = [];
    for (const [key, el] of this.#byKey) {
      if (!wanted.has(key)) {
        free.push(el);
        this.#byKey.delete(key);
      }
    }
    this.#rows = new Map();
    for (const [key, i] of wanted) {
      const item = this.#items[i];
      if (item === undefined) continue;
      let el = this.#byKey.get(key);
      const fresh = !el;
      if (!el) {
        el = free.pop() ?? this.#newRow();
        this.#byKey.set(key, el);
      }
      if (el.dataset['index'] !== String(i)) {
        el.style.transform = `translateY(${i * o.rowHeight}px)`;
        el.dataset['index'] = String(i);
      }
      this.#rows.set(i, el);
      if (fresh || all) o.renderRow(el, item, i);
    }
    for (const el of free) el.remove();
    o.onRender?.();
  }

  /** Scrolls the least needed to show row `index` whole, and renders it now. */
  scrollToIndex(index: number): void {
    const o = this.#o;
    const top = index * o.rowHeight;
    const viewport = o.viewportHeight?.() ?? o.scroller.clientHeight;
    if (top < o.scroller.scrollTop) o.scroller.scrollTop = top;
    else if (top + o.rowHeight > o.scroller.scrollTop + viewport) o.scroller.scrollTop = top + o.rowHeight - viewport;
    this.refresh();
  }

  destroy(): void {
    this.#o.scroller.removeEventListener('scroll', this.#onScroll);
    this.#spacer.remove();
    this.#rows.clear();
    this.#byKey.clear();
  }

  #newRow(): HTMLElement {
    const el = this.#o.createRow?.() ?? this.#o.scroller.ownerDocument.createElement('div');
    el.style.position = 'absolute';
    el.style.left = '0';
    el.style.right = '0';
    el.style.height = `${this.#o.rowHeight}px`;
    this.#spacer.append(el);
    return el;
  }

  readonly #onScroll = (): void => {
    if (this.#pending) return;
    this.#pending = true;
    const run = (): void => {
      this.#pending = false;
      this.refresh();
    };
    if (this.#o.schedule) this.#o.schedule(run);
    else requestAnimationFrame(run);
  };
}
