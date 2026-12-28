// "The mesh, live", as the Cortex design draws it: the overseer, the masters, the agents as neurons
// in one band per cluster, the workers and the merge gate, left to right. `mesh-stage.ts` draws it;
// here is where the agents come from (the controller, a cluster's counts, or on sample data a
// simulated run, which stands still under `prefers-reduced-motion`) and what stands around it: the
// numbers, which are its legend too, the chips, and a hidden table with every cluster's counts for
// screen readers. Clicking a neuron, the overseer or a master opens that agent's window, and a
// worker the worker's; the Agents and Fleet pages do the same from the keyboard.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { plural } from '../format.ts';
import { MASTER_NAMES, layoutMesh } from '../mesh.ts';
import { CountFrames, countStates, emptyCounts, frameFromMesh } from '../mesh-model.ts';
import type { Counts, Frame, Spike } from '../mesh-model.ts';
import { MeshSim, SIM_STEP_MS } from '../mesh-sim.ts';
import type { Cluster, Mesh } from '../types.ts';
import { createMeshStage, reducedMotion } from './mesh-stage.ts';
import type { Burst, Hub } from './mesh-stage.ts';

export { FLASH_MS, POP_MS, SPIKE_POOL } from './mesh-stage.ts';

export interface MeshInput {
  readonly clusters: readonly Cluster[];
  /** The controller's agents, when it sends them. */
  readonly mesh: Mesh | undefined;
  /** The newest overseer review, as a key: a new one fires the overseer's spikes to the masters. */
  readonly review: string | null;
  readonly selected: string | null;
  readonly loading: boolean;
}

export interface MeshViewOptions {
  readonly onSelect: (id: string) => void;
  /** An agent was clicked: a neuron, the overseer or a master (`master-plan`). */
  readonly onAgent?: (id: string) => void;
  /** A worker was clicked. */
  readonly onWorker?: (id: string) => void;
  /** Sample data: without the controller's agents, a simulated run drives the mesh. */
  readonly demo: boolean;
  /** `?agents=`: the sample run's size, or null for its own. */
  readonly demoAgents: number | null;
  /** `(prefers-reduced-motion: reduce)`; looked up when left out. */
  readonly motion?: MediaQueryList | null;
}

export interface MeshView {
  readonly el: HTMLElement;
  update(input: MeshInput): void;
  /** Bursts a ring from each pop's agent that the mesh draws. */
  pulse(pops: readonly Burst[]): void;
  destroy(): void;
}

interface RowEls {
  readonly cells: readonly HTMLElement[];
}

type Source = 'none' | 'mesh' | 'sim' | 'counts';

const EMPTY: Frame = { neurons: [], workers: [], handoffs: null };
const MASTERS: readonly Hub[] = MASTER_NAMES.map((m) => ({ key: m, agent: `master-${m.toLowerCase()}` }));
/** A review goes from the overseer to every master. */
const REVIEW: readonly Spike[] = MASTER_NAMES.map((_, master) => ({ kind: 'review', agent: null, master, worker: null }));

/** A state's colour, how many agents are in it and its name; not there while none is. */
function stat(cls: string, name: string): { readonly el: HTMLElement; show(n: number): void } {
  const value = h('strong', { class: 'mono' });
  const el = h('li', { hidden: true }, h('span', { class: `dot8 ${cls}`, 'aria-hidden': 'true' }), h('span', null, value, ` ${name}`));
  return {
    el,
    show(n) {
      setText(value, String(n));
      setHidden(el, n === 0);
    },
  };
}

/** How many agents are in each state: the numbers are the drawing's legend too. */
export function createLegend(): { readonly el: HTMLElement; show(all: Counts): void } {
  const t = stat('lg-t', 'thinking');
  const w = stat('lg-w', 'on a tool');
  const q = stat('lg-q', 'waiting for a model');
  const p = stat('lg-p', 'paused');
  const i = stat('lg-i', 'resting');
  return {
    el: h('ul', { class: 'legend' }, t.el, w.el, q.el, p.el, i.el),
    show(all) {
      t.show(all.t);
      w.show(all.w);
      q.show(all.q);
      p.show(all.p);
      i.show(all.i);
    },
  };
}

