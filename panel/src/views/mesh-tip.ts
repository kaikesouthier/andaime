// Who a dot of the mesh is: its name, state and task, in a small card beside it. It shows under the
// pointer, for the dot the keyboard is on (the mesh is one stop: arrows go from dot to dot, Enter
// opens it), and after a tap, where a second one opens it. A screen reader hears the dot the
// keyboard comes to.

import { h, s, setAttr, setAttrs, setHidden, setText } from '../dom.ts';
import type { Point } from '../mesh.ts';

/** A place in the drawing that says who it is: an agent, an overseer or a worker. */
export interface Spot extends Point {
  readonly kind: 'agent' | 'worker';
  readonly id: string;
  readonly r: number;
}

export interface Told {
  readonly name: string;
  /** Whose it is; may be empty. */
  readonly of: string;
  /** The class of its state's dot: "lg-t". */
  readonly tone: string;
  readonly state: string;
  /** What it works on; may be empty. */
  readonly text: string;
}

export interface MeshTipOptions {
  /** The box around the drawing: the card stands in it, and the keyboard stops at it. */
  readonly box: HTMLElement;
  /** What the keyboard finds here. */
  readonly label: string;
  /** Every spot, in reading order. */
  readonly spots: () => readonly Spot[];
  /** The spot as it is now; null once it is gone. */
  readonly find: (kind: Spot['kind'], id: string) => Spot | null;
  readonly tell: (spot: Spot) => Told | null;
  readonly open: (spot: Spot) => void;
  /** A point of the drawing in the box, and the box's width. */
  readonly place: (p: Point) => Point & { readonly width: number };
}

export interface MeshTip {
  /** The ring around the dot the keyboard is on; it belongs into the drawing. */
  readonly ring: SVGCircleElement;
  /** The pointer is over `spot`, or over none. */
  hover(spot: Spot | null): void;
  /** A finger touched `spot`: true when that only shows it, false when it is to be opened. */
  tap(spot: Spot | null): boolean;
  /** The drawing changed. */
  refresh(): void;
}

/** From the dot to its card. */
const AWAY = 8;

/** The dot above or below `from`: near, and as straight as there is one. */
export function beside(from: Spot, down: boolean, spots: readonly Spot[]): Spot | null {
  let best: Spot | null = null;
  let least = Infinity;
  for (const p of spots) {
    const along = down ? p.y - from.y : from.y - p.y;
    if (along <= 1) continue;
    const cost = along + 1.5 * Math.abs(p.x - from.x);
    if (cost < least) {
      least = cost;
      best = p;
    }
  }
  return best;
}

export function createMeshTip(opts: MeshTipOptions): MeshTip {
  const { box } = opts;
  const name = h('strong');
  const of = h('span', { class: 'm-tip-of' });
  const dot = h('span', { class: 'dot8' });
  const state = h('span');
  const text = h('span', { class: 'm-tip-t' });
  const go = h('button', { class: 'btn', type: 'button', hidden: true }, 'Open');
  const card = h('div', { class: 'm-tip', hidden: true, 'aria-hidden': 'true' }, h('span', { class: 'm-tip-h' }, name, of), h('span', { class: 'm-tip-s' }, dot, state), text, go);
  const heard = h('p', { class: 'sr-only', 'aria-live': 'polite' });
  const ring = s('circle', { class: 'm-ring', display: 'none' });
  box.append(card, heard);
  setAttrs(box, { tabindex: 0, role: 'application', 'aria-label': opts.label });

  let at: Spot | null = null;
  let by: 'pointer' | 'key' | 'touch' = 'pointer';
  /** Where the keyboard was last: it comes back there. */
  let last: Spot | null = null;

  const same = (a: Spot, b: Spot | null): boolean => a.kind === b?.kind && a.id === b.id;

  const hide = (): void => {
    at = null;
    setHidden(card, true);
    setAttr(ring, 'display', 'none');
  };

  function show(spot: Spot, how: typeof by): void {
    const told = opts.tell(spot);
    if (!told) {
      hide();
      return;
    }
    at = spot;
    by = how;
    setText(name, told.name);
    setText(of, told.of);
    setAttr(dot, 'class', `dot8 ${told.tone}`);
    setText(state, told.state);
    setText(text, told.text);
    setHidden(text, told.text === '');
    setHidden(go, how !== 'touch');
    setAttr(card, 'aria-hidden', how === 'touch' ? null : 'true');
    card.classList.toggle('is-touch', how === 'touch');
    setHidden(card, false);
    const key = how === 'key';
    setAttr(ring, 'display', key ? null : 'none');
    if (key) setAttrs(ring, { cx: spot.x, cy: spot.y, r: spot.r + 5 });

    const p = opts.place(spot);
    const top = opts.place({ x: spot.x, y: spot.y - spot.r }).y - AWAY - card.offsetHeight;
    const left = Math.min(Math.max(0, p.x - card.offsetWidth / 2), Math.max(0, p.width - card.offsetWidth));
    card.style.left = `${String(Math.round(left))}px`;
    card.style.top = `${String(Math.round(top >= 0 ? top : opts.place({ x: spot.x, y: spot.y + spot.r }).y + AWAY))}px`;
  }

  const goTo = (spot: Spot): void => {
    last = spot;
    show(spot, 'key');
    const told = opts.tell(spot);
    if (told) setText(heard, [told.name, told.of, told.state, told.text].filter((t) => t !== '').join(', '));
  };

  const step = (key: string): Spot | null => {
    const all = opts.spots();
    const from = last && opts.find(last.kind, last.id);
    const i = from ? all.findIndex((x) => same(x, from)) : -1;
    if (!from || i < 0 || key === 'Home') return all[0] ?? null;
    switch (key) {
      case 'End':
        return all.at(-1) ?? null;
      case 'ArrowRight':
        return all[i + 1] ?? null;
      case 'ArrowLeft':
        return all[i - 1] ?? null;
      default:
        return beside(from, key === 'ArrowDown', all);
    }
  };

  box.addEventListener('keydown', (ev) => {
    if (ev.target !== box || ev.ctrlKey || ev.metaKey || ev.altKey) return;
    if (ev.key === 'Escape' && at) {
      ev.stopPropagation();
      hide();
    } else if ((ev.key === 'Enter' || ev.key === ' ') && at && by === 'key') {
      ev.preventDefault();
      opts.open(at);
    } else if (/^(Arrow(Up|Down|Left|Right)|Home|End)$/.test(ev.key)) {
      ev.preventDefault();
      const next = step(ev.key);
      if (next) goTo(next);
    }
  });
  box.addEventListener('focus', () => {
    // A click focuses the box too: then nobody asked for the keyboard's place.
    if (!box.matches(':focus-visible')) return;
    const next = (last && opts.find(last.kind, last.id)) ?? opts.spots()[0];
    if (next) goTo(next);
  });
  box.addEventListener('blur', () => {
    if (by === 'key') hide();
  });
  go.addEventListener('click', () => {
    if (at) opts.open(at);
    hide();
  });

  return {
    ring,
    hover(spot) {
      if (spot) {
        if (!same(spot, at) || by !== 'pointer') show(spot, 'pointer');
      } else if (at && by === 'pointer') hide();
    },
    tap(spot) {
      if (!spot) {
        const was = at !== null;
        hide();
        return was;
      }
      if (same(spot, at)) {
        hide();
        return false;
      }
      show(spot, 'touch');
      return true;
    },
    refresh() {
      if (!at) return;
      const now = opts.find(at.kind, at.id);
      if (now) show(now, by);
      else hide();
    },
  };
}
