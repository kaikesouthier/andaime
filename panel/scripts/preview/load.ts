// `--load`: a busy live run. Its overview, agents, tasks and transcripts, which change by themselves.
import { MeshSim, SIM_STEP_MS } from '../../src/mesh-sim.ts';
import { DEMO } from '../../src/test/fixtures.ts';
import { AGENTS, TASKS, WINDOWS } from './demo.ts';
import { LOAD, LOAD_AGENTS, LOAD_TASKS } from './options.ts';

export type Row = Record<string, unknown>;
const STARTED = Date.now();
const sim = new MeshSim({ clusters: DEMO.clusters, agents: LOAD_AGENTS, seed: 11 });
let simTick = 0;
if (LOAD) {
  setInterval(() => {
    sim.step();
    simTick++;
  }, SIM_STEP_MS);
}

/** The overview with the simulated agents in its `mesh` (no hand-offs: the controller sends none). */
export function loadOverview(): unknown {
  const { agents, workers } = sim.mesh();
  const by = (c: string, s: string): number => agents.filter((a) => a.cluster_id === c && a.state === s).length;
  const clusters = DEMO.clusters.map((c) => ({
    ...c,
    n: agents.filter((a) => a.cluster_id === c.id).length,
    t: by(c.id, 'thinking'),
    w: by(c.id, 'tool'),
    q: by(c.id, 'queued'),
    p: by(c.id, 'paused'),
  }));
  const all = (s: string): number => agents.filter((a) => a.state === s).length;
  return {
    ...DEMO,
    clusters,
    slots: { ...DEMO.slots, in_use: sim.streams.in_use, total: sim.streams.total },
    agents: { total: agents.length, thinking: all('thinking'), tools: all('tool'), queued: all('queued'), paused: all('paused') },
    mesh: { agents: agents.map(({ id, cluster_id, state, worker, task }) => ({ id, cluster_id, state, worker, task })), workers },
  };
}

/** The Agents page: the demo's center, then every simulated agent as a row. */
export function loadAgents(): unknown {
  const page = AGENTS.page as { agents: Row[]; counts: Row };
  const center = page.agents.filter((a) => a['cluster_id'] === 'center');
  const byId = new Map(DEMO.clusters.map((c) => [c.id, c]));
  const roleOf = (clusterId: string): string => {
    const master = byId.get(clusterId)?.master_label;
    return ({ Plan: 'Planner', Research: 'Researcher', Build: 'Builder', Audit: 'Auditor', Dispatch: 'Dispatcher' } as Record<string, string>)[master ?? ''] ?? 'Worker';
  };
  const rows = sim.mesh().agents.map((a, i) => ({
    id: a.id,
    role: roleOf(a.cluster_id),
    cluster: byId.get(a.cluster_id)?.name ?? a.cluster_id,
    cluster_id: a.cluster_id,
    state: a.state,
    doing: a.state === 'tool' ? `working on ${a.task ?? 'a task'} (${(simTick + i) % 60}s)` : '',
    worker: a.worker,
    network: byId.get(a.cluster_id)?.profile ?? '',
    turns: 20 + i + simTick,
    task: a.task,
  }));
  const count = (s: string): number => rows.filter((r) => r.state === s).length;
  const counts = { all: rows.length + center.length, thinking: count('thinking'), tool: count('tool'), queued: count('queued'), paused: count('paused'), idle: 0 };
  return { ...page, counts, agents: [...center, ...rows] };
}

const TASK_FLOW = ['waiting', 'ready', 'running', 'gate', 'merged'] as const;

/** The Tasks page: `LOAD_TASKS` tasks in the demo's clusters, chained by dependencies, a few
 * moving on each push. */
