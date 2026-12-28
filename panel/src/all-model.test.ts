// What "All work" says: the controller's changes put together, a project's row, the rows' order,
// who a dot is, and what pops.

import { describe, expect, it } from 'vitest';
import {
  AllPops,
  RowOrder,
  allFrame,
  bandCount,
  bandOrder,
  doneToday,
  frameBursts,
  goalsText,
  headline,
  loads,
  mergeAll,
  needsLine,
  rowLine,
  tellAgent,
  tellWorker,
} from './all-model.ts';
import { AllSim } from './all-sim.ts';
import { DEMO_NOW } from './format.ts';
import { layoutProjects } from './mesh.ts';
import { countStates } from './mesh-model.ts';
import { ALL } from './test/demo-pages.ts';
import { must } from './test/page.ts';
import type { AllAgent, AllHead, AllPage, AllProject } from './types.ts';

const project = (id: string): AllProject => must(ALL.projects.find((p) => p.id === id), id);
const withHead = (p: AllProject, head: Partial<AllHead>): AllProject => ({ ...p, head: { ...p.head, ...head } });
const agent = (id: string, patch: Partial<AllAgent> = {}): AllAgent => ({ id, state: 'idle', worker: null, task: null, title: '', ...patch });
const pageOf = (...projects: AllProject[]): AllPage => ({ projects, workers: [], numbers: null });

describe('the data', () => {
  it('puts changes into the page and leaves the rest as it is', () => {
    const [bakery, clinic] = [project('bakery'), project('clinic')];
    const first = must(clinic.agents[0]);
    const next = mergeAll(ALL, {
      projects: [
        { id: 'clinic', head: { ...clinic.head, done_today: 10 }, agents: [{ ...first, state: 'tool' }, agent('clinic_new')], gone: [must(clinic.agents[1]).id] },
        { id: 'zoo', head: { ...bakery.head, name: 'Zoo' }, desk: { cards: [], asks: [] }, agents: [] },
        { id: 'unknown', agents: [agent('x')] },
      ],
      removed: ['ledger'],
    });
    expect(next.projects.map((p) => p.id)).toEqual(['bakery', 'clinic', 'hostforge', 'kingdoms', 'zoo']);
    expect(next.projects[0]).toBe(bakery);
    expect(next.workers).toBe(ALL.workers);
    const now = must(next.projects[1]);
    expect(now.desk).toBe(clinic.desk);
    expect(now.head.done_today).toBe(10);
    expect(now.agents).toHaveLength(clinic.agents.length);
    expect(now.agents[0]?.state).toBe('tool');
    expect(now.agents.at(-1)?.id).toBe('clinic_new');
    expect(mergeAll(next, { projects: [], removed: [], workers: [] }).workers).toEqual([]);
    const numbers = { written_per_sec: 900, per_min: 2_000_000, total: 5_000_000, today: 3_000_000 };
    const counted = mergeAll(next, { projects: [], removed: [], numbers });
    expect(counted.numbers).toEqual(numbers);
    expect(mergeAll(counted, { projects: [], removed: [] }).numbers).toBe(numbers);
  });
});

