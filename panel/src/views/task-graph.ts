// The task graph: the tasks as nodes in columns by dependency depth (see `dag.ts`), joined by
// curved edges; the selected task's edges are drawn dark, over the others. Nodes are buttons: a
// click or Enter shows the task, and the arrow keys move between nodes (one tab stop for the whole
// graph). With more than `GRAPH_LIMIT` tasks it shows one cluster at a time, starting with the
// selected task's; "All clusters" lays each cluster out in its own lane.
//
// The graph sits on a canvas: drag to pan, wheel or the buttons to zoom, Fit to see it all. The
// layout is computed again only when the graph's shape changes (tasks or dependencies), not when
// a task only changes state; nodes, edges and lanes are keyed, so a live update restyles in place.

import { layoutDag, layoutLanes, neighbor } from '../dag.ts';
import type { DagEdge, DagLane, DagLayout, DagNode, Direction, LaneLayout } from '../dag.ts';
import { KeyedList, h, s, setAttr, setAttrs, setHidden, setText } from '../dom.ts';
import { GRAPH_LIMIT, TONE, graphClusters, taskLabel } from '../task-model.ts';
import type { TaskRow } from '../types.ts';

const KEYS: Readonly<Record<string, Direction>> = { ArrowUp: 'up', ArrowDown: 'down', ArrowLeft: 'left', ArrowRight: 'right' };
const MIN_ZOOM = 0.25;
const MAX_ZOOM = 2.5;
const ZOOM_STEP = 1.18;

const LEGEND: readonly (readonly [string, string])[] = [
  ['done', 'done'],
  ['run', 'running'],
  ['ready', 'ready'],
  ['hold', 'paused or sent back'],
];

export interface TaskGraphView {
  readonly el: HTMLElement;
  /** `tasks: null` while loading. */
  update(tasks: readonly TaskRow[] | null, selected: string | null): void;
}

interface NodeEls {
  readonly head: HTMLSpanElement;
  readonly title: HTMLSpanElement;
}

interface LaneBox extends DagLane {
  readonly count: number;
}

interface Drag {
  readonly id: number;
  readonly x: number;
  readonly y: number;
  readonly panX: number;
  readonly panY: number;
  moved: boolean;
}

const clampZoom = (z: number): number => Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, z));

