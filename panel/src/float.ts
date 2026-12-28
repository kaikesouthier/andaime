// Floating windows: non-modal dialogs over the page, one per agent or worker. A window is dragged
// by its title bar and resized from its corner (CSS `resize`); it stays inside the viewport and
// is put back where it was when it opens again in the same session (sessionStorage). Clicking or
// focusing a window brings it to the front. Escape closes the window that has the focus and gives
// the focus back to what opened it.

import { h } from './dom.ts';
import { icon } from './icons.ts';

/** The lowest window's z-index: above the sidebar drawer (40), below the toasts (50). */
const Z = 41;
/** The least gap between a window and the viewport's edges. */
const EDGE = 8;
const SAVED = 'andaime.win.';
const CLOSE_ICON = [{ path: 'M6 6l12 12M18 6 6 18' }];

export interface Rect {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

/** `r` moved, and shrunk if it must be, to fit a `vw` × `vh` viewport. */
export function clampRect(r: Rect, vw: number, vh: number): Rect {
  const w = Math.max(200, Math.min(r.w, vw - 2 * EDGE));
  const h = Math.max(160, Math.min(r.h, vh - 2 * EDGE));
  return { x: Math.max(EDGE, Math.min(r.x, vw - w - EDGE)), y: Math.max(EDGE, Math.min(r.y, vh - h - EDGE)), w, h };
}

/**
 * Where the `n`th open window goes first, `tall` px at most: stacked from the top right, or a
 * sheet at the bottom on a phone.
 */
export function firstRect(n: number, vw: number, vh: number, tall = 620): Rect {
  if (vw < 600) return clampRect({ x: EDGE, y: vh, w: vw, h: Math.min(tall, Math.round(vh * 0.72)) }, vw, vh);
  const w = Math.min(480, vw - 2 * EDGE);
  return clampRect({ x: vw - w - 24 - 28 * n, y: 72 + 28 * n, w, h: Math.min(tall, vh - 120) }, vw, vh);
}

function isRect(v: unknown): v is Rect {
  return typeof v === 'object' && v !== null && ['x', 'y', 'w', 'h'].every((k) => typeof (v as Record<string, unknown>)[k] === 'number');
}

export interface FloatWindow {
  readonly el: HTMLElement;
  /** The title bar's left part: the name is in it; the owner adds the state dot and the role. */
  readonly head: HTMLElement;
  readonly name: HTMLElement;
  readonly body: HTMLElement;
  readonly front: () => void;
  readonly close: () => void;
}

export interface FloatOptions {
  /** One window per key; its place is saved under it. */
  readonly key: string;
  readonly name: string;
  /** The first height at most, in px. */
  readonly tall?: number;
  readonly onClose: () => void;
}

/** The open windows, in stacking order. */
export class FloatLayer {
  readonly #doc: Document;
  #stack: HTMLElement[] = [];
  #n = 0;

  constructor(doc: Document) {
    this.#doc = doc;
  }

  get open(): number {
    return this.#stack.length;
  }

  #restack(): void {
    this.#stack.forEach((el, i) => {
      el.style.zIndex = String(Z + i);
      el.classList.toggle('fw-top', i === this.#stack.length - 1);
    });
  }

  create(opts: FloatOptions): FloatWindow {
    const doc = this.#doc;
    const view = doc.defaultView;
    // The viewport fixed windows sit in: on a phone `innerWidth` can be the wider layout viewport.
    const root = doc.documentElement;
    const size = (): readonly [number, number] => [root.clientWidth || (view?.innerWidth ?? 1024), root.clientHeight || (view?.innerHeight ?? 768)];
    const id = `fw-${String(++this.#n)}`;
    const name = h('h2', { class: 'fw-name mono', id }, opts.name);
    const head = h('div', { class: 'fw-head' }, name);
    const closeBtn = h('button', { class: 'fw-x', type: 'button', 'aria-label': `Close ${opts.name}` }, icon(CLOSE_ICON));
    const bar = h('div', { class: 'fw-bar' }, head, closeBtn);
    const body = h('div', { class: 'fw-body' });
    const el = h('section', { class: 'fw', role: 'dialog', 'aria-labelledby': id, tabindex: -1 }, bar, body);
    const back = doc.activeElement;
    const store = view?.sessionStorage;

    let rect = firstRect(this.#stack.length, ...size(), opts.tall);
    try {
      const saved: unknown = JSON.parse(store?.getItem(SAVED + opts.key) ?? 'null');
      if (isRect(saved)) rect = saved;
    } catch {
      // A place that cannot be read is no place: the first one stands.
    }
    const place = (): void => {
      rect = clampRect(rect, ...size());
      el.style.left = `${String(rect.x)}px`;
      el.style.top = `${String(rect.y)}px`;
      el.style.width = `${String(rect.w)}px`;
      el.style.height = `${String(rect.h)}px`;
    };
    const save = (): void => {
      try {
        store?.setItem(SAVED + opts.key, JSON.stringify(rect));
      } catch {
        // Storage full or off: the window just opens in its first place next time.
      }
    };

    const front = (): void => {
      this.#stack = [...this.#stack.filter((w) => w !== el), el];
      this.#restack();
    };
    el.addEventListener('pointerdown', front, true);
    el.addEventListener('focusin', front);

    bar.addEventListener('pointerdown', (ev) => {
      if (ev.button !== 0 || (ev.target instanceof Element && ev.target.closest('button'))) return;
      ev.preventDefault();
      const from = { px: ev.clientX, py: ev.clientY, x: rect.x, y: rect.y };
      try {
        bar.setPointerCapture(ev.pointerId);
      } catch {
        // Without a capture the moves still arrive while the pointer stays on the bar.
      }
      el.classList.add('fw-drag');
      const move = (e: PointerEvent): void => {
        rect = { ...rect, x: from.x + e.clientX - from.px, y: from.y + e.clientY - from.py };
        place();
      };
      const up = (): void => {
        bar.removeEventListener('pointermove', move);
        bar.removeEventListener('pointerup', up);
        bar.removeEventListener('pointercancel', up);
        el.classList.remove('fw-drag');
        save();
      };
      bar.addEventListener('pointermove', move);
      bar.addEventListener('pointerup', up);
      bar.addEventListener('pointercancel', up);
    });

    // A resize from the corner changes the element's size; keep it, within the viewport.
    const resized =
      typeof ResizeObserver === 'undefined'
        ? null
        : new ResizeObserver(() => {
            const w = el.offsetWidth;
            const hh = el.offsetHeight;
            if (w > 0 && hh > 0 && (w !== rect.w || hh !== rect.h)) {
              rect = { ...rect, w, h: hh };
              save();
            }
          });
    const onViewport = (): void => {
      place();
    };

    let closed = false;
    const close = (): void => {
      if (closed) return;
      closed = true;
      const hadFocus = el.contains(doc.activeElement);
      resized?.disconnect();
      view?.removeEventListener('resize', onViewport);
      el.remove();
      this.#stack = this.#stack.filter((w) => w !== el);
      this.#restack();
      opts.onClose();
      if (hadFocus && back instanceof HTMLElement && back.isConnected) back.focus({ preventScroll: true });
    };
    closeBtn.addEventListener('click', close);
    el.addEventListener('keydown', (ev) => {
      if (ev.key !== 'Escape') return;
      ev.stopPropagation();
      close();
    });

    place();
    doc.body.append(el);
    front();
    resized?.observe(el);
    view?.addEventListener('resize', onViewport);
    el.focus({ preventScroll: true });
    return { el, head, name, body, front, close };
  }
}