describe('what it says', () => {
  it('sums the projects up', () => {
    expect(headline(ALL)).toBe('94 agents at work in 3 projects');
    expect(headline(pageOf(project('ledger')))).toBe('Nobody is at work right now');
    expect(headline(pageOf())).toBe('No projects yet');
    expect(doneToday(ALL)).toBe(48);
    expect(needsLine(ALL)).toBe('3 things need you');
    expect(needsLine(pageOf(project('bakery')))).toBe('');
    expect(goalsText(project('bakery').head)).toBe('12 of 27 goals work');
    expect(goalsText({ ...project('bakery').head, goals: null })).toBe('');
  });

  it('says for each project what landed, or why nothing does', () => {
    const bakery = project('bakery');
    const at = (p: AllProject) => rowLine(p, DEMO_NOW);
    expect(at(bakery)).toMatchObject({ tone: 'go', text: 'Customers can leave a note for the baker' });
    expect(at(bakery).head).toMatch(/^Landed .+ ago$/);
    expect(at(project('ledger'))).toEqual({ tone: 'rest', head: 'Nobody at work', text: 'the last change is in the merge gate' });
    expect(at(withHead(project('clinic'), { working: 0 }))).toEqual({ tone: 'wait', head: 'Waits for you', text: '' });
    expect(at(withHead(bakery, { news: null }))).toMatchObject({ head: 'Nothing landed yet' });
    expect(at(withHead(bakery, { status: 'error', error: 'no model\n  at line 3' }))).toEqual({ tone: 'bad', head: 'Could not start', text: 'no model' });
    const words = (['paused', 'archived', 'created', 'done'] as const).map((status) => at(withHead(bakery, { status })).head);
    expect(words).toEqual(['Paused', 'Archived', 'Not started yet', 'Done']);
    expect(bandCount(bakery)).toBe('34 of 44');
    expect(bandCount(project('kingdoms'))).toBe('paused');
  });

  it('puts what needs the owner first, then the busiest, and lets rows rest', () => {
    const order = new RowOrder();
    const ids = (projects: readonly AllProject[]): string[] => projects.map((p) => p.id);
    const settled = ['clinic', 'hostforge', 'bakery', 'ledger', 'kingdoms'];
    expect(ids(order.sort(ALL.projects, 0))).toEqual(settled);
    const busier = ALL.projects.map((p) => (p.id === 'bakery' ? withHead(p, { working: 60 }) : p));
    expect(ids(order.sort(busier, 1000))).toEqual(settled);
    expect(ids(order.sort(busier, 40_000, true))).toEqual(settled);
    expect(ids(order.sort(busier, 40_000))).toEqual(['clinic', 'bakery', 'hostforge', 'ledger', 'kingdoms']);
    // One that needs the owner does not wait for its turn.
    const failed = busier.map((p) => (p.id === 'ledger' ? withHead(p, { status: 'error' }) : p));
    expect(ids(order.sort(failed, 41_000)).slice(0, 2).sort()).toEqual(['clinic', 'ledger']);
    expect(ids(order.sort(failed.slice(1), 42_000, true))).not.toContain('bakery');
    expect(ids(bandOrder(ALL.projects))).toEqual(['bakery', 'clinic', 'hostforge', 'ledger', 'kingdoms']);
  });
});

describe('the mesh', () => {
  it('counts as many at work as the projects say, those that wait for a model among them', () => {
    const frame = allFrame(ALL.projects, ALL.workers);
    const { all, byCluster } = countStates(frame.neurons);
    expect(all.t + all.w + all.q).toBe(94);
    expect(byCluster.get('kingdoms')).toMatchObject({ t: 0, w: 0, q: 0, p: 0 });
    // Between two steps of its task.
    const between = { ...project('ledger'), agents: [agent('a', { task: 'T-1' }), agent('b')] };
    expect(countStates(allFrame([between], []).neurons).all).toMatchObject({ q: 1, i: 1 });
  });

  it('says how busy a worker is, from the own agents alone where the machines are not shown', () => {
    const own = pageOf({ ...project('bakery'), agents: [agent('a', { state: 'tool', worker: 'w-9', task: 'T-1' }), agent('b', { state: 'thinking', worker: 'w-9', task: 'T-2' })] });
    expect(loads(allFrame(own.projects, []), []).get('w-9')).toEqual({ running: 1, slots: null, state: 'online' });
    expect(loads(allFrame(ALL.projects, ALL.workers), ALL.workers).get('w-07')?.state).toBe('offline');
    expect(tellWorker('w-9', { running: 1, slots: null, state: 'online' }).state).toBe('1 command running');
    expect(tellWorker('w-1', { running: 3, slots: 8, state: 'draining' })).toMatchObject({ state: '3 of 8 commands running', text: 'It takes no new work' });
    expect(tellWorker('w-1', { running: 0, slots: 8, state: 'offline' }).state).toBe('Offline');
  });

  it('says who a dot is', () => {
    const p = { ...project('bakery'), agents: [agent('bakery_builder-07', { state: 'thinking', task: 'T-9', title: 'A cake can be ordered' }), agent('bakery_builder-08')] };
    expect(tellAgent(p, 'bakery_builder-07')).toEqual({ name: 'builder-07', of: 'Sunday Bakery', tone: 'lg-t', state: 'Thinking', text: 'T-9 · A cake can be ordered' });
    expect(tellAgent(p, 'bakery_builder-08')).toMatchObject({ state: 'Free', text: '' });
    expect(tellAgent(p, 'bakery_overseer')).toMatchObject({ name: 'Overseer', state: 'Thinking' });
    expect(tellAgent(withHead(p, { status: 'paused' }), 'bakery_builder-07')?.state).toBe('Rests: the project is paused');
    expect(tellAgent(p, 'somebody')).toBeNull();
  });

  it('bursts green for a finished task and red for a pause', () => {
    const at = (...agents: AllAgent[]) => allFrame([{ ...project('bakery'), agents }], []).neurons;
    const before = new Map(at(agent('a', { state: 'tool', task: 'T-1' }), agent('b', { state: 'tool', task: 'T-2' }), agent('c')).map((n) => [n.id, n]));
    expect(frameBursts(before, at(agent('a'), agent('b', { state: 'paused', task: 'T-2' }), agent('c', { state: 'tool', task: 'T-3' }), agent('d')))).toEqual([
      { agent: 'a', tone: 'good' },
      { agent: 'b', tone: 'bad' },
    ]);
  });

  it('keeps every band, name and worker apart at every width', () => {
    const teams: readonly (readonly number[])[] = [[], [1], [20, 20, 74, 20, 20], [44, 20, 64, 16, 12], [128, 128, 128, 128, 128], Array.from({ length: 12 }, () => 9)];
    for (const sizes of teams) {
      const specs = sizes.map((n, i) => ({ id: `p${String(i)}`, name: i === 1 ? 'A project with quite a long name' : `Project ${String(i)}`, count: `${String(n)} of ${String(n)}`, n, rests: i === 3 }));
      for (const width of [280, 343, 375, 480, 559, 560, 736, 1000, 1192, 1432, 1900]) {
        const l = layoutProjects(width, specs, ALL.workers.map((w) => w.id));
        const where = `${sizes.join('+')} at ${String(width)}`;
        let bottom = 0;
        for (const [i, b] of l.bands.entries()) {
          expect(b.slots, where).toHaveLength(sizes[i] ?? 0);
          expect(b.rect.y, where).toBeGreaterThanOrEqual(bottom - 0.01);
          bottom = b.rect.y + b.rect.h;
          for (const [k, p] of b.slots.entries()) {
            const box = b.rect;
            if (p.x - l.r < l.x0 - 0.01 || p.x + l.r > l.x1 + 0.01 || p.y - l.r < box.y - 0.01 || p.y + l.r > box.y + box.h + 0.01) throw new Error(`${where}: a dot leaves ${b.id}`);
            if (b.slots.slice(0, k).some((q) => Math.hypot(p.x - q.x, p.y - q.y) < 2 * l.r)) throw new Error(`${where}: two dots of ${b.id} touch`);
          }
          for (const { box } of [b.name, b.count]) expect(box.x >= 0 && box.x + box.w <= width && box.y >= 0 && box.y + box.h <= l.height, where).toBe(true);
        }
        expect(bottom, where).toBeLessThanOrEqual(l.height);
        for (const [i, w] of l.workers.entries()) {
          expect(w.x + w.size / 2 <= width && w.y - w.size / 2 >= 0 && w.y + w.size / 2 <= l.height, where).toBe(true);
          const above = l.workers[i - 1];
          if (above) expect(w.y - above.y, where).toBeGreaterThanOrEqual(w.size);
        }
      }
    }
  });
});