export function loadTasks(): unknown {
  const page = TASKS.page as { tasks: Row[] };
  const clusters = DEMO.clusters;
  const tasks = Array.from({ length: LOAD_TASKS }, (_, i) => {
    const c = clusters[i % clusters.length] ?? clusters[0];
    const id = `T-${100 + i}`;
    const deps = i < clusters.length ? [] : [`T-${100 + i - clusters.length}`, ...(i % 5 === 0 && i > 20 ? [`T-${100 + i - 17}`] : [])];
    const stage = Math.min(TASK_FLOW.length - 1, Math.max(0, Math.floor((simTick / 4 + LOAD_TASKS - i) / 40)));
    const state = i % 23 === 7 ? 'paused' : (TASK_FLOW[stage] ?? 'waiting');
    return {
      id,
      title: `${c?.tasks[i % 3] ?? 'Task'} · part ${Math.floor(i / clusters.length) + 1}`,
      cluster: c?.name ?? '',
      cluster_short: (c?.name ?? '').slice(0, 6),
      kind: c?.master_label === 'Research' ? 'research' : 'build',
      state,
      priority: i % 9 === 0 ? 'path' : 'normal',
      owner: state === 'running' || state === 'gate' ? `${c?.id ?? 'x'}-${(i % 8) + 1}` : null,
      deps,
      unblocks: Math.max(0, Math.floor((LOAD_TASKS - i) / clusters.length) - 1),
    };
  });
  const count = (s: string): number => tasks.filter((t) => t.state === s).length;
  const counts = { total: tasks.length, merged: count('merged'), running: count('running'), ready: count('ready'), gate: count('gate'), waiting: count('waiting'), held: count('paused') };
  return { ...page, counts, tasks };
}

/** Entries a transcript starts with under `--load`, and how often it grows by a turn. */
const LOAD_ENTRIES = 400;
const LOAD_TURN_MS = 2000;
const REASONING = 'The failing test names the record type. Before touching the parser I should read how the record is stored, then decide whether the check belongs in the parser or in the handler. ';
const FILE = 'export function parse(kind: string, value: string): Record {\n  return { kind, value };\n}\n';

/** Turn `n` of a long session: the answer and its tool's result, seq 2n+1 and 2n+2. */
function loadTurn(n: number, at: number): Row[] {
  const call = `call_${n}`;
  const tool = ['read', 'grep', 'shell', 'edit'][n % 4] ?? 'read';
  return [
    {
      seq: 2 * n + 1,
      at,
      role: 'assistant',
      title: '',
      folded: false,
      text: n % 3 === 0 ? `Step ${n}: checking what the last change did.\n\n\`\`\`ts\n${FILE}\`\`\`` : '',
      reasoning: REASONING.repeat(1 + (n % 4)),
      calls: [{ id: call, name: tool, arguments: JSON.stringify({ path: `src/part_${n % 9}.ts`, command: `npm test -- part-${n % 9}` }) }],
      call_id: null,
      tool: null,
    },
    { seq: 2 * n + 2, at: at + 1500, role: 'tool', title: '', folded: false, text: FILE.repeat(1 + (n % 6)), reasoning: null, calls: [], call_id: call, tool },
  ];
}

/** An agent's transcript after `after`, as the controller answers it: the newest 498 entries at
 * most, and a turn in flight whose thinking grows. */
export function loadTranscript(agent: string, after: number): unknown {
  const base = WINDOWS.transcript as unknown as Row;
  const elapsed = Date.now() - STARTED;
  const turns = LOAD_ENTRIES / 2 + Math.floor(elapsed / LOAD_TURN_MS);
  const head = WINDOWS.transcript.entries.filter((e) => e.seq <= 0 && e.seq > after);
  const first = Math.max(0, Math.floor(after / 2));
  const fresh: Row[] = [];
  for (let n = first; n < turns; n++) {
    for (const e of loadTurn(n, STARTED + (n - LOAD_ENTRIES / 2) * LOAD_TURN_MS)) if (Number(e['seq']) > after) fresh.push(e);
  }
  const kept = fresh.slice(-498);
  const into = elapsed % LOAD_TURN_MS;
  return {
    ...base,
    agent,
    mid_turn: true,
    state: 'thinking',
    skipped: fresh.length - kept.length,
    entries: [...head, ...kept],
    live: {
      started_at: Date.now() - into,
      reasoning: REASONING.slice(0, Math.round((REASONING.length * into) / LOAD_TURN_MS)),
      text: '',
      calls: [],
      trimmed: 0,
    },
  };
}
