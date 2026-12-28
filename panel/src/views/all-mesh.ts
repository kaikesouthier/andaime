// The full mesh of "All work": every project a band with its overseer and its agents as neurons, and
// the workers they all share. `mesh-stage.ts` draws it as it draws one project's mesh; free agents
// stay small and quiet, a project that rests draws all its agents so, and pointing at a project (here
// or at its row) makes the others step back. A project's name opens the project, a neuron or an
// overseer the agent's window, a worker the worker's; each says who it is before (`mesh-tip.ts`). A
// hidden table says the same for screen readers. Nothing is drawn while nobody sees the tab.
//
// On sample data the agents at work are simulated, as on the project's own mesh, until the
// controller sends agents that move.

import { allFrame, bandCount, bandOrder, frameBursts, loads, restWord, runs, tellAgent, tellWorker } from '../all-model.ts';
import { AllSim } from '../all-sim.ts';
import { KeyedList, h, setAttr, setText } from '../dom.ts';
import { fmtCount, plural } from '../format.ts';
import { layoutProjects } from '../mesh.ts';
import { countStates, emptyCounts, neuronState } from '../mesh-model.ts';
import type { Counts, Neuron } from '../mesh-model.ts';
import { SIM_STEP_MS } from '../mesh-sim.ts';
import type { AllPage, AllProject } from '../types.ts';
import { createMeshStage, reducedMotion } from './mesh-stage.ts';
import type { Hub } from './mesh-stage.ts';
import { createLegend } from './mesh-view.ts';

export interface AllMeshOptions {
  readonly onProject: (id: string) => void;
  readonly onAgent: (project: string, id: string) => void;
  readonly onWorker: (id: string) => void;
  readonly demo: boolean;
  /** `(prefers-reduced-motion: reduce)`; looked up when left out. */
  readonly motion?: MediaQueryList | null;
}

export interface AllMesh {
  readonly el: HTMLElement;
  /** `null` while nothing came yet. */
  update(page: AllPage | null): void;
  /** Makes the other projects step back; null: none does. */
  focus(project: string | null): void;
  destroy(): void;
}

const NONE: AllPage = { projects: [], workers: [], numbers: null };

