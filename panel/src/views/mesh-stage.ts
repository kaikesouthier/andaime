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

import { h, s, setAttr, setAttrs } from '../dom.ts';
import { CROWD_ABOVE } from '../mesh.ts';
import type { Drawing, Point } from '../mesh.ts';
import { deriveSpikes, newHandoffs } from '../mesh-model.ts';
import type { Neuron, Spike } from '../mesh-model.ts';
import { createMeshTip } from './mesh-tip.ts';
import type { Spot } from './mesh-tip.ts';
import { newNeuron } from './mesh-stage/neurons.ts';
import type { AgentEls, Layers } from './mesh-stage/neurons.ts';
import { bandList, coreLinkList, hubList, labelList, place, placeSquare, workerList } from './mesh-stage/nodes.ts';
import type { HubItem } from './mesh-stage/nodes.ts';
import type { Hub, MeshStage, Scene, StageOptions } from './mesh-stage/scene.ts';
import { KIND_CLASS, SPIKE_POOL, SPREAD_MS, ends } from './mesh-stage/spikes.ts';

export type { Burst, Hub, MeshStage, Scene, StageOptions, WorkerLoad } from './mesh-stage/scene.ts';
export { SPIKE_POOL } from './mesh-stage/spikes.ts';

/** The width laid out before the first measure (and in tests, where nothing has a size). */
const DEFAULT_WIDTH = 720;
/** How long a pop's burst lasts (app.css: m-pop), and its flash under reduced motion. */
export const POP_MS = 1300;
export const FLASH_MS = 700;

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
  const bands = bandList(bandsG);
  const labels = labelList(labelsG);
  const coreLinks = coreLinkList(coreG, () => layout?.overseer);
  const hubs = hubList(hubsG, opts.apart);
  const workers = workerList(workersG);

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
    e = newNeuron(id, band);
    const at = layersOf(band);
    at.neurons.append(e.g);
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

  function fire(list: readonly Spike[], spread: number): void {
    const l = layout;
    if (list.length === 0 || calm() || offscreen || !l) return;
    const batch = list.length > SPIKE_POOL ? list.slice(list.length - SPIKE_POOL) : list;
    batch.forEach((sp, i) => {
      const at = ends(sp, l, agents);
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
