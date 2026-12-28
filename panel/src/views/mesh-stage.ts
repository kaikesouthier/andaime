// The drawing of a mesh, "Cortex": agents as neurons in bands, what they hang on at the left, the
// workers at the right. One project's mesh (`mesh-view.ts`) and that of all projects (`all-mesh.ts`)
// both draw on it: they say what to draw, and how it is laid out. Neurons blink by state in CSS
// (thinking breathes with a ring, a tool flickers, a pause breathes slowly, queued is still), and
// every hand-off fires a spike: a short dash travelling its link, from a fixed pool of lines whose
// animation restarts by swapping between two identical animations.
//
// The SVG is built once. A live update only patches what changed: a neuron's state is one class on
// its group and its two links, a move is one transform, and nothing is ever rebuilt. The drawing is
// laid out for the width it has (`mesh.ts`), again only when that width, the bands or the workers
// change. Under `prefers-reduced-motion` no spike is drawn; CSS shows the states as plain colors.
// Scrolled out of view the mesh stands still too: an animated SVG costs the page style, layout and
// paint every frame, seen or not. Clicking a neuron (or near one: they are small) or what it hangs
// on opens that agent's window, and clicking a worker the worker's. A pop (`pulse`) bursts a ring
// from its agent: green when it finished or its task merged, red when it was stopped, paused or
// failed; under reduced motion the ring only flashes. Where the caller can `tell` who a dot is, it
// says so under the pointer, for the keyboard and after a tap (`mesh-tip.ts`).

import { KeyedList, h, s, setAttr, setAttrs, setText } from '../dom.ts';
import { CROWD_ABOVE } from '../mesh.ts';
import type { BandGeom, Drawing, HubNode, Label, Point, WorkerGeom } from '../mesh.ts';
import { deriveSpikes, newHandoffs } from '../mesh-model.ts';
import type { Frame, NState, Neuron, Spike } from '../mesh-model.ts';
import type { PopTone } from '../pops.ts';
import type { HandoffKind } from '../types.ts';
import { createMeshTip } from './mesh-tip.ts';
import type { Spot, Told } from './mesh-tip.ts';

/** Spikes in flight at most; a busier moment reuses the oldest. */
export const SPIKE_POOL = 64;
/** A push's hand-offs are spread over this long, so they do not all fire at once. */
const SPREAD_MS = 450;
/** The width laid out before the first measure (and in tests, where nothing has a size). */
const DEFAULT_WIDTH = 720;
/** How long a pop's burst lasts (app.css: m-pop), and its flash under reduced motion. */
export const POP_MS = 1300;
export const FLASH_MS = 700;

const KIND_CLASS: Readonly<Record<HandoffKind, string>> = {
  dispatch: 'mk-d',
  tool: 'mk-t',
  result: 'mk-r',
  finish: 'mk-f',
  escalate: 'mk-e',
  review: 'mk-v',
};

/** Who stands at one of the layout's `masters`. */
export interface Hub {
  readonly key: string;
  /** The agent a click opens; null while there is none. */
  readonly agent: string | null;
  /** How it is drawn beside its kind: "n-t". */
  readonly cls?: string;
}

/** What runs on a worker now. */
export interface WorkerLoad {
  readonly running: number;
  /** How many commands it takes at once; null when not known. */
  readonly slots: number | null;
  readonly state: string;
}

export interface Scene {
  readonly frame: Frame;
  /** In the order of the layout's `masters`. */
  readonly hubs: readonly Hub[];
  /** Lays the scene out for a width, filling a height where one is given. */
  readonly layout: (width: number, fillH?: number) => Drawing;
  /** Changes with what `layout` lays out: the drawing is laid out again only then. */
  readonly key: string;
  readonly selected: string | null;
  /** Hand-offs the frame does not tell: a review. */
  readonly more?: readonly Spike[];
  /** Over how long the frame's hand-offs are spread, when not the usual. */
  readonly spread?: number;
  /** How busy each worker is: its node fills up and says how many commands run on it. */
  readonly load?: ReadonlyMap<string, WorkerLoad>;
}