export function createMeshView(opts: MeshViewOptions): MeshView {
  const motion = opts.motion === undefined ? reducedMotion() : opts.motion;
  const stage = createMeshStage({
    apart: false,
    onBand: opts.onSelect,
    ...(opts.onAgent ? { onAgent: opts.onAgent } : {}),
    ...(opts.onWorker ? { onWorker: opts.onWorker } : {}),
    motion,
  });

  // ---- Around the drawing: the numbers, which are its legend too, the hidden table, the cluster chips ----
  const legend = createLegend();

  const rowsEl = h('tbody');
  const rowEls = new WeakMap<HTMLTableRowElement, RowEls>();
  const rows = new KeyedList<{ readonly c: Cluster; readonly n: Counts }, HTMLTableRowElement>(rowsEl, {
    key: (r) => r.c.id,
    create: () => {
      const cells = [h('th', { scope: 'row' }), h('td'), h('td'), h('td'), h('td'), h('td'), h('td')];
      const tr = h('tr', null, cells);
      rowEls.set(tr, { cells });
      return tr;
    },
    update: (tr, r) => {
      const e = rowEls.get(tr);
      if (!e) return;
      const values = [r.c.name, MASTER_NAMES[r.c.master] ?? r.c.master_label, r.n.n, r.n.t, r.n.w, r.n.q, r.n.p];
      e.cells.forEach((cell, i) => {
        setText(cell, String(values[i] ?? ''));
      });
    },
  });
  const head = ['Cluster', 'Master', 'Agents', 'Thinking', 'On a tool', 'Queued', 'Paused'];
  // In a hidden box: a table is as wide as its cells whatever its width says, and would widen
  // a phone's page.
  const table = h(
    'div',
    { class: 'sr-only' },
    h(
      'table',
      null,
      h('caption', null, 'Agents by cluster'),
      h('thead', null, h('tr', null, head.map((t) => h('th', { scope: 'col' }, t)))),
      rowsEl,
    ),
  );

  const chipsEl = h('div', { class: 'chips', role: 'group', 'aria-label': 'Choose a cluster' });
  // A chip's count is the band's: the agents drawn, which the sample run may scale (?agents=).
  const chips = new KeyedList<{ readonly c: Cluster; readonly n: number; readonly on: boolean }, HTMLButtonElement>(chipsEl, {
    key: (x) => x.c.id,
    create: (x) => {
      const b = h('button', { class: 'chip', type: 'button' });
      b.addEventListener('click', () => {
        opts.onSelect(x.c.id);
      });
      return b;
    },
    update: (b, x) => {
      setText(b, `${x.c.name} · ${String(x.n)}`);
      setAttr(b, 'aria-pressed', x.on ? 'true' : 'false');
    },
  });
  const empty = h('p', { class: 'mesh-empty', hidden: true }, 'No clusters yet. They are set in andaime.toml.');

  const el = h(
    'section',
    { class: 'mesh', 'aria-labelledby': 'mesh-h' },
    h('div', { class: 'mesh-h' }, h('h2', { id: 'mesh-h' }, 'The mesh, live'), legend.el),
    stage.el,
    table,
    chipsEl,
    empty,
  );

  // ---- State ----
  let input: MeshInput = { clusters: [], mesh: undefined, review: null, selected: null, loading: true };
  let source: Source = 'none';
  let lastReview: string | null | undefined;
  const counts = new CountFrames();
  let sim: MeshSim | null = null;
  let simKey = '';
  let timer: ReturnType<typeof setInterval> | null = null;

  const setSource = (next: Source): void => {
    if (next === source) return;
    source = next;
    stage.reset();
    lastReview = undefined;
    if (next !== 'sim') {
      sim = null;
      simKey = '';
    }
    syncTimer();
  };

  function syncTimer(): void {
    const run = source === 'sim' && sim !== null && motion?.matches !== true;
    if (run && timer === null) {
      timer = setInterval(() => {
        if (!sim) return;
        sim.step();
        draw(frameFromMesh(input.clusters, sim.mesh()));
      }, SIM_STEP_MS);
    } else if (!run && timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  }

  const onMotion = (): void => {
    syncTimer();
  };
  motion?.addEventListener('change', onMotion);

  function draw(frame: Frame): void {
    const { clusters, selected } = input;
    const tally = countStates(frame.neurons);
    const specs = clusters.map((c) => ({ id: c.id, name: c.name, master: c.master, n: tally.byCluster.get(c.id)?.n ?? 0 }));
    stage.draw({
      frame,
      hubs: MASTERS,
      layout: (width, fillH) => layoutMesh(width, specs, frame.workers, fillH),
      key: specs.map((b) => `${b.id}:${b.name}:${b.master}:${b.n}`).join('|'),
      selected,
      more: reviewed(frame),
      ...(source === 'sim' ? { spread: SIM_STEP_MS } : {}),
    });
    summarize(tally.all, tally.byCluster, frame.workers.length);
  }

  /** A new review, which only the controller's own hand-offs would tell. */
  function reviewed(frame: Frame): readonly Spike[] {
    if (frame.handoffs !== null) return [];
    const fresh = lastReview !== undefined && input.review !== null && input.review !== lastReview;
    lastReview = input.review;
    return fresh ? REVIEW : [];
  }

  function summarize(all: Counts, byCluster: ReadonlyMap<string, Counts>, workers: number): void {
    const { clusters, selected, loading } = input;
    legend.show(all);
    rows.update(clusters.map((c) => ({ c, n: byCluster.get(c.id) ?? emptyCounts() })));
    chips.update(clusters.map((c) => ({ c, n: byCluster.get(c.id)?.n ?? 0, on: c.id === selected })));
    setHidden(empty, loading || clusters.length > 0);
    const idle = all.i > 0 ? `, ${all.i} idle` : '';
    setAttr(
      stage.svg,
      'aria-label',
      loading
        ? 'The mesh: loading'
        : clusters.length === 0
          ? 'The mesh: no clusters yet'
          : `The mesh: ${plural(all.n, 'agent')} in ${plural(clusters.length, 'cluster')}, ${all.t} thinking, ${all.w} on a tool, ${all.q} queued, ${all.p} paused${idle}; ${plural(workers, 'worker')} and the merge gate. The table after it lists each cluster.`,
    );
  }

  return {
    el,
    update(next) {
      input = next;
      if (next.loading || next.clusters.length === 0) {
        setSource('none');
        draw(EMPTY);
      } else if (next.mesh) {
        setSource('mesh');
        draw(frameFromMesh(next.clusters, next.mesh));
      } else if (opts.demo) {
        const key = next.clusters.map((c) => `${c.id}:${c.n}`).join('|');
        setSource('sim');
        if (!sim || key !== simKey) {
          sim = new MeshSim({ clusters: next.clusters, agents: opts.demoAgents });
          simKey = key;
          stage.reset();
          syncTimer();
        }
        draw(frameFromMesh(next.clusters, sim.mesh()));
      } else {
        setSource('counts');
        draw(counts.frame(next.clusters));
      }
    },
    pulse(pops) {
      stage.pulse(pops);
    },
    destroy() {
      stage.destroy();
      motion?.removeEventListener('change', onMotion);
      if (timer !== null) clearInterval(timer);
      timer = null;
    },
  };
}
