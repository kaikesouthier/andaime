// "All work": what the page of every project at once says, from the live `all` data. The controller
// sends the whole once and then only what changed; `mergeAll` puts it together. Pure, for tests.

import { fmtAgo, fmtCount, plural } from './format.ts';
import { frameFromMesh } from './mesh-model.ts';
import type { Frame, Neuron } from './mesh-model.ts';
import { oneLine } from './pops.ts';
import type { Pop, PopTone } from './pops.ts';
import type { AgentState, AllAgent, AllChanges, AllHead, AllPage, AllProject, AllWorker } from './types.ts';
import type { Told } from './views/mesh-tip.ts';

// ---- The data ----------------------------------------------------------------------------------

const byId = (a: { readonly id: string }, b: { readonly id: string }): number => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

function mergeAgents(before: readonly AllAgent[], changed: readonly AllAgent[] | undefined, gone: readonly string[] | undefined): readonly AllAgent[] {
  if (changed === undefined && gone === undefined) return before;
  const all = new Map(before.map((a) => [a.id, a]));
  for (const a of changed ?? []) all.set(a.id, a);
  for (const id of gone ?? []) all.delete(id);
  return [...all.values()];
}

/** `page` after `changes`. What did not change stays the same object. */
export function mergeAll(page: AllPage, changes: AllChanges): AllPage {
  const all = new Map(page.projects.map((p) => [p.id, p]));
  for (const id of changes.removed) all.delete(id);
  for (const c of changes.projects) {
    const was = all.get(c.id);
    const head = c.head ?? was?.head;
    if (!head) continue;
    all.set(c.id, { id: c.id, head, desk: c.desk ?? was?.desk ?? { cards: [], asks: [] }, agents: mergeAgents(was?.agents ?? [], c.agents, c.gone) });
  }
  return { projects: [...all.values()].sort(byId), workers: changes.workers ?? page.workers, numbers: changes.numbers ?? page.numbers };
}

// ---- A project ---------------------------------------------------------------------------------

/** Whether its agents can work now: a project that is paused, archived, done or failed rests. */
export function runs(head: AllHead): boolean {
  return head.status === 'running' || head.status === 'starting';
}

/** How many things wait for the owner's answer. */
export function needsOf(p: AllProject): number {
  return p.desk.cards.length + p.desk.asks.length;
}

/** A state in a word, for a project that rests; empty for one that runs. */
export function restWord(head: AllHead): string {
  switch (head.status) {
    case 'running':
    case 'starting':
      return '';
    case 'error':
      return 'not running';
    case 'created':
      return 'not started';
    default:
      return head.status;
  }
}

/** "12 of 27 goals work"; empty while there is no list of goals. */
export function goalsText(head: AllHead): string {
  const g = head.goals;
  return g === null || g.total === 0 ? '' : `${fmtCount(g.works)} of ${plural(g.total, 'goal')} ${g.total === 1 ? 'works' : 'work'}`;
}

export type LineTone = 'go' | 'rest' | 'wait' | 'bad' | 'done';

/** What a project's row says beside its numbers. */
export interface RowLine {
  readonly tone: LineTone;
  /** What it is about, in a word or two: "Landed 12 min ago". */
  readonly head: string;
  readonly text: string;
}

/** What landed last in the project, or why nothing does. */
export function rowLine(p: AllProject, now: number): RowLine {
  const { head } = p;
  switch (head.status) {
    case 'error':
      return { tone: 'bad', head: 'Could not start', text: oneLine(head.error ?? '') };
    case 'archived':
      return { tone: 'rest', head: 'Archived', text: '' };
    case 'created':
      return { tone: 'rest', head: 'Not started yet', text: '' };
    case 'paused':
      return { tone: 'rest', head: 'Paused', text: '' };
    case 'done':
      return { tone: 'done', head: 'Done', text: '' };
    default:
      break;
  }
  if (head.working === 0 && needsOf(p) > 0) return { tone: 'wait', head: 'Waits for you', text: '' };
  if (head.working === 0 && head.why !== '') return { tone: 'rest', head: 'Nobody at work', text: head.why };
  const tone = head.working > 0 ? 'go' : 'rest';
  const landed = head.news;
  if (landed) return { tone, head: `Landed ${fmtAgo(Math.max(0, now - landed.at))}`, text: oneLine(landed.title) };
  return { tone, head: head.working > 0 ? 'Nothing landed yet' : 'Nobody at work', text: '' };
}

// ---- The page ----------------------------------------------------------------------------------

