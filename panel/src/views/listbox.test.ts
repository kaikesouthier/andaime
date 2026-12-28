import { afterEach, describe, expect, it, vi } from 'vitest';
import { $, $$, isHidden } from '../test/page.ts';
import { createListbox, listRowId } from './listbox.ts';

interface Item {
  readonly id: string;
  readonly name: string;
  readonly state: 'on' | 'off';
}

const items = (n: number): Item[] => Array.from({ length: n }, (_, i) => ({ id: `i ${i}`, name: `Item ${i}`, state: i % 2 ? 'off' : 'on' }));
const ROW = 40;

afterEach(() => {
  document.body.replaceChildren();
});

function setup(rowsInView = 5) {
  const onPick = vi.fn<(it: Item) => void>();
  const list = createListbox<Item>({
    label: 'Things',
    idPrefix: 'thing',
    className: 'things',
    rowHeight: ROW,
    heads: ['Name', 'State'],
    cells: [
      { cls: 'c-name', text: (it) => it.name },
      { cls: 'c-state', text: (it) => it.state, badge: (it) => `badge b-${it.state}` },
    ],
    key: (it) => it.id,
    rowLabel: (it) => `${it.name}, ${it.state}`,
    onPick,
    skeleton: ['Item 0', 'on'],
  });
  document.body.append(list.el);
  const box = $(list.el, '.lbox');
  Object.defineProperty(box, 'clientHeight', { configurable: true, value: rowsInView * ROW });
  let top = 0;
  Object.defineProperty(box, 'scrollTop', {
    configurable: true,
    get: () => top,
    set: (v: number) => {
      top = v;
    },
  });
  const rows = (): HTMLElement[] => $$(box, '.lrow').sort((a, b) => Number(a.dataset['index']) - Number(b.dataset['index']));
  const key = (k: string): void => {
    box.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true }));
  };
  return { list, box, rows, key, onPick, top: () => top };
}

describe('listbox', () => {
  it('shows grey rows while loading, and says when there is nothing', () => {
    const t = setup();
    t.list.update(null, 'Nothing here.');
    expect(t.list.el.getAttribute('aria-busy')).toBe('true');
    expect(isHidden($(t.list.el, '.lbox-sk'))).toBe(false);
    expect(isHidden(t.box)).toBe(true);
    t.list.update([], 'Nothing here.');
    expect(t.list.el.hasAttribute('aria-busy')).toBe(false);
    expect(isHidden($(t.list.el, '.lbox-sk'))).toBe(true);
    expect($(t.list.el, '.lbox-empty').textContent).toBe('Nothing here.');
    expect(isHidden($(t.list.el, '.lbox-empty'))).toBe(false);
  });

  it('renders only the rows in view, each read as one sentence', () => {
    const t = setup();
    t.list.update(items(1000), '');
    expect(t.rows().length).toBeLessThan(20);
    const first = t.rows()[0];
    expect(first?.getAttribute('role')).toBe('option');
    expect(first?.id).toBe(listRowId('thing', 'i 0'));
    expect(first?.id).toBe('thing-i_0');
    expect(first?.getAttribute('aria-label')).toBe('Item 0, on');
    expect(first?.getAttribute('aria-setsize')).toBe('1000');
    expect(first?.querySelector('.badge')?.className).toBe('badge b-on');
    expect($(t.list.el, '.lhead').getAttribute('aria-hidden')).toBe('true');
  });

  it('moves the active row with the keys, scrolling it into view, and picks it with Enter', () => {
    const t = setup();
    const all = items(50);
    t.list.update(all, '');
    t.box.dispatchEvent(new FocusEvent('focus'));
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_0');
    t.key('ArrowDown');
    t.key('ArrowDown');
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_2');
    expect($(t.box, '#thing-i_2').getAttribute('aria-selected')).toBe('true');
    t.key('End');
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_49');
    expect(t.top()).toBe(50 * ROW - 5 * ROW);
    t.key('PageUp');
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_45');
    t.key('Home');
    t.key('ArrowUp');
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_0');
    t.key('PageDown');
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_4');
    t.key('Enter');
    expect(t.onPick).toHaveBeenLastCalledWith(all[4]);
    t.key(' ');
    expect(t.onPick).toHaveBeenCalledTimes(2);
    t.key('a');
    expect(t.onPick).toHaveBeenCalledTimes(2);
  });

  it('picks a clicked row', () => {
    const t = setup();
    const all = items(3);
    t.list.update(all, '');
    $(t.box, '#thing-i_1 .c-name').click();
    expect(t.onPick).toHaveBeenCalledWith(all[1]);
    expect(t.box.getAttribute('aria-activedescendant')).toBe('thing-i_1');
  });

  it('keeps a row for its item on an update, rewriting only what changed, and forgets a gone active row', () => {
    const t = setup();
    t.list.update(items(3), '');
    const row = $(t.box, '#thing-i_1');
    t.box.dispatchEvent(new FocusEvent('focus'));
    t.key('ArrowDown');
    const next = items(3).map((it) => (it.id === 'i 1' ? { ...it, name: 'Renamed' } : it));
    t.list.update(next, '');
    expect($(t.box, '#thing-i_1')).toBe(row);
    expect(row.querySelector('.c-name')?.textContent).toBe('Renamed');
    const fewer = next.filter((it) => it.id !== 'i 1');
    t.list.update(fewer, '');
    expect(t.box.hasAttribute('aria-activedescendant')).toBe(false);
    // The same list again changes nothing.
    const kept = t.rows();
    t.list.update(fewer, '');
    expect(t.rows()).toEqual(kept);
  });

  it('lets go of its rows when destroyed', () => {
    const t = setup();
    t.list.update(items(3), '');
    t.list.destroy();
    expect($$(t.box, '.lrow')).toHaveLength(0);
  });
});
