import { describe, expect, it, vi } from 'vitest';
import { VirtualList, visibleRange } from './virtual-list.ts';

describe('visibleRange', () => {
  const base = { scrollTop: 0, viewport: 100, rowHeight: 20, count: 1000, overscan: 2 };

  it('covers the viewport plus the overscan', () => {
    expect(visibleRange(base)).toEqual({ start: 0, end: 8, total: 20_000 });
    expect(visibleRange({ ...base, scrollTop: 400 })).toEqual({ start: 18, end: 28, total: 20_000 });
    expect(visibleRange({ ...base, scrollTop: 410 })).toEqual({ start: 18, end: 28, total: 20_000 });
  });

  it('stays within the list', () => {
    expect(visibleRange({ ...base, scrollTop: 19_990 })).toEqual({ start: 997, end: 1000, total: 20_000 });
    expect(visibleRange({ ...base, count: 3 })).toEqual({ start: 0, end: 3, total: 60 });
    expect(visibleRange({ ...base, count: 0 })).toEqual({ start: 0, end: 0, total: 0 });
    expect(visibleRange({ ...base, scrollTop: -50 })).toEqual({ start: 0, end: 8, total: 20_000 });
  });
});

describe('VirtualList', () => {
  function setup(count: number) {
    const scroller = document.createElement('div');
    document.body.replaceChildren(scroller);
    // jsdom does no layout, so the scroll position is played by hand.
    let top = 0;
    Object.defineProperty(scroller, 'scrollTop', { configurable: true, get: () => top });
    const renderRow = vi.fn((el: HTMLElement, item: string) => {
      el.textContent = item;
    });
    const list = new VirtualList<string>({
      scroller,
      rowHeight: 20,
      overscan: 2,
      renderRow,
      viewportHeight: () => 100,
      schedule: (fn) => {
        fn();
      },
    });
    list.setItems(Array.from({ length: count }, (_, i) => `row ${i}`));
    const scrollTo = (to: number) => {
      top = to;
      scroller.dispatchEvent(new Event('scroll'));
    };
    return { scroller, list, renderRow, scrollTo };
  }

  it('renders only the rows in view, at their place', () => {
    const { scroller, list } = setup(10_000);
    const spacer = scroller.firstElementChild as HTMLElement;
    expect(spacer.style.height).toBe('200000px');
    expect(spacer.children).toHaveLength(8);
    expect(Array.from(list.rendered.keys())).toEqual([0, 1, 2, 3, 4, 5, 6, 7]);
    expect(list.rendered.get(3)?.style.transform).toBe('translateY(60px)');
    expect(list.rendered.get(3)?.textContent).toBe('row 3');
  });

  it('reuses rows while scrolling and keeps the DOM small', () => {
    const { scroller, list, renderRow, scrollTo } = setup(10_000);
    const nodes = new Set(scroller.querySelectorAll('[data-index]'));
    renderRow.mockClear();
    scrollTo(4000);
    expect(Array.from(list.rendered.keys()).sort((a, b) => a - b)).toEqual([198, 199, 200, 201, 202, 203, 204, 205, 206, 207]);
    const now = Array.from(scroller.querySelectorAll('[data-index]'));
    expect(now).toHaveLength(10);
    expect(now.filter((n) => nodes.has(n))).toHaveLength(8);
    expect(renderRow).toHaveBeenCalledTimes(10);
    expect(list.rendered.get(200)?.textContent).toBe('row 200');
    expect(list.rendered.get(200)?.style.transform).toBe('translateY(4000px)');
    // A small scroll only renders the rows that came into view.
    renderRow.mockClear();
    scrollTo(4020);
    expect(renderRow).toHaveBeenCalledTimes(1);
  });

  it('re-renders the visible rows when the items change, and cleans up', () => {
    const { scroller, list, renderRow } = setup(5);
    renderRow.mockClear();
    list.setItems(['a', 'b']);
    expect(renderRow).toHaveBeenCalledTimes(2);
    expect(scroller.querySelectorAll('[data-index]')).toHaveLength(2);
    list.destroy();
    expect(scroller.children).toHaveLength(0);
  });
});

describe('VirtualList with keys', () => {
  function setup(items: readonly string[]) {
    const scroller = document.createElement('div');
    document.body.replaceChildren(scroller);
    let top = 0;
    Object.defineProperty(scroller, 'scrollTop', {
      configurable: true,
      get: () => top,
      set: (v: number) => {
        top = v;
      },
    });
    const renderRow = vi.fn((el: HTMLElement, item: string) => {
      el.textContent = item;
    });
    const onRender = vi.fn();
    const list = new VirtualList<string>({
      scroller,
      rowHeight: 20,
      overscan: 0,
      renderRow,
      key: (item) => item,
      onRender,
      viewportHeight: () => 60,
      schedule: (fn) => {
        fn();
      },
    });
    list.setItems(items);
    const byText = (text: string): HTMLElement | undefined => [...list.rendered.values()].find((el) => el.textContent === text);
    return { scroller, list, renderRow, onRender, byText, top: () => top };
  }

  it('moves a row with its item when the list reorders', () => {
    const t = setup(['a', 'b', 'c', 'd']);
    const b = t.byText('b');
    expect(b?.style.transform).toBe('translateY(20px)');
    t.list.setItems(['b', 'a', 'c', 'd']);
    expect(t.byText('b')).toBe(b);
    expect(b?.style.transform).toBe('translateY(0px)');
    expect(t.onRender).toHaveBeenCalledTimes(2);
  });

  it('only fills a fresh row on a plain refresh', () => {
    const t = setup(['a', 'b', 'c', 'd', 'e', 'f']);
    t.renderRow.mockClear();
    t.list.refresh();
    expect(t.renderRow).not.toHaveBeenCalled();
    t.list.refresh(true);
    expect(t.renderRow).toHaveBeenCalledTimes(4);
  });

  it('scrolls the least needed to show a row whole', () => {
    const items = Array.from({ length: 50 }, (_, i) => `r${i}`);
    const t = setup(items);
    t.list.scrollToIndex(10);
    expect(t.top()).toBe(10 * 20 + 20 - 60);
    expect(t.byText('r10')).toBeDefined();
    t.list.scrollToIndex(2);
    expect(t.top()).toBe(40);
    t.list.scrollToIndex(3);
    expect(t.top()).toBe(40);
  });
});
