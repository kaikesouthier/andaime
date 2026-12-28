// A local preview of the built panel in demo mode, for checking pages in a browser without the
// controller: `npm run preview` (after `npm run build`), then open http://127.0.0.1:4791/?demo.
//
// It serves the files the controller embeds at the same paths (see EMBEDDED_FILES), answers
// `GET /api/*?demo=1` from the sample run (`demo/*.json` and the Overview's test fixture), and
// speaks just enough WebSocket on `/api/live` to send the overview on connect and answer `watch`
// and `subscribe` messages (a page's list, a floating window), as the controller does. Changes (`POST`) are refused, as in the demo. It listens on
// 127.0.0.1 only and is not part of `dist/`.
//
// `npm run preview -- 4791 --churn` also pushes a list of 256 agents whose rows change, four times
// a second, to the Agents page: a load test for the live updates.
//
// `npm run preview -- 4791 --load` plays a busy live run instead, as a controller under load sends
// it: 64 agents (`--agents=N`) whose states change every 300 ms, pushed in the overview's `mesh`
// every 500 ms; 200 tasks (`--tasks=N`) on the Tasks page, a few changing state each push; the
// Agents page's rows; five projects with 300 agents (or `--agents=N`, or teams of their own:
// `--teams=20,20,74,20,20 --work=42 --workers=7`) on "All work", what changed each second; and
// agents' transcripts that start 400 entries long, grow by a turn every 2 s
// and stream a turn in flight (`live`). `--perf` adds a probe (`/assets/perf-probe.js`, loaded
// before the panel) that times the panel's work per live push and per window poll, and its frames,
// in `window.__perf`; `__perf.report()` sums up the last `__perf.reset()`.

import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Duplex } from 'node:stream';
import { extname, join, resolve, sep } from 'node:path';
import { AllSim } from '../src/all-sim.ts';
import { MeshSim, SIM_STEP_MS } from '../src/mesh-sim.ts';
import { demoFindings } from '../src/test/findings-demo.ts';
import { DEMO } from '../src/test/fixtures.ts';
import type { AllAgent, AllChanges, AllPage } from '../src/types.ts';
import { PANEL_DIR } from './panel-build.ts';

const args = process.argv.slice(2);
const CHURN = args.includes('--churn');
const LOAD = args.includes('--load');
const PERF = args.includes('--perf');
/** `--name=N`, or `fallback`. */
const numArg = (name: string, fallback: number): number => {
  const v = args.find((a) => a.startsWith(`--${name}=`))?.slice(name.length + 3);
  return v !== undefined && /^\d+$/.test(v) ? Number(v) : fallback;
};
const LOAD_AGENTS = numArg('agents', 64);
const LOAD_TASKS = numArg('tasks', 200);
const PORT = Number(args.find((a) => /^\d+$/.test(a)) ?? process.env['PREVIEW_PORT'] ?? 4791);
const HOST = '127.0.0.1';

interface DemoFile {
  readonly page: unknown;
  readonly details: Readonly<Record<string, unknown>>;
}

const read = async (name: string): Promise<DemoFile> =>
  JSON.parse(await readFile(join(PANEL_DIR, 'demo', name), 'utf8')) as DemoFile;
const AGENTS = await read('agents.json');
const TASKS = await read('tasks.json');
// The Network, Playbooks and Settings pages: a page each, and the playbook texts.
const PAGE_FILES: Readonly<Record<string, { readonly page: unknown; readonly texts?: Readonly<Record<string, unknown>> }>> = {
  network: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'network.json'), 'utf8')) as { page: unknown },
  improve: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'improve.json'), 'utf8')) as { page: unknown; texts: Record<string, unknown> },
  settings: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'settings.json'), 'utf8')) as { page: unknown },
};
/** The Skills page, and every skill opened. */
const SKILLS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'skills.json'), 'utf8')) as { page: unknown; details: Record<string, unknown> };
/** The Fleet and Providers pages' data, as the controller's `fleet` and `providers` pushes carry it. */
const FLEET = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'fleet.json'), 'utf8')) as { workers: unknown; tokens: unknown; updates: unknown };
const PROVIDERS: unknown = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'providers.json'), 'utf8'));
/** "All work": five projects. */
const ALL = (JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'all.json'), 'utf8')) as { page: AllPage }).page;
/** What the project shows of its own work. */
const PROGRESS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'progress.json'), 'utf8')) as { page: unknown };
const FINDINGS = await readFile(join(PANEL_DIR, 'demo', 'findings.jsonl'), 'utf8');
/** The floating windows' answers: one transcript for any agent, and the workers' agents. */
const WINDOWS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'windows.json'), 'utf8')) as {
  transcript: { entries: { seq: number }[] };
  workers: Record<string, unknown>;
};

