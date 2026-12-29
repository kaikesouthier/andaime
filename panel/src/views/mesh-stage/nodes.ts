// What the mesh keeps by key: the bands with their names, the hubs with their links, and the workers.
// Each is built once, and then only patched.

import { KeyedList, s, setAttr, setAttrs, setText } from '../../dom.ts';
import type { BandGeom, HubNode, Label, WorkerGeom } from '../../mesh.ts';
import type { Hub, WorkerLoad } from './scene.ts';

interface HubEls {
  readonly halo: SVGCircleElement;
  readonly node: SVGCircleElement;
  readonly text: SVGTextElement;
}

interface WorkerEls {
  readonly rect: SVGRectElement;
  readonly fill: SVGRectElement;
  readonly count: SVGTextElement;
  readonly name: SVGTextElement;
}

export type BandItem = BandGeom & { readonly on: boolean; readonly wide: boolean };
export type WorkerItem = WorkerGeom & { readonly busy: boolean; readonly load: WorkerLoad | null };
export type HubItem = Hub & { readonly at: HubNode; readonly wide: boolean };

/** Positions a text element on its label. */
export function place(el: SVGTextElement, l: Label | null): void {
  if (!l) {
    setAttr(el, 'display', 'none');
    return;
  }
  setAttrs(el, {
    display: null,
    x: l.x,
    y: l.y,
    'font-size': l.size,
    'text-anchor': l.anchor === 'start' ? null : l.anchor,
  });
  setText(el, l.text);
}

export function placeSquare(rect: SVGRectElement, text: SVGTextElement, w: WorkerGeom, rx: number): void {
  setAttrs(rect, { x: w.x - w.size / 2, y: w.y - w.size / 2, width: w.size, height: w.size, rx });
  place(text, w.label);
}

/** The children of a `parent` that never change, by element. */
function parts<K extends Element, E>(): { set(k: K, e: E): K; get(k: K): E | undefined } {
  const all = new WeakMap<K, E>();
  return {
    set(k, e) {
      all.set(k, e);
      return k;
    },
    get: (k) => all.get(k),
  };
}

/** The bands behind the neurons. */
export function bandList(root: SVGGElement): KeyedList<BandItem, SVGGElement> {
  const bandRects = parts<SVGGElement, SVGRectElement>();
  return new KeyedList<BandItem, SVGGElement>(root, {
    key: (b) => b.id,
    create: (b) => {
      const rect = s('rect', { rx: 10 });
      return bandRects.set(s('g', { class: 'band', 'data-id': b.id }, rect), rect);
    },
    update: (g, b) => {
      const rect = bandRects.get(g);
      if (!rect) return;
      setAttrs(rect, { x: b.rect.x, y: b.rect.y, width: b.rect.w, height: Math.max(0, b.rect.h) });
      setAttr(g, 'class', b.on ? 'band sel' : 'band');
    },
  });
}

/** The bands' names and counts. */
export function labelList(root: SVGGElement): KeyedList<BandItem, SVGGElement> {
  const labelTexts = parts<SVGGElement, readonly [SVGTextElement, SVGTextElement, SVGRectElement]>();
  return new KeyedList<BandItem, SVGGElement>(root, {
    key: (b) => b.id,
    create: (b) => {
      const name = s('text', { class: 'm-btxt' });
      const count = s('text', { class: 'm-ctxt mono' });
      const ground = s('rect', { class: 'm-ground', rx: 6 });
      return labelTexts.set(s('g', { class: 'blab', 'data-id': b.id }, ground, name, count), [name, count, ground]);
    },
    update: (g, b) => {
      const e = labelTexts.get(g);
      if (!e) return;
      place(e[0], b.name);
      place(e[1], b.count);
      setAttr(g, 'class', b.on ? 'blab sel' : 'blab');
      // Above the agents, links pass where the words stand: these get a ground of their own.
      setAttr(e[2], 'display', b.wide ? 'none' : null);
      if (!b.wide) {
        const [n, c] = [b.name.box, b.count.box];
        const x = Math.min(n.x, c.x) - 4;
        setAttrs(e[2], { x, y: Math.min(n.y, c.y) - 2, width: Math.max(n.x + n.w, c.x + c.w) + 4 - x, height: Math.max(n.h, c.h) + 4 });
      }
    },
  });
}