/** "96 agents at work in 5 projects". */
export function headline(page: AllPage): string {
  const at = page.projects.filter((p) => p.head.working > 0);
  const agents = at.reduce((sum, p) => sum + p.head.working, 0);
  if (page.projects.length === 0) return 'No projects yet';
  return agents === 0 ? 'Nobody is at work right now' : `${plural(agents, 'agent')} at work in ${plural(at.length, 'project')}`;
}

export function doneToday(page: AllPage): number {
  return page.projects.reduce((sum, p) => sum + p.head.done_today, 0);
}

/** "3 things need you"; empty when nothing does. */
export function needsLine(page: AllPage): string {
  const n = page.projects.reduce((sum, p) => sum + needsOf(p), 0);
  return n === 0 ? '' : `${plural(n, 'thing')} ${n === 1 ? 'needs' : 'need'} you`;
}

/** 0: needs the owner, 1: at work, 2: nobody at work, 3: rests, 4: archived. */
function rank(p: AllProject): number {
  if (p.head.status === 'archived') return 4;
  if (needsOf(p) > 0 || p.head.status === 'error') return 0;
  if (!runs(p.head)) return 3;
  return p.head.working > 0 ? 1 : 2;
}

/** How long rows of the same kind keep their places though the numbers move. */
const SETTLED_MS = 30_000;

/**
 * The order of the rows: what needs the owner first, then the busiest. Rows do not trade places
 * with every number: only when a project's kind changes, or after a while; and not at all while
 * someone points at them (`held`), unless a project comes or goes.
 */
export class RowOrder {
  #ids: readonly string[] = [];
  #ranks = new Map<string, number>();
  #at = -Infinity;