export interface StageOptions {
  /** Each band has an overseer of its own, and the others step back while one is pointed at. */
  readonly apart: boolean;
  readonly onBand: (id: string) => void;
  readonly onAgent?: (id: string) => void;
  readonly onWorker?: (id: string) => void;
  /** Who a dot or a worker is. */
  readonly tell?: (spot: Spot) => Told | null;
  /** `(prefers-reduced-motion: reduce)`; looked up when left out. */
  readonly motion?: MediaQueryList | null;
}

/** What bursts: an agent, and how. */
export interface Burst {
  readonly agent: string | null;
  readonly tone: PopTone;
}

export interface MeshStage {
  readonly el: HTMLElement;
  readonly svg: SVGSVGElement;
  /** Draws `scene`, and fires what changed since the last one; false when nobody saw it change. */
  draw(scene: Scene): boolean;
  /** Forgets the last scene: the next one fires nothing. */
  reset(): void;
  pulse(pops: readonly Burst[]): void;
  /** Makes all bands but this one step back; null: none. */
  focus(id: string | null): void;
  /** Whether nothing may move, or nobody sees it move. */
  still(): boolean;
  destroy(): void;
}

interface AgentEls {
  readonly band: string;
  readonly g: SVGGElement;
  readonly halo: SVGCircleElement;
  readonly dot: SVGCircleElement;
  /** Its hub to the agent. */
  readonly ml: SVGLineElement;
  /** Agent to worker, shown while on a tool. */
  readonly wl: SVGLineElement;
  state: NState | '';
  r: number;
  x: number;
  y: number;
  mx: number;
  my: number;
  wx: number;
  wy: number;
}

/** Where a band's neurons and their links are: groups of its own where bands stand apart. */
interface Layers {
  readonly neurons: SVGGElement;
  readonly ml: SVGGElement;
  readonly wl: SVGGElement;
}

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

type BandItem = BandGeom & { readonly on: boolean; readonly wide: boolean };
type WorkerItem = WorkerGeom & { readonly busy: boolean; readonly load: WorkerLoad | null };
type HubItem = Hub & { readonly at: HubNode; readonly wide: boolean };

function hash(text: string): number {
  let v = 2166136261;
  for (let i = 0; i < text.length; i++) v = Math.imul(v ^ text.charCodeAt(i), 16777619);
  return v >>> 0;
}