export function createTaskGraph(onPick: (id: string) => void): TaskGraphView {
  const parts = new WeakMap<HTMLButtonElement, NodeEls>();
  let layout: DagLayout | LaneLayout = layoutDag([]);
  /** The layout's nodes by task. */
  let placed = new Map<string, DagNode>();
  let shape = '';
  let selected: string | null = null;
  /** The node with the graph's tab stop. */
  let focusId: string | null = null;
  /** The cluster shown in a large graph; `null` shows them all. */
  let cluster: string | null = null;
  let clusterPicked = false;
  /** The canvas view: offset in pixels and zoom factor. */
  let panX = 0;
  let panY = 0;
  let zoom = 1;

  const title = h('h2', { id: 'graph-h' }, 'Task graph');
  const legendItem = (tone: string, label: string): HTMLLIElement =>
    h('li', null, h('span', { class: `sw t-${tone}`, 'aria-hidden': 'true' }), label);
  const gateItem = legendItem('gate', 'at the merge gate');
  const waitItem = legendItem('wait', 'waiting');
  const legend = h('ul', { class: 'tlegend' }, LEGEND.map(([t, l]) => legendItem(t, l)), gateItem, waitItem);

  const picker = h('select', { class: 'inp', id: 'graph-cluster' });
  picker.addEventListener('change', () => {
    cluster = picker.value === '' ? null : picker.value;
    clusterPicked = true;
    resetView();
    draw(lastTasks);
  });
  const filterEl = h('div', { class: 'graph-filter' }, h('label', { for: 'graph-cluster' }, 'Cluster'), picker);
  const options = new KeyedList<string, HTMLOptionElement>(picker, {
    key: (c) => c,
    create: (c) => h('option', { value: c }),
    update: (o, c) => {
      setText(o, c === '' ? 'All clusters' : c);
    },
  });

  const zoomOut = h('button', { class: 'gctl', type: 'button', 'aria-label': 'Zoom out', title: 'Zoom out' }, '−');
  const zoomIn = h('button', { class: 'gctl', type: 'button', 'aria-label': 'Zoom in', title: 'Zoom in' }, '+');
  const zoomPct = h('span', { class: 'gzoom mono', 'aria-live': 'polite' }, '100%');
  const fitBtn = h('button', { class: 'gctl gctl-t', type: 'button', title: 'Fit the whole graph in view' }, 'Fit');
  const resetBtn = h('button', { class: 'gctl gctl-t', type: 'button', title: 'Back to 100%' }, 'Reset');
  const toolbar = h('div', { class: 'graph-tools', role: 'group', 'aria-label': 'Graph zoom' }, zoomOut, zoomPct, zoomIn, fitBtn, resetBtn);
  const bar = h('div', { class: 'graph-bar' }, filterEl, toolbar);

  const lanesEl = h('div', { class: 'graph-lanes', 'aria-hidden': 'true' });
  const laneEls = new KeyedList<LaneBox, HTMLDivElement>(lanesEl, {
    key: (l) => l.cluster,
    create: () => h('div', { class: 'graph-lane' }, h('span', { class: 'graph-lane-t' })),
    update: (el, l) => {
      el.style.left = `${l.x}px`;
      el.style.top = `${l.y}px`;
      el.style.width = `${l.width}px`;
      el.style.height = `${l.height}px`;
      const label = el.firstElementChild;
      if (label) setText(label, `${l.cluster} · ${l.count}`);
    },
  });
  const edgesG = s('g');
  const svg = s('svg', { class: 'graph-edges', 'aria-hidden': 'true', focusable: 'false' }, edgesG);
  const edges = new KeyedList<DagEdge & { readonly on: boolean }, SVGPathElement>(edgesG, {
    key: (e) => e.key,
    create: () => s('path', { class: 'gedge' }),
    update: (p, e) => {
      setAttr(p, 'd', e.d);
      p.classList.toggle('on', e.on);
    },
  });
  const nodesEl = h('div', { class: 'graph-nodes', role: 'group', 'aria-labelledby': 'graph-h' });
  const byId = new Map<string, TaskRow>();
  const nodes = new KeyedList<TaskRow, HTMLButtonElement>(nodesEl, {
    key: (t) => t.id,
    create: (t) => {
      const head = h('span', { class: 'gn-id mono' });
      const name = h('span', { class: 'gn-t' });
      const b = h('button', { class: 'gnode', type: 'button', 'data-id': t.id }, head, name);
      b.addEventListener('click', () => {
        const id = b.dataset['id'];
        if (id !== undefined) onPick(id);
      });
      parts.set(b, { head, title: name });
      return b;
    },
    update: (b, t) => {
      const e = parts.get(b);
      const n = placed.get(t.id);
      if (!e || !n) return;
      setAttr(b, 'class', `gnode t-${TONE[t.state]}`);
      setAttr(b, 'aria-pressed', t.id === selected ? 'true' : 'false');
      setAttr(b, 'aria-label', taskLabel(t));
      setAttr(b, 'tabindex', t.id === focusId ? 0 : -1);
      const left = `${n.x}px`;
      const top = `${n.y}px`;
      if (b.style.left !== left) b.style.left = left;
      if (b.style.top !== top) b.style.top = top;
      setText(e.head, `${t.id} · ${t.cluster_short}`);
      setText(e.title, t.title);
    },
  });
  const canvas = h(
    'div',
    { class: 'graph-canvas' },
    lanesEl,
    svg,
    nodesEl,
  );
  const viewport = h(
    'div',
    {
      class: 'graph-viewport',
      tabindex: '0',
      role: 'region',
      'aria-label': 'Task graph canvas. Drag to pan, scroll or plus and minus to zoom.',
    },
    canvas,
  );
  const box = h('div', { class: 'graph-box' }, viewport);
  const skeleton = h('div', { class: 'graph-sk skel', 'aria-hidden': 'true' });
  const empty = h('p', { class: 'empty' }, 'No tasks yet. The plan master turns the project’s goal into tasks in Discover.');
  const note = h(
    'p',
    { class: 'note' },
    'A task becomes ready when everything it depends on is merged. Click a task to see it. Drag the canvas to move, scroll or use + and − to zoom.',
  );
  const el = h(
    'section',
    { class: 'panel graph-sec', 'aria-labelledby': 'graph-h' },
    h('div', { class: 'ph wrap' }, title, legend),
    bar,
    box,
    skeleton,
    empty,
    note,
  );

  nodesEl.addEventListener('focusin', (ev) => {
    const id = ev.target instanceof HTMLElement ? ev.target.dataset['id'] : undefined;
    if (id === undefined || id === focusId) return;
    focusId = id;
    for (const b of nodesEl.children) setAttr(b, 'tabindex', (b as HTMLElement).dataset['id'] === id ? 0 : -1);
  });
  nodesEl.addEventListener('keydown', (ev) => {
    const dir = KEYS[ev.key];
    if (dir === undefined || focusId === null) return;
    ev.preventDefault();
    const to = neighbor(layout, focusId, dir);
    const b = to === null ? null : nodesEl.querySelector<HTMLElement>(`[data-id="${CSS.escape(to)}"]`);
    b?.focus();
  });

  function applyView(): void {
    canvas.style.transform = `translate(${panX}px, ${panY}px) scale(${zoom})`;
    viewport.style.backgroundPosition = `${panX}px ${panY}px`;
    setText(zoomPct, `${Math.round(zoom * 100)}%`);
  }

  function zoomAt(cx: number, cy: number, factor: number): void {
    const next = clampZoom(zoom * factor);
    if (next === zoom) return;
    panX = cx - ((cx - panX) / zoom) * next;
    panY = cy - ((cy - panY) / zoom) * next;
    zoom = next;
    applyView();
  }

  function zoomCenter(factor: number): void {
    zoomAt(viewport.clientWidth / 2, viewport.clientHeight / 2, factor);
  }

  function resetView(): void {
    panX = 0;
    panY = 0;
    zoom = 1;
    applyView();
  }

  function fitView(): void {
    const vw = viewport.clientWidth;
    const vh = viewport.clientHeight;
    if (vw <= 0 || vh <= 0 || layout.width <= 0 || layout.height <= 0) {
      resetView();
      return;
    }
    const next = clampZoom(Math.min((vw - 24) / layout.width, (vh - 24) / layout.height, 1));
    zoom = next;
    panX = Math.max(0, (vw - layout.width * zoom) / 2);
    panY = Math.max(0, (vh - layout.height * zoom) / 2);
    applyView();
  }

  zoomOut.addEventListener('click', () => {
    zoomCenter(1 / ZOOM_STEP);
  });
  zoomIn.addEventListener('click', () => {
    zoomCenter(ZOOM_STEP);
  });
  resetBtn.addEventListener('click', () => {
    resetView();
  });
  fitBtn.addEventListener('click', () => {
    fitView();
  });
  viewport.addEventListener(
    'wheel',
    (ev) => {
      ev.preventDefault();
      const rect = viewport.getBoundingClientRect();
      zoomAt(ev.clientX - rect.left, ev.clientY - rect.top, Math.exp(-ev.deltaY * 0.0015));
    },
    { passive: false },
  );
  viewport.addEventListener('keydown', (ev) => {
    if (ev.target !== viewport) return;
    const pan = 48;
    if (ev.key === '+' || ev.key === '=') zoomCenter(ZOOM_STEP);
    else if (ev.key === '-' || ev.key === '_') zoomCenter(1 / ZOOM_STEP);
    else if (ev.key === '0') resetView();
    else if (ev.key === 'ArrowLeft') panX += pan;
    else if (ev.key === 'ArrowRight') panX -= pan;
    else if (ev.key === 'ArrowUp') panY += pan;
    else if (ev.key === 'ArrowDown') panY -= pan;
    else return;
    ev.preventDefault();
    applyView();
  });

  // Dragging moves the canvas; a drag that starts on a task does not also pick it.
  let drag: Drag | null = null;
  let swallowClick = false;
  const onMove = (ev: Event): void => {
    if (!drag) return;
    const p = ev as MouseEvent;
    const dx = p.clientX - drag.x;
    const dy = p.clientY - drag.y;
    if (!drag.moved && Math.hypot(dx, dy) < 4) return;
    if (!drag.moved) {
      drag.moved = true;
      viewport.classList.add('dragging');
      try {
        viewport.setPointerCapture(drag.id);
      } catch {
        // jsdom and older browsers: the window listeners still follow the pointer.
      }
    }
    panX = drag.panX + dx;
    panY = drag.panY + dy;
    applyView();
    ev.preventDefault();
  };
  const onUp = (): void => {
    if (!drag) return;
    if (drag.moved) {
      swallowClick = true;
      setTimeout(() => {
        swallowClick = false;
      }, 0);
    }
    viewport.classList.remove('dragging');
    drag = null;
    window.removeEventListener('pointermove', onMove);
    window.removeEventListener('pointerup', onUp);
    window.removeEventListener('pointercancel', onUp);
  };
  viewport.addEventListener('pointerdown', (ev) => {
    if (ev.button !== 0 || drag !== null) return;
    drag = { id: ev.pointerId, x: ev.clientX, y: ev.clientY, panX, panY, moved: false };
    swallowClick = false;
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
  });
  viewport.addEventListener(
    'click',
    (ev) => {
      if (!swallowClick) return;
      swallowClick = false;
      ev.stopPropagation();
      ev.preventDefault();
    },
    true,
  );

  let lastTasks: readonly TaskRow[] = [];

  function draw(all: readonly TaskRow[]): void {
    lastTasks = all;
    const large = all.length > GRAPH_LIMIT;
    setHidden(filterEl, !large);
    let visible = all;
    if (large) {
      const names = graphClusters(all);
      if (!clusterPicked || (cluster !== null && !names.includes(cluster))) {
        cluster = all.find((t) => t.id === selected)?.cluster ?? names[0] ?? null;
      }
      options.update(['', ...names]);
      picker.value = cluster ?? '';
      if (cluster !== null) visible = all.filter((t) => t.cluster === cluster);
    }
    setText(title, `Task graph · ${large && cluster !== null ? cluster : 'all clusters'}`);

    const names = graphClusters(visible);
    const lanes = large && cluster === null && names.length > 1;
    const nextShape = lanes
      ? `lanes:${JSON.stringify(visible.map((t) => [t.id, t.cluster, t.deps]))}`
      : JSON.stringify(visible.map((t) => [t.id, t.deps]));
    if (nextShape !== shape) {
      shape = nextShape;
      layout = lanes
        ? layoutLanes(names.map((name) => ({ cluster: name, items: visible.filter((t) => t.cluster === name) })))
        : layoutDag(visible);
      placed = new Map(layout.nodes.map((n) => [n.id, n]));
      canvas.style.width = `${layout.width}px`;
      canvas.style.height = `${layout.height}px`;
      setAttrs(svg, { width: layout.width, height: layout.height, viewBox: `0 0 ${layout.width} ${layout.height}` });
      const natural = layout.height === 0 ? 0 : Math.min(Math.max(layout.height, 180), 520);
      viewport.style.height = `${natural}px`;
    }
    byId.clear();
    for (const t of visible) byId.set(t.id, t);
    if (focusId === null || !byId.has(focusId)) focusId = selected !== null && byId.has(selected) ? selected : (visible[0]?.id ?? null);
    const marked = layout.edges.map((e) => ({ ...e, on: e.from === selected || e.to === selected }));
    // The selected task's edges last, so they are drawn over the others.
    edges.update([...marked.filter((e) => !e.on), ...marked.filter((e) => e.on)]);
    laneEls.update(
      ('lanes' in layout ? layout.lanes : []).map((l) => ({ ...l, count: visible.filter((t) => t.cluster === l.cluster).length })),
    );
    nodes.update(visible);
    setHidden(gateItem, !visible.some((t) => t.state === 'gate'));
    setHidden(waitItem, !visible.some((t) => t.state === 'waiting'));
    setHidden(box, visible.length === 0);
    setHidden(toolbar, visible.length === 0);
    setHidden(empty, visible.length > 0);
  }

  return {
    el,
    update(tasks, sel) {
      el.classList.toggle('busy', tasks === null);
      setAttr(el, 'aria-busy', tasks === null ? 'true' : null);
      if (sel !== selected && sel !== null && byId.has(sel)) focusId = sel;
      selected = sel;
      draw(tasks ?? []);
      setHidden(skeleton, tasks !== null);
      if (tasks === null) setHidden(empty, true);
    },
  };
}
