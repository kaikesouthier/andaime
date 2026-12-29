// `--load` on "All work": the sample's five projects with whole teams at work, and what changes there.
import { AllSim } from '../../src/all-sim.ts';
import { SIM_STEP_MS } from '../../src/mesh-sim.ts';
import type { AllAgent, AllChanges, AllPage } from '../../src/types.ts';
import { ALL } from './demo.ts';
import { LOAD, args, numArg } from './options.ts';

/**
 * The sample's five projects with teams of these sizes, `work` agents of them all at work (four of
 * five by default) and so many workers, the last one offline.
 */
function crowd(page: AllPage, teams: readonly number[], work: number | null, machines: number): AllPage {
  const states = ['thinking', 'tool', 'queued', 'tool'] as const;
  const total = teams.reduce((a, b) => a + b, 0);
  const share = work === null ? 0.8 : work / Math.max(1, total);
  const workers = Array.from({ length: machines }, (_, i) => ({ id: `w-${String(i + 1).padStart(2, '0')}`, state: i > 0 && i === machines - 1 ? 'offline' : 'online', running: 0, slots: 32 }));
  const online = workers.filter((w) => w.state === 'online');
  return {
    workers,
    numbers: page.numbers,
    projects: page.projects.map((p, k) => {
      const agents = Array.from({ length: teams[k] ?? 0 }, (_, i): AllAgent => {
        const id = `${p.id}_builder-${String(i + 1).padStart(2, '0')}`;
        // Those at work are spread over the team.
        const busy = Math.floor((i + 1) * share) > Math.floor(i * share);
        if (!busy) return { id, state: 'idle', worker: null, task: null, title: '' };
        return { id, state: states[i % states.length] ?? 'tool', worker: online[i % online.length]?.id ?? null, task: `T-${String(100 + i)}`, title: 'An order can be cancelled' };
      });
      return { ...p, head: { ...p.head, status: 'running', total: agents.length, working: agents.filter((a) => a.state !== 'idle').length }, agents };
    }),
  };
}

const TEAMS = (args.find((a) => a.startsWith('--teams='))?.slice(8).split(',') ?? []).map(Number).filter((n) => Number.isInteger(n) && n >= 0);
const LOAD_ALL = crowd(ALL, TEAMS.length > 0 ? TEAMS : ALL.projects.map(() => Math.round(numArg('agents', 300) / ALL.projects.length)), args.some((a) => a.startsWith('--work=')) ? numArg('work', 0) : null, numArg('workers', 6));
const allSim = new AllSim(LOAD_ALL);
export let allNow = LOAD_ALL;
if (LOAD) {
  setInterval(() => {
    allSim.step();
    allNow = allSim.apply(LOAD_ALL);
  }, SIM_STEP_MS);
}

/** What changed since `sent`, as the controller tells it: the agents that moved. */
export function allChanges(sent: AllPage): AllChanges {
  const projects = allNow.projects.flatMap((p, i) => {
    const before = new Map(sent.projects[i]?.agents.map((a) => [a.id, a]));
    const agents = p.agents.filter((a) => {
      const was = before.get(a.id);
      return was?.state !== a.state || was.task !== a.task;
    });
    return agents.length === 0 ? [] : [{ id: p.id, agents }];
  });
  return { projects, removed: [], workers: allNow.workers };
}