/** Positions a text element on its label. */
function place(el: SVGTextElement, l: Label | null): void {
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

function placeSquare(rect: SVGRectElement, text: SVGTextElement, w: WorkerGeom, rx: number): void {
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

export function reducedMotion(): MediaQueryList | null {
  return typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    ? window.matchMedia('(prefers-reduced-motion: reduce)')
    : null;
}

export function createMeshStage(opts: StageOptions): MeshStage {
  const motion = opts.motion === undefined ? reducedMotion() : opts.motion;
  const calm = (): boolean => motion?.matches === true;

  // ---- The SVG, in drawing order ----
  const bandsG = s('g', { class: 'm-bands' });
  const coreG = s('g', { class: 'm-cl' });
  const mlG = s('g', { class: 'm-ml' });
  const wlG = s('g', { class: 'm-wl' });
  const spikes = Array.from({ length: SPIKE_POOL }, () => s('line', { class: 'm-sp', pathLength: 100 }));
  const flips = spikes.map(() => false);
  const workersG = s('g', { class: 'm-workers' });
  const gateRect = s('rect', { class: 'm-gate' });
  const gateText = s('text', { class: 'm-wtxt mono' });
  const gateG = s('g', null, gateRect, gateText);
  const neuronsG = s('g', { class: 'm-neurons' });
  const labelsG = s('g', { class: 'm-labels' });
  const hubsG = s('g', { class: 'm-hubs' });
  const oHalo = s('circle', { class: 'ovh', 'data-agent': 'overseer' });
  const oNode = s('circle', { class: 'ov', 'data-agent': 'overseer' });
  const oText = s('text', { class: 'm-otxt', 'data-agent': 'overseer' });
  const overseerG = s('g', null, oHalo, oNode, oText);
  const captions = [0, 1, 2].map(() => s('text', { class: 'm-cap' }));
  const svg = s(
    'svg',
    { class: 'mesh-svg', role: 'img', 'aria-label': 'The mesh: loading' },
    bandsG,
    coreG,
    mlG,
    wlG,
    s('g', { class: 'm-spikes' }, spikes),
    workersG,
    gateG,
    neuronsG,
    labelsG,
    s('g', { class: 'm-core' }, hubsG, overseerG),
    s('g', null, captions),
  );
  const box = h('div', { class: 'mesh-box' }, svg);

  // ---- Keyed parts ----
  const bandRects = parts<SVGGElement, SVGRectElement>();
  const bands = new KeyedList<BandItem, SVGGElement>(bandsG, {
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
  const labelTexts = parts<SVGGElement, readonly [SVGTextElement, SVGTextElement, SVGRectElement]>();
  const labels = new KeyedList<BandItem, SVGGElement>(labelsG, {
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
  const coreLinks = new KeyedList<HubItem, SVGLineElement>(coreG, {
    key: (x) => x.key,
    create: () => s('line', { class: 'cl' }),
    update: (line, x) => {
      const o = layout?.overseer;
      if (o) setAttrs(line, { x1: o.x, y1: o.y, x2: x.at.x, y2: x.at.y });
    },
  });
  const hubEls = parts<SVGGElement, HubEls>();
  const hubs = new KeyedList<HubItem, SVGGElement>(hubsG, {
    key: (x) => x.key,
    create: (x) => {
      const halo = s('circle', { class: 'ovh' });
      const node = s('circle', { class: opts.apart ? 'ov' : 'mn' });
      const text = s('text', { class: 'm-mtxt' });
      return hubEls.set(s('g', opts.apart ? { 'data-id': x.key } : null, opts.apart ? halo : null, node, text), { halo, node, text });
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
  const workerEls = parts<SVGGElement, WorkerEls>();
  const workers = new KeyedList<WorkerItem, SVGGElement>(workersG, {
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

  // ---- State ----
  let scene: Scene | null = null;
  let width = DEFAULT_WIDTH;
  /** The box's height: more than the mesh needs when the grid stretches the card. */
  let boxH = 0;
  let layout: Drawing | null = null;
  let layoutKey = '';
  const agents = new Map<string, AgentEls>();
  const layers = new Map<string, Layers>();
  /** The last frame's neurons, to derive hand-offs from. */
  let before = new Map<string, Neuron>();
  /** The newest controller hand-off shown; -1 until the first frame that has them. */
  let seen = -1;
  let cursor = 0;
  let focused: string | null = null;
  /** The mesh is scrolled out of view. */
  let offscreen = false;
  /** The tab was hidden, or its window under another, at some time since the last frame. */
  let unseen = false;

  // ---- Pointing and clicking ----
  /** The neuron nearest a click, within a few radii: a neuron is only a few pixels wide. */
  const nearAgent = (ev: MouseEvent, least = 9): string | null => {
    const m = typeof svg.getScreenCTM === 'function' ? svg.getScreenCTM() : null;
    if (!m || !layout) return null;
    const p = new DOMPoint(ev.clientX, ev.clientY).matrixTransform(m.inverse());
    let best: string | null = null;
    let reach = Math.max(least, layout.r * 2.4) ** 2;
    for (const [id, e] of agents) {
      const d = (e.x - p.x) ** 2 + (e.y - p.y) ** 2;
      if (d < reach) {
        reach = d;
        best = id;
      }
    }
    return best;
  };
  const under = (ev: Event, name: string): string | null =>
    (ev.target instanceof Element ? ev.target.closest(`[${name}]`)?.getAttribute(name) : null) ?? null;
  const spotOf = (kind: Spot['kind'], id: string): Spot | null => {
    if (kind === 'worker') {
      const w = layout?.workers.find((x) => x.name === id);
      return w ? { kind, id, x: w.x, y: w.y, r: w.size / 2 } : null;
    }
    const e = agents.get(id);
    if (e) return { kind, id, x: e.x, y: e.y, r: e.r };
    const hub = layout?.masters[scene?.hubs.findIndex((x) => x.agent === id) ?? -1];
    return hub ? { kind, id, x: hub.x, y: hub.y, r: hub.r } : null;
  };
  /** Each overseer with its agents after it, then the workers. */
  const allSpots = (): Spot[] => {
    const own = new Map<string, string[]>();
    for (const [id, e] of agents) own.set(e.band, [...(own.get(e.band) ?? []), id]);
    const ids = (layout?.bands ?? []).flatMap((b) => {
      const hub = scene?.hubs[b.master]?.agent;
      return [...(hub ? [hub] : []), ...(own.get(b.id) ?? [])];
    });
    return [...ids.flatMap((id) => spotOf('agent', id) ?? []), ...(layout?.workers ?? []).flatMap((w) => spotOf('worker', w.name) ?? [])];
  };
  const spotAt = (ev: MouseEvent, least?: number): Spot | null => {
    const agent = under(ev, 'data-agent');
    if (agent) return spotOf('agent', agent);
    const worker = under(ev, 'data-worker');
    if (worker) return spotOf('worker', worker);
    const near = nearAgent(ev, least);
    return near === null ? null : spotOf('agent', near);
  };
  const { tell } = opts;
  const tip = tell
    ? createMeshTip({
        box,
        label: 'The mesh. The arrow keys go from agent to agent, Enter opens one.',
        spots: allSpots,
        find: spotOf,
        tell,
        open: ({ kind, id }) => {
          if (kind === 'worker') opts.onWorker?.(id);
          else opts.onAgent?.(id);
        },
        place: (p) => {
          const l = layout;
          const scale = l && boxH > 0 ? Math.min(width / l.width, boxH / l.height) : 1;
          return { x: (width - (l?.width ?? 0) * scale) / 2 + p.x * scale, y: Math.max(0, boxH - (l?.height ?? 0) * scale) / 2 + p.y * scale, width };
        },
      })
    : null;
  if (tip) {
    svg.append(tip.ring);
    svg.addEventListener('pointermove', (ev) => {
      if (ev.pointerType !== 'touch') tip.hover(spotAt(ev));
    });
    svg.addEventListener('pointerleave', () => {
      tip.hover(null);
    });
  }
  svg.addEventListener('click', (ev) => {
    // A finger cannot point first: its first tap says who it is, the second opens it.
    if (tip && 'pointerType' in ev && ev.pointerType === 'touch' && tip.tap(spotAt(ev, 18))) return;
    const agent = under(ev, 'data-agent') ?? (opts.onAgent ? nearAgent(ev) : null);
    if (agent && opts.onAgent) {
      opts.onAgent(agent);
      return;
    }
    const worker = under(ev, 'data-worker');
    if (worker && opts.onWorker) {
      opts.onWorker(worker);
      return;
    }
    const id = under(ev, 'data-id');
    if (id) opts.onBand(id);
  });

  const focus = (id: string | null): void => {
    if (id === focused) return;
    focused = id;
    showFocus();
  };
  function showFocus(): void {
    setAttr(svg, 'data-focus', focused === null ? null : 'on');
    for (const el of svg.querySelectorAll('[data-id]')) {
      setAttr(el, 'data-back', back(el.getAttribute('data-id') ?? ''));
    }
  }
  if (opts.apart) {
    svg.addEventListener('pointerover', (ev) => {
      if (ev.pointerType !== 'touch') focus(under(ev, 'data-id'));
    });
    svg.addEventListener('pointerleave', () => {
      focus(null);
    });
  }

  const onVisibility = (): void => {
    if (document.hidden) unseen = true;
  };
  document.addEventListener('visibilitychange', onVisibility);

  // ---- Drawing ----
  function layersOf(band: string): Layers {
    if (!opts.apart) return { neurons: neuronsG, ml: mlG, wl: wlG };
    let l = layers.get(band);
    if (!l) {
      const group = (): SVGGElement => s('g', { 'data-id': band });
      l = { neurons: group(), ml: group(), wl: group() };
      neuronsG.append(l.neurons);
      mlG.append(l.ml);
      wlG.append(l.wl);
      layers.set(band, l);
    }
    return l;
  }

  const agentEls = (id: string, band: string): AgentEls => {
    let e = agents.get(id);
    if (e) return e;
    const halo = s('circle', { class: 'ha' });
    const dot = s('circle', { class: 'nu' });
    const g = s('g', { class: 'nr', 'data-agent': id }, halo, dot);
    // Neighbours blink out of step: each neuron starts its cycle at its own point.
    const delay = `-${(hash(id) % 1500) / 1000}s`;
    halo.style.animationDelay = delay;
    dot.style.animationDelay = delay;
    e = { band, g, halo, dot, ml: s('line', { class: 'ml' }), wl: s('line', { class: 'wl' }), state: '', r: -1, x: NaN, y: NaN, mx: NaN, my: NaN, wx: NaN, wy: NaN };
    const at = layersOf(band);
    at.neurons.append(g);
    at.ml.append(e.ml);
    at.wl.append(e.wl);
    agents.set(id, e);
    return e;
  };

  function applyLayout(l: Drawing, { hubs: who, selected }: Scene): void {
    const crowd = l.bands.reduce((sum, b) => sum + b.slots.length, 0) > CROWD_ABOVE;
    setAttrs(svg, { viewBox: `0 0 ${l.width} ${l.height}`, class: `mesh-svg${l.dense ? ' dense' : ''}${crowd ? ' crowd' : ''}${l.wide ? '' : ' narrow'}` });
    const marked = l.bands.map((b) => ({ ...b, on: b.id === selected, wide: l.wide || !opts.apart }));
    bands.update(marked);
    labels.update(marked);
    coreLinks.update(l.overseer ? hubItems(l, who) : []);
    const o = l.overseer;
    setAttr(overseerG, 'display', o ? null : 'none');
    if (o) {
      setAttrs(oNode, { cx: o.x, cy: o.y, r: o.r });
      setAttrs(oHalo, { cx: o.x, cy: o.y, r: o.r + (l.wide ? 9 : 5) });
      place(oText, o.label);
      setAttr(oText, 'class', l.overseerInside ? 'm-otxt in' : 'm-otxt');
    }
    setAttr(gateG, 'display', l.gate ? null : 'none');
    if (l.gate) placeSquare(gateRect, gateText, l.gate, 12);
    captions.forEach((c, i) => {
      place(c, l.captions[i] ?? null);
    });
  }

  function hubItems(l: Drawing, who: readonly Hub[]): HubItem[] {
    return who.flatMap((hub, i) => {
      const at = l.masters[i];
      return at ? [{ ...hub, at, wide: l.wide }] : [];
    });
  }

  function draw(next: Scene): boolean {
    scene = next;
    const { frame } = next;

    // Lay out again when the size, the bands or the workers change.
    const key = `${width}x${boxH}|${next.key}|${frame.workers.join(',')}|${next.selected ?? ''}`;
    const fresh = key !== layoutKey || !layout;
    if (key !== layoutKey || !layout) {
      // The height the mesh needs is the box's least; a taller box gets a mesh that fills it.
      const base = next.layout(width);
      box.style.setProperty('--mesh-h', `${String(base.height)}px`);
      layout = boxH > base.height + 1 ? next.layout(width, boxH) : base;
      layoutKey = key;
      applyLayout(layout, next);
    }
    const l = layout;
    hubs.update(hubItems(l, next.hubs));

    // Workers: busy while one of their agents is on a tool.
    const busy = new Set<string>();
    for (const n of frame.neurons) if (n.state === 'w' && n.worker !== null) busy.add(n.worker);
    workers.update(l.workers.map((w) => ({ ...w, busy: busy.has(w.name), load: next.load?.get(w.name) ?? null })));
    const workerAt = new Map<string, Point>(l.workers.map((w) => [w.name, w]));

    // Neurons: one class for the state, one transform for the place, endpoints for the links.
    const bandAt = new Map(l.bands.map((b) => [b.id, b]));
    const index = new Map<string, number>();
    const drawn = new Set<string>();
    const r = l.r;
    const haloR = Math.round(r * (l.dense ? 1.7 : 1.9) * 10) / 10;
    for (const n of frame.neurons) {
      const band = bandAt.get(n.cluster);
      const k = index.get(n.cluster) ?? 0;
      index.set(n.cluster, k + 1);
      const slot = band?.slots[k];
      if (!band || !slot) continue;
      drawn.add(n.id);
      const e = agentEls(n.id, n.cluster);
      if (e.x !== slot.x || e.y !== slot.y) {
        e.x = slot.x;
        e.y = slot.y;
        e.g.setAttribute('transform', `translate(${slot.x} ${slot.y})`);
        setAttrs(e.ml, { x2: slot.x, y2: slot.y });
        setAttrs(e.wl, { x1: slot.x, y1: slot.y });
      }
      if (e.r !== r) {
        e.r = r;
        e.dot.setAttribute('r', String(r));
        e.halo.setAttribute('r', String(haloR));
      }
      const m = l.masters[band.master] ?? l.masters[2];
      if (m && (e.mx !== m.x || e.my !== m.y)) {
        e.mx = m.x;
        e.my = m.y;
        setAttrs(e.ml, { x1: m.x, y1: m.y });
      }
      const w: Point = (n.worker !== null ? workerAt.get(n.worker) : undefined) ?? l.workers[0] ?? l.gate ?? slot;
      if (e.wx !== w.x || e.wy !== w.y) {
        e.wx = w.x;
        e.wy = w.y;
        setAttrs(e.wl, { x2: w.x, y2: w.y });
      }
      if (e.state !== n.state) {
        e.state = n.state;
        e.g.setAttribute('class', `nr n-${n.state}`);
        e.ml.setAttribute('class', `ml n-${n.state}`);
        e.wl.setAttribute('class', `wl n-${n.state}`);
      }
    }
    for (const [id, e] of agents) {
      if (drawn.has(id)) continue;
      e.g.remove();
      e.ml.remove();
      e.wl.remove();
      agents.delete(id);
    }
    for (const [id, own] of layers) {
      if (bandAt.has(id)) continue;
      own.neurons.remove();
      own.ml.remove();
      own.wl.remove();
      layers.delete(id);
    }
    if (fresh && focused !== null) showFocus();
    tip?.refresh();

    // What nobody saw is not played late, in one burst, when the tab shows again.
    const late = unseen;
    unseen = document.hidden;
    const spikesNow = spikesOf(next);
    const live = !late && !unseen;
    if (live) fire(spikesNow, next.spread ?? SPREAD_MS);
    before = new Map(frame.neurons.map((n) => [n.id, n]));
    return live;
  }

  /** The hand-offs since the last frame: the controller's, or derived from state changes. */
  function spikesOf({ frame, more = [] }: Scene): Spike[] {
    if (frame.handoffs !== null) {
      if (seen < 0) {
        seen = frame.handoffs.reduce((m, x) => Math.max(m, x.seq), 0);
        return [];
      }
      const r = newHandoffs(frame.handoffs, seen);
      seen = r.seen;
      return r.spikes;
    }
    return [...(before.size > 0 ? deriveSpikes(before, frame.neurons) : []), ...more];
  }

  const back = (band: string): 'on' | null => (focused === null || band === focused ? null : 'on');

  /** Where a hand-off travels: from, to. Where bands stand apart, all goes through their overseers. */
  function ends(sp: Spike, l: Drawing): readonly [Point, Point] | null {
    if (sp.kind === 'review') {
      const m = l.masters[sp.master ?? 0];
      return m && l.overseer ? [l.overseer, m] : null;
    }
    const e = sp.agent === null ? undefined : agents.get(sp.agent);
    if (!e || Number.isNaN(e.x)) return null;
    const a: Point = { x: e.x, y: e.y };
    const hub: Point = { x: e.mx, y: e.my };
    const w: Point = (sp.worker !== null ? l.workers.find((x) => x.name === sp.worker) : undefined) ?? { x: e.wx, y: e.wy };
    switch (sp.kind) {
      case 'dispatch':
        return [hub, a];
      case 'tool':
        return [a, w];
      case 'result':
        return [w, a];
      case 'finish':
        return [a, l.gate ?? hub];
      case 'escalate':
        return [a, l.overseer ?? hub];
    }
  }

  function fire(list: readonly Spike[], spread: number): void {
    const l = layout;
    if (list.length === 0 || calm() || offscreen || !l) return;
    const batch = list.length > SPIKE_POOL ? list.slice(list.length - SPIKE_POOL) : list;
    batch.forEach((sp, i) => {
      const at = ends(sp, l);
      const line = spikes[cursor];
      if (!at || !line) return;
      const flip = !(flips[cursor] ?? false);
      flips[cursor] = flip;
      cursor = (cursor + 1) % SPIKE_POOL;
      const [a, b] = at;
      line.setAttribute('x1', String(a.x));
      line.setAttribute('y1', String(a.y));
      line.setAttribute('x2', String(b.x));
      line.setAttribute('y2', String(b.y));
      line.style.animationDelay = `${Math.round((i * spread) / batch.length)}ms`;
      const band = opts.apart ? agents.get(sp.agent ?? '')?.band : undefined;
      if (band !== undefined) setAttrs(line, { 'data-id': band, 'data-back': back(band) });
      line.setAttribute('class', `m-sp ${KIND_CLASS[sp.kind]} ${flip ? 'm-sa' : 'm-sb'}`);
    });
  }

  // ---- Size ----
  const observer =
    typeof ResizeObserver === 'undefined'
      ? null
      : new ResizeObserver((entries) => {
          const rect = entries[0]?.contentRect;
          const w = Math.round(rect?.width ?? 0);
          const hgt = Math.round(rect?.height ?? 0);
          if (w <= 0 || (w === width && hgt === boxH)) return;
          width = w;
          boxH = hgt;
          if (scene) draw({ ...scene, more: [] });
        });
  observer?.observe(box);
  // Off screen, its animations pause (`.m-off`) and no spike fires.
  const visibility =
    typeof IntersectionObserver === 'undefined'
      ? null
      : new IntersectionObserver((entries) => {
          const last = entries.at(-1);
          if (!last) return;
          offscreen = !last.isIntersecting;
          box.classList.toggle('m-off', offscreen);
        });
  visibility?.observe(box);

  return {
    el: box,
    svg,
    draw,
    reset() {
      before = new Map();
      seen = -1;
    },
    pulse(pops) {
      const burst = new Set<string>();
      for (const p of pops) {
        if (p.agent === null || burst.has(p.agent)) continue;
        burst.add(p.agent);
        const e = agents.get(p.agent);
        if (!e || Number.isNaN(e.x)) continue;
        e.g.querySelector('.m-pop')?.remove();
        const r = Math.max(3, e.r * 1.5);
        const rings = s('g', { class: `m-pop m-pop-${p.tone}${calm() ? ' still' : ''}` }, s('circle', { r }), s('circle', { r }));
        e.g.append(rings);
        setTimeout(
          () => {
            rings.remove();
          },
          calm() ? FLASH_MS : POP_MS,
        );
      }
    },
    focus,
    still: () => calm() || offscreen,
    destroy() {
      observer?.disconnect();
      visibility?.disconnect();
      document.removeEventListener('visibilitychange', onVisibility);
    },
  };
}