  sort(projects: readonly AllProject[], now: number, held = false): readonly AllProject[] {
    const all = new Map(projects.map((p) => [p.id, p]));
    const same = all.size === this.#ids.length && this.#ids.every((id) => all.has(id));
    const kept = same && (held || (now - this.#at < SETTLED_MS && projects.every((p) => this.#ranks.get(p.id) === rank(p))));
    if (!kept) {
      const sorted = [...projects].sort((a, b) => rank(a) - rank(b) || b.head.working - a.head.working || a.head.name.localeCompare(b.head.name));
      this.#ids = sorted.map((p) => p.id);
      this.#ranks = new Map(projects.map((p) => [p.id, rank(p)]));
      this.#at = now;
    }
    return this.#ids.flatMap((id) => all.get(id) ?? []);
  }
}

// ---- The mesh ----------------------------------------------------------------------------------

/** The bands' order: it stays, but for those that rest, which stand below the others. */
export function bandOrder(projects: readonly AllProject[]): readonly AllProject[] {
  return [...projects].sort((a, b) => Number(!runs(a.head)) - Number(!runs(b.head)) || byId(a, b));
}

/** Under a project's name in the mesh: "34 of 44", or why it rests. */
export function bandCount(p: AllProject): string {
  const rest = restWord(p.head);
  return rest !== '' ? rest : `${fmtCount(p.head.working)} of ${fmtCount(p.head.total)}`;
}

/**
 * An agent's state as the mesh shows it. One between two steps of its task counts as at work, as it
 * does in the project's number: it is about to ask for a model. In a project that rests nobody works.
 */
function shownState(p: AllProject, a: AllAgent): AgentState {
  if (!runs(p.head)) return 'idle';
  return a.state === 'idle' && a.task !== null ? 'queued' : a.state;
}

/** The agents of all projects as one frame: a band is a project, and one that rests has quiet agents. */
export function allFrame(projects: readonly AllProject[], workers: readonly AllWorker[]): Frame {
  return frameFromMesh(projects, {
    agents: projects.flatMap((p) => p.agents.map((a) => ({ id: a.id, cluster_id: p.id, state: shownState(p, a), worker: a.worker, task: a.task }))),
    workers: workers.map((w) => w.id),
  });
}

/** How busy each worker is: as it says, or, where only own projects show, by their agents' commands. */
export function loads(frame: Frame, workers: readonly AllWorker[]): ReadonlyMap<string, { readonly running: number; readonly slots: number | null; readonly state: string }> {
  if (workers.length > 0) return new Map(workers.map((w) => [w.id, w]));
  const own = new Map<string, number>();
  for (const n of frame.neurons) if (n.state === 'w' && n.worker !== null) own.set(n.worker, (own.get(n.worker) ?? 0) + 1);
  return new Map(frame.workers.map((id) => [id, { running: own.get(id) ?? 0, slots: null, state: 'online' }]));
}

/** An agent's name without its project's: "bakery_builder-07" is "builder-07". */
export function plainName(id: string): string {
  return id.slice(id.lastIndexOf('_') + 1);
}

const STATE_WORDS: Readonly<Record<AgentState, readonly [cls: string, words: string]>> = {
  thinking: ['lg-t', 'Thinking'],
  tool: ['lg-w', 'On a tool'],
  queued: ['lg-q', 'Waiting for a model'],
  paused: ['lg-p', 'Paused'],
  idle: ['lg-i', 'Free'],
  stopped: ['lg-i', 'Stopped'],
};

/** Who a dot is: an agent or the overseer of `p`. */
export function tellAgent(p: AllProject, id: string): Told | null {
  const boss = p.head.overseer?.id === id ? p.head.overseer : null;
  const a = p.agents.find((x) => x.id === id);
  if (!boss && !a) return null;
  const rest = restWord(p.head);
  const [tone, state] = rest !== '' ? ['lg-i', `Rests: the project is ${rest}`] : STATE_WORDS[boss?.state ?? (a ? shownState(p, a) : 'idle')];
  const text = !a || a.task === null ? '' : a.title === '' ? a.task : `${a.task} · ${oneLine(a.title)}`;
  return { name: boss ? 'Overseer' : plainName(id), of: p.head.name, tone, state, text };
}

/** What a worker is at. `running`: commands of whoever's. */
export function tellWorker(id: string, w: { readonly running: number; readonly slots: number | null; readonly state: string }): Told {
  const n = w.slots === null ? plural(w.running, 'command') : `${fmtCount(w.running)} of ${plural(w.slots, 'command')}`;
  const state = w.state === 'offline' ? 'Offline' : `${n} running`;
  return { name: id, of: 'worker', tone: w.state === 'offline' || w.running === 0 ? 'lg-i' : 'lg-w', state, text: w.state === 'draining' ? 'It takes no new work' : '' };
}

/** What bursts between two frames: green for a finished task, red for an agent that was paused. */
export function frameBursts(before: ReadonlyMap<string, Neuron>, after: readonly Neuron[]): { readonly agent: string; readonly tone: PopTone }[] {
  return after.flatMap((n): { readonly agent: string; readonly tone: PopTone }[] => {
    const was = before.get(n.id);
    if (!was || was.state === 'i') return [];
    if (n.state === 'p') return was.state === 'p' ? [] : [{ agent: n.id, tone: 'bad' }];
    return was.task !== null && was.task !== n.task ? [{ agent: n.id, tone: 'good' }] : [];
  });
}

// ---- What pops ---------------------------------------------------------------------------------

/** Turns each `all` into the pops since the one before: what landed, and a project that failed. */
export class AllPops {
  #last: AllPage | null = null;
  /** What had landed in each project when the page was last seen; null while it is. */
  #left: ReadonlyMap<string, number> | null = null;

  /** The next data only sets the baseline. */
  reset(): void {
    this.#last = null;
    this.#left = null;
  }

  observe(page: AllPage, seen: boolean): Pop[] {
    const before = this.#last;
    this.#last = page;
    if (!before) return [];
    if (!seen) {
      this.#left ??= new Map(before.projects.map((p) => [p.id, p.head.done_today]));
      return [];
    }
    const left = this.#left;
    this.#left = null;
    if (left) return awayPop(left, page);
    const was = new Map(before.projects.map((p) => [p.id, p.head]));
    return page.projects.flatMap((p) => popOf(p, was.get(p.id)));
  }
}

const target = (project: string, page: string): Pop['target'] => ({ kind: 'page', path: `/p/${encodeURIComponent(project)}/${page}`, params: {} });

function popOf({ id, head }: AllProject, was: AllHead | undefined): Pop[] {
  if (!was) return [];
  if (head.status === 'error' && was.status !== 'error') {
    return [{ key: `project:${id}`, tone: 'bad', title: `${head.name} could not start`, detail: oneLine(head.error ?? ''), agent: null, target: target(id, '') }];
  }
  if (!head.news || head.news.at <= (was.news?.at ?? 0)) return [];
  return [{ key: `landed:${id}:${String(head.news.at)}`, tone: 'good', title: head.name, detail: oneLine(head.news.title), agent: null, target: target(id, 'tasks') }];
}

/** All that landed while nobody looked, as one pop. */
function awayPop(left: ReadonlyMap<string, number>, page: AllPage): Pop[] {
  // After midnight the day's count starts anew.
  const landed = page.projects.map((p) => Math.max(0, p.head.done_today - (left.get(p.id) ?? p.head.done_today))).filter((n) => n > 0);
  const n = landed.reduce((a, b) => a + b, 0);
  if (n === 0) return [];
  return [
    {
      key: 'away',
      tone: 'good',
      title: 'While you were away',
      detail: `${plural(n, 'task')} finished in ${plural(landed.length, 'project')}`,
      agent: null,
      target: { kind: 'page', path: '/all', params: {} },
    },
  ];
}