/** The overseer's links to the masters. */
export function coreLinkList(root: SVGGElement, overseer: () => HubNode | null | undefined): KeyedList<HubItem, SVGLineElement> {
  return new KeyedList<HubItem, SVGLineElement>(root, {
    key: (x) => x.key,
    create: () => s('line', { class: 'cl' }),
    update: (line, x) => {
      const o = overseer();
      if (o) setAttrs(line, { x1: o.x, y1: o.y, x2: x.at.x, y2: x.at.y });
    },
  });
}

/** Who the agents hang on. `apart`: each is the overseer of its band. */
export function hubList(root: SVGGElement, apart: boolean): KeyedList<HubItem, SVGGElement> {
  const hubEls = parts<SVGGElement, HubEls>();
  return new KeyedList<HubItem, SVGGElement>(root, {
    key: (x) => x.key,
    create: (x) => {
      const halo = s('circle', { class: 'ovh' });
      const node = s('circle', { class: apart ? 'ov' : 'mn' });
      const text = s('text', { class: 'm-mtxt' });
      return hubEls.set(s('g', apart ? { 'data-id': x.key } : null, apart ? halo : null, node, text), { halo, node, text });
    },
    update: (g, x) => {
      const e = hubEls.get(g);
      if (!e) return;
      const { at } = x;
      setAttrs(g, { class: x.cls ? `hub ${x.cls}` : 'hub', 'data-agent': x.agent });
      setAttrs(e.node, { cx: at.x, cy: at.y, r: at.r });
      setAttrs(e.halo, { cx: at.x, cy: at.y, r: at.r + (x.wide ? 6 : 3) });
      place(e.text, at.label);
    },
  });
}

/** The workers, each filled up as far as it is busy. */
export function workerList(root: SVGGElement): KeyedList<WorkerItem, SVGGElement> {
  const workerEls = parts<SVGGElement, WorkerEls>();
  return new KeyedList<WorkerItem, SVGGElement>(root, {
    key: (w) => w.name,
    create: (w) => {
      const rect = s('rect');
      const fill = s('rect', { class: 'wk-fill' });
      const count = s('text', { class: 'wk-n mono', 'text-anchor': 'middle' });
      const name = s('text', { class: 'm-wtxt mono' });
      return workerEls.set(s('g', { class: 'wk', 'data-worker': w.name }, rect, fill, count, name), { rect, fill, count, name });
    },
    update: (g, w) => {
      const e = workerEls.get(g);
      if (!e) return;
      placeSquare(e.rect, e.name, w, Math.min(12, w.size / 3.5));
      const { load } = w;
      const off = load?.state === 'offline';
      setAttr(g, 'class', `wk${w.busy || (load?.running ?? 0) > 0 ? ' wk-busy' : ''}${off ? ' wk-off' : load?.state === 'draining' ? ' wk-drain' : ''}`);
      // It fills from the bottom, inside its frame.
      const room = Math.max(0, w.size - 6);
      const full = load?.slots ? Math.min(1, load.running / load.slots) : 0;
      setAttr(e.fill, 'display', full > 0 && !off ? null : 'none');
      setAttrs(e.fill, { x: w.x - room / 2, y: w.y + room / 2 - room * full, width: room, height: room * full, rx: Math.min(8, w.size / 5) });
      setAttr(e.count, 'display', load && w.size >= 20 ? null : 'none');
      setAttrs(e.count, { x: w.x, y: w.y + w.size * 0.12, 'font-size': Math.min(13, w.size * 0.42) });
      setText(e.count, off ? '–' : String(load?.running ?? ''));
    },
  });
}
