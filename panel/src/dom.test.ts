import { describe, expect, it, vi } from 'vitest';
import { KeyedList, byId, h, s, setAttr, setText, setWidthPct } from './dom.ts';

describe('DOM helpers', () => {
  it('builds elements with attributes and children', () => {
    const el = h('p', { class: 'x', hidden: true, title: null, 'data-n': 3 }, 'a', 1, null, false, [h('b', null, 'c')]);
    expect(el.outerHTML).toBe('<p class="x" hidden="" data-n="3">a1<b>c</b></p>');
    const svg = s('svg', { viewBox: '0 0 1 1' }, s('circle', { r: 3 }));
    expect(svg.namespaceURI).toBe('http://www.w3.org/2000/svg');
    expect(svg.firstElementChild?.getAttribute('r')).toBe('3');
  });

  it('only writes when a value changes', () => {
    const el = h('span', { title: 'a' }, 'x');
    const spy = vi.spyOn(el, 'setAttribute');
    setAttr(el, 'title', 'a');
    setText(el, 'x');
    expect(spy).not.toHaveBeenCalled();
    setAttr(el, 'title', 'b');
    expect(spy).toHaveBeenCalledTimes(1);
    setAttr(el, 'title', null);
    expect(el.hasAttribute('title')).toBe(false);
    setWidthPct(el, 42.5);
    expect(el.style.width).toBe('42.5%');
  });

  it('finds elements by id and checks their type', () => {
    document.body.replaceChildren(h('form', { id: 'f' }));
    expect(byId('f', HTMLFormElement)).toBeInstanceOf(HTMLFormElement);
    expect(() => byId('f', HTMLInputElement)).toThrow('#f is missing or is not a HTMLInputElement');
    expect(() => byId('nope', HTMLElement)).toThrow();
  });
});

describe('KeyedList', () => {
  const make = () => {
    const parent = h('ul');
    const create = vi.fn((item: string) => h('li', { 'data-k': item }));
    const list = new KeyedList<string, HTMLLIElement>(parent, {
      key: (item) => item,
      create,
      update: (el, item, i) => {
        setText(el, `${i}:${item}`);
      },
    });
    const texts = () => Array.from(parent.children, (c) => c.textContent);
    return { parent, list, create, texts };
  };

  it('creates, keeps, moves and removes by key', () => {
    const { parent, list, create, texts } = make();
    list.update(['a', 'b', 'c']);
    const [a, b, c] = Array.from(parent.children);
    expect(texts()).toEqual(['0:a', '1:b', '2:c']);

    list.update(['c', 'a', 'd']);
    expect(texts()).toEqual(['0:c', '1:a', '2:d']);
    expect(parent.children[0]).toBe(c);
    expect(parent.children[1]).toBe(a);
    expect(b?.isConnected).toBe(false);
    expect(create).toHaveBeenCalledTimes(4);
    expect(list.size).toBe(3);
  });

  it('moves as few nodes as it can', () => {
    const { parent, list } = make();
    list.update(['a', 'b', 'c', 'd']);
    const spy = vi.spyOn(parent, 'insertBefore');
    list.update(['a', 'b', 'c', 'd']);
    expect(spy).not.toHaveBeenCalled();
    list.update(['d', 'a', 'b', 'c']);
    expect(spy).toHaveBeenCalledTimes(1);
  });

  it('gives repeated keys their own elements', () => {
    const { list, texts } = make();
    list.update(['x', 'x', 'y']);
    expect(texts()).toEqual(['0:x', '1:x', '2:y']);
    expect(list.get('x#2')).toBeDefined();
  });
});