export function createAllMesh(opts: AllMeshOptions): AllMesh {
  const motion = opts.motion === undefined ? reducedMotion() : opts.motion;
  /** Whose agent each is. */
  const owner = new Map<string, AllProject>();
  let load: ReturnType<typeof loads> = new Map();
  const stage = createMeshStage({
    apart: true,
    onBand: opts.onProject,
    onAgent: (id) => {
      const project = owner.get(id);
      if (project) opts.onAgent(project.id, id);
    },
    onWorker: opts.onWorker,
    tell: ({ kind, id }) => {
      if (kind === 'worker') {
        const w = load.get(id);
        return w ? tellWorker(id, w) : null;
      }
      const project = owner.get(id);
      return project ? tellAgent(project, id) : null;
    },
    motion,
  });
  const legend = createLegend();

  const cells = new WeakMap<HTMLTableRowElement, readonly HTMLElement[]>();
  const rowsEl = h('tbody');
  const rows = new KeyedList<{ readonly p: AllProject; readonly n: Counts }, HTMLTableRowElement>(rowsEl, {
    key: (r) => r.p.id,
    create: () => {
      const own = [h('th', { scope: 'row' }), ...Array.from({ length: 7 }, () => h('td'))];
      const tr = h('tr', null, own);
      cells.set(tr, own);
      return tr;
    },
    update: (tr, { p, n }) => {
      const values = [p.head.name, restWord(p.head) || p.head.status, p.head.total, p.head.working, n.t, n.w, n.q, n.p];
      cells.get(tr)?.forEach((cell, i) => {
        setText(cell, String(values[i] ?? ''));
      });
    },
  });
  const heads = ['Project', 'State', 'Agents', 'At work', 'Thinking', 'On a tool', 'Waiting for a model', 'Paused'];
  // In a hidden box: a table is as wide as its cells whatever its width says.
  const table = h(
    'div',
    { class: 'sr-only' },
    h('table', null, h('caption', null, 'Agents by project'), h('thead', null, h('tr', null, heads.map((t) => h('th', { scope: 'col' }, t)))), rowsEl),
  );
  const el = h(
    'section',
    { class: 'mesh all-mesh', 'aria-labelledby': 'mesh-h' },
    h('div', { class: 'mesh-h' }, h('h2', { id: 'mesh-h' }, 'The mesh, live'), legend.el),
    stage.el,
    table,
  );

  let page: AllPage | null = null;
  let before: ReadonlyMap<string, Neuron> = new Map();
  let sim: AllSim | null = null;
  /** The agents the simulation began with: others mean that the controller moves them. */
  let simOf: AllPage | null = null;
  let timer: ReturnType<typeof setInterval> | null = null;

  const syncTimer = (): void => {
    const run = sim !== null && motion?.matches !== true && !document.hidden;
    if (run && timer === null) {
      timer = setInterval(() => {
        sim?.step();
        draw();
      }, SIM_STEP_MS);
    } else if (!run && timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  };
  motion?.addEventListener('change', syncTimer);
  const onVisible = (): void => {
    syncTimer();
    if (!document.hidden) draw();
  };
  document.addEventListener('visibilitychange', onVisible);

  function draw(): void {
    if (document.hidden) return;
    const now = page ? (sim?.apply(page) ?? page) : NONE;
    const projects = bandOrder(now.projects);
    const frame = allFrame(projects, now.workers);
    owner.clear();
    for (const p of projects) {
      for (const a of p.agents) owner.set(a.id, p);
      if (p.head.overseer) owner.set(p.head.overseer.id, p);
    }
    load = loads(frame, now.workers);
    const specs = projects.map((p) => ({ id: p.id, name: p.head.name, count: bandCount(p), n: p.agents.length, rests: !runs(p.head) }));
    const live = stage.draw({
      frame,
      hubs: projects.map((p): Hub => ({ key: p.id, agent: p.head.overseer?.id ?? null, cls: runs(p.head) && p.head.overseer ? `n-${neuronState(p.head.overseer.state)}` : 'is-rest' })),
      layout: (width, fillH) => layoutProjects(width, specs, frame.workers, fillH),
      key: specs.map((b) => `${b.id}:${b.name}:${b.count}:${String(b.n)}:${String(b.rests)}`).join('|'),
      selected: null,
      load,
      ...(sim ? { spread: SIM_STEP_MS } : {}),
    });
    if (live) stage.pulse(frameBursts(before, frame.neurons));
    before = new Map(frame.neurons.map((n) => [n.id, n]));

    const tally = countStates(frame.neurons);
    legend.show(tally.all);
    rows.update(projects.map((p) => ({ p, n: tally.byCluster.get(p.id) ?? emptyCounts() })));
    const at = projects.filter((p) => p.head.working > 0);
    const working = at.reduce((sum, p) => sum + p.head.working, 0);
    setAttr(
      stage.svg,
      'aria-label',
      page === null
        ? 'The mesh: loading'
        : `The mesh: ${plural(working, 'agent')} at work in ${fmtCount(at.length)} of ${plural(projects.length, 'project')}, on ${plural(frame.workers.length, 'worker')}. The table after it lists each project.`,
    );
  }

  return {
    el,
    update(next) {
      if (next === page && next !== null) return;
      page = next;
      if (opts.demo && next) {
        if (!simOf) {
          sim = new AllSim(next);
          simOf = next;
        } else if (sim && next.projects.some((p) => p.agents !== simOf?.projects.find((x) => x.id === p.id)?.agents)) {
          sim = null;
        }
        syncTimer();
      }
      draw();
    },
    focus(project) {
      stage.focus(project);
    },
    destroy() {
      if (timer !== null) clearInterval(timer);
      timer = null;
      motion?.removeEventListener('change', syncTimer);
      document.removeEventListener('visibilitychange', onVisible);
      stage.destroy();
    },
  };
}