// ---- `--load`: a busy live run ------------------------------------------------------------------

type Row = Record<string, unknown>;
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
function loadOverview(): unknown {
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
function loadAgents(): unknown {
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
function loadTasks(): unknown {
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
let allNow = LOAD_ALL;
if (LOAD) {
  setInterval(() => {
    allSim.step();
    allNow = allSim.apply(LOAD_ALL);
  }, SIM_STEP_MS);
}

/** What changed since `sent`, as the controller tells it: the agents that moved. */
function allChanges(sent: AllPage): AllChanges {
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
function loadTranscript(agent: string, after: number): unknown {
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

// ---- `--perf`: what the panel spends per push, per poll and per frame ---------------------------

/** Served as `/assets/perf-probe.js` and loaded before the panel, so it wraps the socket's and the
 * fetches' handlers before the panel adds them. */
const PERF_PROBE = `
const P = (window.__perf = { push: [], poll: [], frames: [], idle: 0, since: performance.now() });
P.reset = () => { P.push = []; P.poll = []; P.frames = []; P.idle = 0; P.since = performance.now(); };
const add = WebSocket.prototype.addEventListener;
WebSocket.prototype.addEventListener = function (type, fn, opts) {
  if (type !== 'message') return add.call(this, type, fn, opts);
  return add.call(this, type, function (ev) {
    const t = performance.now();
    fn.call(this, ev);
    P.push.push([performance.now() - t, typeof ev.data === 'string' ? ev.data.length : 0]);
  }, opts);
};
const json = Response.prototype.json;
Response.prototype.json = function () {
  const url = this.url;
  return json.call(this).then((v) => {
    const t = performance.now();
    const ch = new MessageChannel();
    ch.port1.onmessage = () => { P.poll.push([performance.now() - t, url]); };
    ch.port2.postMessage(0);
    return v;
  });
};
let last = performance.now();
const frame = (now) => { P.frames.push(now - last); last = now; requestAnimationFrame(frame); };
requestAnimationFrame(frame);
const idle = (d) => { P.idle += d.timeRemaining(); requestIdleCallback(idle); };
requestIdleCallback(idle);
const stats = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  const at = (q) => s[Math.min(s.length - 1, Math.floor(q * s.length))] ?? 0;
  const sum = s.reduce((a, b) => a + b, 0);
  return { n: s.length, mean: +(sum / Math.max(1, s.length)).toFixed(2), p50: +at(0.5).toFixed(2), p95: +at(0.95).toFixed(2), max: +(s.at(-1) ?? 0).toFixed(2) };
};
P.report = () => {
  const span = performance.now() - P.since;
  return {
    seconds: +(span / 1000).toFixed(1),
    push: stats(P.push.map((x) => x[0])),
    pushKB: stats(P.push.map((x) => x[1] / 1024)),
    poll: stats(P.poll.map((x) => x[0])),
    frame: stats(P.frames),
    longFrames: P.frames.filter((f) => f > 50).length,
    busyPct: +(100 * (1 - Math.min(1, P.idle / span))).toFixed(1),
  };
};
`;

const TYPES: Readonly<Record<string, string>> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2',
  '.jpg': 'image/jpeg',
  '.txt': 'text/plain; charset=utf-8',
};

/** The controller's security headers (crates/andaime-controller/src/panel.rs), so the preview
 * catches what its CSP would block. */
const HEADERS = {
  'content-security-policy':
    "default-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
  'x-content-type-options': 'nosniff',
  'referrer-policy': 'no-referrer',
  'x-frame-options': 'DENY',
  'cache-control': 'no-store',
};

function send(res: ServerResponse, status: number, type: string, body: string | Buffer): void {
  res.writeHead(status, { ...HEADERS, 'content-type': type });
  res.end(body);
}

const json = (res: ServerResponse, status: number, body: unknown): void => {
  send(res, status, 'application/json', JSON.stringify(body));
};

/** A file under `dir`, or `null` when the path leaves it or there is no such file. */
async function file(dir: string, rel: string): Promise<Buffer | null> {
  const root = resolve(dir);
  const path = resolve(root, rel);
  if (!path.startsWith(root + sep)) return null;
  try {
    return await readFile(path);
  } catch {
    return null;
  }
}

/** The demo answer to `GET /api/{what}[/{id}]`, or `undefined`. */
function demoAnswer(path: string, query: URLSearchParams): unknown {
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

async function handle(req: IncomingMessage, res: ServerResponse): Promise<void> {
  const url = new URL(req.url ?? '/', `http://${HOST}`);
  const path = url.pathname;
  const picture = /^\/api\/pictures\/([0-9a-f]{64}\.jpg)$/.exec(path)?.[1];
  const jpeg = picture === undefined ? null : await file(join(PANEL_DIR, 'demo', 'pictures'), picture);
  if (jpeg) {
    send(res, 200, TYPES['.jpg'] ?? '', jpeg);
    return;
  }
  if (path.startsWith('/api/')) {
    if (req.method !== 'GET') {
      json(res, 403, { error: 'The preview is read-only.' });
      return;
    }
    const body = url.searchParams.get('demo') === '1' ? demoAnswer(path, url.searchParams) : undefined;
    if (body === undefined) json(res, 404, { error: `No demo data for ${path}.` });
    else json(res, 200, body);
    return;
  }
  if (PERF && path === '/assets/perf-probe.js') {
    send(res, 200, TYPES['.js'] ?? '', PERF_PROBE);
    return;
  }
  if (path.startsWith('/assets/')) {
    const rel = path.slice('/assets/'.length);
    const body = rel === 'app.css' ? await file(PANEL_DIR, 'app.css') : await file(join(PANEL_DIR, 'dist'), rel);
    if (body) send(res, 200, TYPES[extname(path)] ?? 'application/octet-stream', body);
    else send(res, 404, TYPES['.txt'] ?? '', 'Not found');
    return;
  }
  if (path === '/favicon.svg') {
    send(res, 200, TYPES['.svg'] ?? '', (await file(PANEL_DIR, 'favicon.svg')) ?? '');
    return;
  }
  const page = path === '/login' ? 'login.html' : 'index.html';
  const html = (await file(PANEL_DIR, page))?.toString('utf8') ?? '';
  // The probe goes first: module scripts run in order, so it wraps the handlers before the panel adds them.
  const probe = '<script type="module" src="/assets/perf-probe.js"></script>\n<script type="module" src="/assets/app.js">';
  send(res, 200, TYPES['.html'] ?? '', PERF ? html.replace('<script type="module" src="/assets/app.js">', probe) : html);
}

// ---- WebSocket, as little as `/api/live` needs (RFC 6455: text frames, ping, close) ----------

function frame(text: string): Buffer {
  const payload = Buffer.from(text, 'utf8');
  const n = payload.length;
  const head = n < 126 ? Buffer.from([0x81, n]) : n < 65_536 ? Buffer.alloc(4) : Buffer.alloc(10);
  if (n >= 126 && n < 65_536) {
    head[0] = 0x81;
    head[1] = 126;
    head.writeUInt16BE(n, 2);
  } else if (n >= 65_536) {
    head[0] = 0x81;
    head[1] = 127;
    head.writeBigUInt64BE(BigInt(n), 2);
  }
  return Buffer.concat([head, payload]);
}

/** Splits client frames off `buf`; returns the texts and what is left. */
function readFrames(buf: Buffer): { readonly texts: string[]; readonly rest: Buffer; readonly closed: boolean } {
  const texts: string[] = [];
  let at = 0;
  for (;;) {
    if (buf.length - at < 2) break;
    const op = (buf[at] ?? 0) & 0x0f;
    let len = (buf[at + 1] ?? 0) & 0x7f;
    let p = at + 2;
    if (len === 126) {
      if (buf.length - p < 2) break;
      len = buf.readUInt16BE(p);
      p += 2;
    } else if (len === 127) {
      if (buf.length - p < 8) break;
      len = Number(buf.readBigUInt64BE(p));
      p += 8;
    }
    if (buf.length - p < 4 + len) break;
    const mask = buf.subarray(p, p + 4);
    const data = Buffer.from(buf.subarray(p + 4, p + 4 + len));
    for (let i = 0; i < data.length; i++) data[i] = (data[i] ?? 0) ^ (mask[i % 4] ?? 0);
    at = p + 4 + len;
    if (op === 0x8) return { texts, rest: Buffer.alloc(0), closed: true };
    if (op === 0x1) texts.push(data.toString('utf8'));
  }
  return { texts, rest: buf.subarray(at), closed: false };
}

/** The page a `watch` message names, or `null` for anything else. */
function watchedPage(text: string): { readonly page: string; readonly detail: string | null } | null {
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
function answers(w: { readonly page: string; readonly detail: string | null }): string[] {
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
function windowAnswer(text: string): string | null {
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
function churned(tick: number): string {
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

function upgrade(req: IncomingMessage, socket: Duplex): void {
  const url = new URL(req.url ?? '/', `http://${HOST}`);
  const key = req.headers['sec-websocket-key'];
  if (url.pathname !== '/api/live' || url.searchParams.get('demo') !== '1' || typeof key !== 'string') {
    socket.end('HTTP/1.1 404 Not Found\r\n\r\n');
    return;
  }
  const accept = createHash('sha1').update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
  socket.write(
    `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
  );
  socket.write(frame(JSON.stringify({ type: 'overview', data: LOAD ? loadOverview() : DEMO })));
  let buf: Buffer = Buffer.alloc(0);
  let page = '';
  let tick = 0;
  let allSent = allNow;
  // As a busy controller pushes: the overview, and the watched page's list, every 500 ms; on "All
  // work" what changed there, every second.
  const pushLoad = (): void => {
    if (page === 'all') {
      if (++tick % 2 === 0) return;
      socket.write(frame(JSON.stringify({ type: 'all_changes', data: allChanges(allSent) })));
      allSent = allNow;
      return;
    }
    socket.write(frame(JSON.stringify({ type: 'overview', data: loadOverview() })));
    if (page === 'agents') socket.write(frame(JSON.stringify({ type: 'agents', data: loadAgents() })));
    if (page === 'tasks') socket.write(frame(JSON.stringify({ type: 'tasks', data: loadTasks() })));
  };
  const timer = CHURN
    ? setInterval(() => {
        if (page === 'agents') socket.write(frame(churned(++tick)));
      }, 250)
    : LOAD
      ? setInterval(pushLoad, 500)
      : null;
  socket.on('data', (chunk: Buffer) => {
    const r = readFrames(Buffer.concat([buf, chunk]));
    buf = r.rest;
    for (const t of r.texts) {
      const w = watchedPage(t);
      const shown = w ? null : windowAnswer(t);
      if (shown !== null) socket.write(frame(shown));
      if (!w) continue;
      page = w.page;
      allSent = allNow;
      for (const a of answers(w)) socket.write(frame(a));
    }
    if (r.closed) socket.end(Buffer.from([0x88, 0]));
  });
  socket.on('close', () => {
    if (timer) clearInterval(timer);
  });
  socket.on('error', () => {
    socket.destroy();
  });
}

const server = createServer((req, res) => {
  handle(req, res).catch((e: unknown) => {
    send(res, 500, TYPES['.txt'] ?? '', String(e));
  });
});
server.on('upgrade', upgrade);
server.listen(PORT, HOST, () => {
  console.log(`Panel preview (demo data) on http://${HOST}:${PORT}/?demo`);
});
