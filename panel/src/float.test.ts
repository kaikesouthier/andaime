import { afterEach, describe, expect, it, vi } from 'vitest';
import { FloatLayer, clampRect, firstRect } from './float.ts';
import { $ } from './test/page.ts';

afterEach(() => {
  document.body.replaceChildren();
  sessionStorage.clear();
});

/** A pointer event; jsdom's MouseEvent carries what the window reads. */
const pointer = (type: string, x: number, y: number): MouseEvent => new MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX: x, clientY: y });

function viewport(w: number, hh: number): void {
  Object.defineProperty(document.documentElement, 'clientWidth', { configurable: true, value: w });
  Object.defineProperty(document.documentElement, 'clientHeight', { configurable: true, value: hh });
}

const place = (el: HTMLElement): readonly string[] => [el.style.left, el.style.top, el.style.width, el.style.height];

describe('a floating window', () => {
  it('stays inside the viewport, shrunk when it must be', () => {
    expect(clampRect({ x: 900, y: -50, w: 480, h: 600 }, 1024, 768)).toEqual({ x: 536, y: 8, w: 480, h: 600 });
    expect(clampRect({ x: -20, y: 700, w: 2000, h: 2000 }, 1024, 768)).toEqual({ x: 8, y: 8, w: 1008, h: 752 });
    // Never smaller than it can be used.
    expect(clampRect({ x: 0, y: 0, w: 10, h: 10 }, 1024, 768)).toEqual({ x: 8, y: 8, w: 200, h: 160 });
    // Windows cascade from the top right; on a phone the first is a sheet at the bottom.
    expect(firstRect(0, 1440, 900)).toEqual({ x: 936, y: 72, w: 480, h: 620 });
    expect(firstRect(1, 1440, 900)).toEqual({ x: 908, y: 100, w: 480, h: 620 });
    expect(firstRect(0, 375, 812)).toEqual({ x: 8, y: 219, w: 359, h: 585 });
    expect(firstRect(0, 1440, 900, 440).h).toBe(440);
  });

  it('is a labelled dialog that drags by its bar within the viewport and keeps its place', () => {
    viewport(1024, 768);
    const layer = new FloatLayer(document);
    const opener = document.body.appendChild(document.createElement('button'));
    opener.focus();
    const onClose = vi.fn();
    const win = layer.create({ key: 'agent:builder-1', name: 'builder-1', onClose });
    const el = win.el;
    expect(el.getAttribute('role')).toBe('dialog');
    expect(document.getElementById(el.getAttribute('aria-labelledby') ?? '')?.textContent).toBe('builder-1');
    expect($(el, '.fw-x').getAttribute('aria-label')).toBe('Close builder-1');
    expect(document.activeElement).toBe(el);
    expect(place(el)).toEqual(['520px', '72px', '480px', '620px']);

    const bar = $(el, '.fw-bar');
    bar.dispatchEvent(pointer('pointerdown', 600, 80));
    bar.dispatchEvent(pointer('pointermove', 400, 120));
    expect(place(el)).toEqual(['320px', '112px', '480px', '620px']);
    // Far past the top left: it stops at the edge.
    bar.dispatchEvent(pointer('pointermove', -900, -900));
    expect(place(el)).toEqual(['8px', '8px', '480px', '620px']);
    // Past the bottom right.
    bar.dispatchEvent(pointer('pointermove', 5000, 5000));
    expect(place(el)).toEqual(['536px', '140px', '480px', '620px']);
    bar.dispatchEvent(pointer('pointerup', 5000, 5000));
    bar.dispatchEvent(pointer('pointermove', 0, 0));
    expect(place(el)).toEqual(['536px', '140px', '480px', '620px']);
    // The close button does not start a drag.
    $(el, '.fw-x').dispatchEvent(pointer('pointerdown', 1000, 150));
    bar.dispatchEvent(pointer('pointermove', 0, 0));
    expect(place(el)).toEqual(['536px', '140px', '480px', '620px']);

    // Escape closes it and gives the focus back to what opened it.
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(el.isConnected).toBe(false);
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(opener);
    win.close();
    expect(onClose).toHaveBeenCalledTimes(1);

    // Opened again in the session, it is where it was left; a smaller viewport moves it in.
    viewport(800, 600);
    const again = layer.create({ key: 'agent:builder-1', name: 'builder-1', onClose });
    expect(place(again.el)).toEqual(['312px', '8px', '480px', '584px']);
  });

  it('comes to the front when clicked or focused, and the close button closes it', () => {
    viewport(1440, 900);
    const layer = new FloatLayer(document);
    const a = layer.create({ key: 'a', name: 'a', onClose: () => undefined });
    const b = layer.create({ key: 'b', name: 'b', onClose: () => undefined });
    expect(layer.open).toBe(2);
    expect([a.el.style.zIndex, b.el.style.zIndex]).toEqual(['41', '42']);
    expect(b.el.classList.contains('fw-top')).toBe(true);
    a.body.dispatchEvent(pointer('pointerdown', 10, 10));
    expect([a.el.style.zIndex, b.el.style.zIndex]).toEqual(['42', '41']);
    expect(a.el.classList.contains('fw-top')).toBe(true);
    // b has had the focus since it opened; its button taking it brings b up.
    $(b.el, '.fw-x').focus();
    expect(b.el.style.zIndex).toBe('42');
    $(b.el, '.fw-x').click();
    expect(layer.open).toBe(1);
    expect(a.el.style.zIndex).toBe('41');
  });
});
