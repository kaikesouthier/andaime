// What the preview answers from the demo data: to a `GET`, to a watched page and to a floating window.
import { demoFindings } from '../../src/test/findings-demo.ts';
import { DEMO } from '../../src/test/fixtures.ts';
import { AGENTS, ALL, FINDINGS, FLEET, PAGE_FILES, PROGRESS, PROVIDERS, SKILLS, TASKS, WINDOWS } from './demo.ts';
import { allNow } from './load-all.ts';
import { loadAgents, loadOverview, loadTasks, loadTranscript } from './load.ts';
import type { Row } from './load.ts';
import { LOAD } from './options.ts';

/** The demo answer to `GET /api/{what}[/{id}]`, or `undefined`. */
export function demoAnswer(path: string, query: URLSearchParams): unknown {
  if (path === '/api/overview') return LOAD ? loadOverview() : DEMO;
  if (path === '/api/progress') return PROGRESS.page;
  if (path === '/api/findings') return demoFindings(FINDINGS, query, 3);
  const said = /^\/api\/agents\/([^/]+)\/messages$/.exec(path);
  if (said && LOAD) return loadTranscript(decodeURIComponent(said[1] ?? ''), Number(query.get('after') ?? -2));
  if (LOAD && path === '/api/agents') return loadAgents();
  if (LOAD && path === '/api/tasks') return loadTasks();
  if (said) {
    // As the controller does: the entries after `after`, all of them without one.
    const after = Number(query.get('after') ?? -2);
    const entries = WINDOWS.transcript.entries.filter((e) => e.seq > after);
    return { ...WINDOWS.transcript, agent: decodeURIComponent(said[1] ?? ''), entries };
  }
  const placed = /^\/api\/workers\/([^/]+)\/agents$/.exec(path);
  if (placed) return WINDOWS.workers[decodeURIComponent(placed[1] ?? '')];
  const named = /^\/api\/(network|improve|settings)$/.exec(path);
  if (named) return PAGE_FILES[named[1] ?? '']?.page;
  const text = /^\/api\/playbooks\/([^/]+)\/([^/]+)$/.exec(path);
  if (text) return PAGE_FILES['improve']?.texts?.[`${decodeURIComponent(text[1] ?? '')}/${decodeURIComponent(text[2] ?? '')}`];
  if (path === '/api/skills') return SKILLS.page;
  const skill = /^\/api\/skills\/([^/]+)$/.exec(path)?.[1];
  if (skill !== undefined) return SKILLS.details[decodeURIComponent(skill)];
  if (path === '/api/workers') return FLEET.workers;
  if (path === '/api/tokens') return FLEET.tokens;
  if (path === '/api/updates') return FLEET.updates;
  if (path === '/api/providers') return PROVIDERS;
  const m = /^\/api\/(agents|tasks)(?:\/([^/]+))?$/.exec(path);
  if (!m) return undefined;
  const src = m[1] === 'agents' ? AGENTS : TASKS;
  const id = m[2];
  if (id === undefined) return src.page;
  const known = src.details[decodeURIComponent(id)];
  if (known !== undefined || !LOAD || m[1] !== 'tasks') return known;
  // A generated task: the first sample task's detail, with the task's own row.
  const row = (loadTasks() as { tasks: Row[] }).tasks.find((t) => t['id'] === decodeURIComponent(id));
  return row ? { ...(Object.values(src.details)[0] as Row), ...row, history: [] } : undefined;
}

/** The page a `watch` message names, or `null` for anything else. */
export function watchedPage(text: string): { readonly page: string; readonly detail: string | null } | null {
  let msg: unknown;
  try {
    msg = JSON.parse(text);
  } catch {
    return null;
  }
  if (typeof msg !== 'object' || msg === null) return null;
  const m = msg as Record<string, unknown>;
  const page = m['page'];
  if (m['type'] !== 'watch' || typeof page !== 'string') return null;
  return { page, detail: typeof m['detail'] === 'string' ? m['detail'] : null };
}

/** What the controller pushes for a `watch`: the page's list, and the watched detail. */
export function answers(w: { readonly page: string; readonly detail: string | null }): string[] {
  const { page, detail } = w;
  const file = PAGE_FILES[page];
  if (file) return [JSON.stringify({ type: page, data: file.page })];
  if (page === 'all') return [JSON.stringify({ type: 'all', data: LOAD ? allNow : ALL })];
  if (page === 'fleet') return [JSON.stringify({ type: 'fleet', data: FLEET })];
  if (page === 'providers') return [JSON.stringify({ type: 'providers', data: PROVIDERS })];
  if (page !== 'agents' && page !== 'tasks') return [];
  const src = page === 'agents' ? AGENTS : TASKS;
  const list = LOAD ? (page === 'agents' ? loadAgents() : loadTasks()) : src.page;
  const out = [JSON.stringify({ type: page, data: list })];
  const d = detail === null ? undefined : src.details[detail];
  if (d !== undefined) out.push(JSON.stringify({ type: page === 'agents' ? 'agent' : 'task', data: d }));
  return out;
}

/** What the controller pushes for a floating window's `subscribe`, once, or answers to a `ping`; `null` for anything else. */
export function windowAnswer(text: string): string | null {
  const m = JSON.parse(text) as Readonly<Record<string, unknown>>;
  if (m['type'] === 'ping') return JSON.stringify({ type: 'pong' });
  if (m['type'] !== 'subscribe') return null;
  const [id, agent, worker] = [m['id'], m['agent'], m['worker']];
  if (typeof agent === 'string') return JSON.stringify({ type: 'transcript', id, data: { ...WINDOWS.transcript, agent } });
  const data = typeof worker === 'string' ? WINDOWS.workers[worker] : undefined;
  return JSON.stringify(data === undefined ? { type: 'subscription_error', id, error: 'not found', status: 404 } : { type: 'worker_window', id, data });
}

const STATES = ['thinking', 'tool', 'queued', 'thinking', 'tool'] as const;

/** `--churn`: 256 agents, the demo's first, each tick changing the turns, state and work of many. */
export function churned(tick: number): string {
  const page = AGENTS.page as { agents: Record<string, unknown>[]; counts: Record<string, number> };
  const base = page.agents;
  const agents = Array.from({ length: 256 }, (_, i) => {
    const a = base[i % base.length] ?? {};
    const id = i < base.length ? String(a['id']) : `${String(a['id'])}-${i}`;
    const moving = i >= base.length && (i + tick) % 3 === 0;
    return {
      ...a,
      id,
      turns: Number(a['turns']) + tick + i,
      ...(moving ? { state: STATES[(i + tick) % STATES.length], doing: `Step ${tick} of the task, ${i} agents in` } : {}),
    };
  });
  return JSON.stringify({ type: 'agents', data: { ...page, agents, counts: { ...page.counts, all: 256 } } });
}