describe('what pops', () => {
  it('shows what landed and a project that failed, and sums up what landed unseen', () => {
    const pops = new AllPops();
    const bakery = project('bakery');
    const landed = (n: number, title: string): AllProject => withHead(bakery, { done_today: 14 + n, news: { title, at: DEMO_NOW + n } });
    expect(pops.observe(pageOf(bakery), true)).toEqual([]);
    expect(pops.observe(pageOf(bakery), true)).toEqual([]);
    expect(pops.observe(pageOf(landed(1, 'One')), true)).toMatchObject([{ tone: 'good', title: 'Sunday Bakery', detail: 'One', target: { path: '/p/bakery/tasks' } }]);
    expect(pops.observe(pageOf(withHead(landed(1, 'One'), { status: 'error', error: 'no model' })), true)).toMatchObject([{ tone: 'bad', title: 'Sunday Bakery could not start' }]);
    expect(pops.observe(pageOf(landed(2, 'Two')), false)).toEqual([]);
    expect(pops.observe(pageOf(landed(3, 'Three')), false)).toEqual([]);
    expect(pops.observe(pageOf(landed(3, 'Three')), true)).toMatchObject([{ title: 'While you were away', detail: '2 tasks finished in 1 project' }]);
  });
});

it('moves the sample’s agents at work, and leaves the free ones and the numbers alone', () => {
  const sim = new AllSim(ALL);
  for (let i = 0; i < 40; i++) sim.step();
  const now = sim.apply(ALL);
  const free = (page: AllPage): number => page.projects.flatMap((p) => p.agents).filter((a) => a.task === null && a.state === 'idle').length;
  expect(now.projects.map((p) => p.agents.length)).toEqual(ALL.projects.map((p) => p.agents.length));
  expect(now.projects.find((p) => p.id === 'kingdoms')?.agents).toEqual(project('kingdoms').agents);
  expect(free(now)).toBe(free(ALL));
  expect(now.workers.every((w) => w.running <= w.slots)).toBe(true);
});
