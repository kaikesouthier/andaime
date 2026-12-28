// The sample run of "All work" (`?demo`): its agents at work move as those of a single project's
// sample do, and now and then something lands. The preview's load test runs on it too.

import { MeshSim } from './mesh-sim.ts';
import type { SimCluster } from './mesh-sim.ts';
import type { AllChanges, AllPage } from './types.ts';

/** What the simulated agents work on. */
const TITLES: readonly string[] = [
  'An order can be picked up at a chosen hour',
  'The list loads in one second',
  'A forgotten password can be set anew',
  'Dates show in the reader’s own time',
  'The search finds words with a typo',
  'A photo can be added from the phone',
  'Every page works with the keyboard',
];

const titleOf = (task: string | null): string => (task === null ? '' : (TITLES[Number(task.replace(/\D/g, '')) % TITLES.length] ?? ''));

const ACTIVE: ReadonlySet<string> = new Set(['thinking', 'tool', 'queued', 'paused']);

/** The sample's agents at work, simulated as those of the single project's mesh are. */
export class AllSim {
  readonly #sim: MeshSim;
  /** The simulation's agents, by the sample's: free agents and projects that rest stand still. */
  readonly #names = new Map<string, string>();

  constructor(page: AllPage) {
    const clusters = page.projects.flatMap((p): SimCluster[] => {
      const active = p.agents.filter((a) => ACTIVE.has(a.state));
      active.forEach((a, k) => this.#names.set(a.id, `${p.id}-${String(k + 1)}`));
      const count = (state: string): number => active.filter((a) => a.state === state).length;
      const workers = page.workers.filter((w) => w.state !== 'offline').map((w) => w.id).join(', ');
      return active.length === 0
        ? []
        : [{ id: p.id, master: 0, workers, n: active.length, t: count('thinking'), w: count('tool'), q: count('queued'), p: count('paused') }];
    });
    this.#sim = new MeshSim({ clusters, agents: null });
  }

  step(): void {
    this.#sim.step();
  }

  /** `page` with its agents as the simulation has them now. */
  apply(page: AllPage): AllPage {
    const now = new Map(this.#sim.mesh().agents.map((a) => [a.id, a]));
    const running = new Map<string, number>();
    for (const a of now.values()) if (a.state === 'tool' && a.worker !== null) running.set(a.worker, (running.get(a.worker) ?? 0) + 1);
    return {
      numbers: page.numbers,
      workers: page.workers.map((w) => ({ ...w, running: Math.min(w.slots, running.get(w.id) ?? 0) })),
      projects: page.projects.map((p) => ({
        ...p,
        agents: p.agents.map((a) => {
          const sim = now.get(this.#names.get(a.id) ?? '');
          return sim ? { id: a.id, state: sim.state, worker: sim.worker, task: sim.task, title: sim.task === a.task ? a.title : titleOf(sim.task) } : a;
        }),
      })),
    };
  }
}

/** What lands in the sample run, in turn. */
const DEMO_NEWS: readonly (readonly [string, string])[] = [
  ['bakery', 'The cart keeps its items after you sign in'],
  ['hostforge', 'A new server shows its console while it starts'],
  ['clinic', 'A patient can move an appointment to another day'],
  ['bakery', 'Orders can be picked up at a chosen hour'],
  ['hostforge', 'Invoices show the hours of each server'],
];

/** The sample run's next landing, as the controller would send it. */
export function demoLanding(n: number, page: AllPage, at: number): AllChanges {
  const [id, title] = DEMO_NEWS[n % DEMO_NEWS.length] ?? ['', ''];
  const p = page.projects.find((x) => x.id === id);
  return { projects: p ? [{ id, head: { ...p.head, done_today: p.head.done_today + 1, news: { title, at: at + n } } }] : [], removed: [] };
}
