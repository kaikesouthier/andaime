// Pops: what just happened, for the toasts in the corner and the mesh's bursts. Derived from two
// overviews in a row: the controller's new events (`Overview.recent`: a task merged, sent back or
// held, an agent paused by the watchdogs, a worker gone), the agents' and workers' changes
// (`Overview.mesh`: an agent finished its task, was paused or stopped), and the outcomes
// (`Overview.outcomes`: a step turned green, an outcome started to work). The first overview, and
// the first after a reconnect, only set the baseline: what happened before is not news. What happens
// while nobody sees the panel makes one pop when it is seen again, however much it was.

import { fmtCount, plural } from './format.ts';
import { findPage, pageUrl } from './routes.ts';
import type { MeshAgent, Outcomes, Overview, RecentEvent } from './types.ts';

/** good: finished or merged; bad: stopped, paused, failed, sent back, offline; info: news. */
export type PopTone = 'good' | 'bad' | 'info';

/** What clicking a pop opens: an agent's or a worker's window, or a page of the panel. */
export type PopTarget =
  | { readonly kind: 'agent' | 'worker'; readonly id: string }
  | { readonly kind: 'page'; readonly path: string; readonly params: Readonly<Record<string, string>> };

/** What just began to work, for the burst on the "What works" card. */
export interface OutcomePop {
  /** "A1" */
  readonly id: string;
  /** The steps that turned green, by index. */
  readonly steps: readonly number[];
  /** The whole outcome works now. */
  readonly works: boolean;
}

export interface Pop {
  /** A newer pop with the same key replaces the older one: "agent:builder-03", "task:T-074". */
  readonly key: string;
  readonly tone: PopTone;
  /** "T-074 merged · builder-01" */
  readonly title: string;
  /** One line, cut; may be empty. */
  readonly detail: string;
  /** The mesh's agent to burst, if any. */
  readonly agent: string | null;
  readonly target: PopTarget;
  readonly outcome?: OutcomePop;
}

/** A batch of pops, numbered so a view handles each batch once. */
export interface PopBatch {
  readonly seq: number;
  readonly list: readonly Pop[];
}

const DETAIL_MAX = 140;
const HELD: ReadonlySet<string> = new Set(['paused', 'stopped']);

/** The first line of `text`, cut to `max` characters. */
export function oneLine(text: string, max = DETAIL_MAX): string {
  const line = (text.split(/\r?\n/, 1)[0] ?? '').trim();
  return line.length > max ? `${line.slice(0, max - 1).trimEnd()}…` : line;
}

/** The href of a pop's page, keeping `?demo`. */
export function popHref(t: Extract<PopTarget, { kind: 'page' }>, demo: boolean): string {
  return pageUrl(t.path, demo, t.params);
}

/** An event's link ("tasks", "/fleet", "overview", "") as a panel page's path; the Overview if none. */
function linkPath(link: string): string {
  return findPage(link.startsWith('/') ? link : `/${link}`)?.path ?? '/';
}

/** How an event pops, or null when it does not: routine events stay in the lists. */
export function eventTone(e: RecentEvent): PopTone | null {
  // A tool call that failed is routine: its agent reads the error and goes on.
  if (e.kind === 'exec') return null;
  if (e.kind === 'gate') return e.level === 'info' ? 'good' : 'bad';
  if (e.level === 'bad' || e.level === 'warn') return 'bad';
  if (e.level !== 'info') return null;
  if (e.kind === 'run') return 'good';
  if (e.kind === 'plan') return 'info';
  return null;
}

/** The agent that has `task`, in the newer agents first. */
function ownerOf(task: string, ...lists: readonly (ReadonlyMap<string, MeshAgent> | null)[]): string | null {
  for (const list of lists) {
    if (!list) continue;
    for (const a of list.values()) if (a.task === task) return a.id;
  }
  return null;
}

/** An event as a pop, or null when it does not pop. */
export function popOfEvent(
  e: RecentEvent,
  agents: ReadonlyMap<string, MeshAgent> | null,
  before: ReadonlyMap<string, MeshAgent> | null,
): Pop | null {
  const tone = eventTone(e);
  if (tone === null) return null;
  const detail = oneLine(e.detail);
  if (e.kind === 'gate' && e.subject !== '') {
    const owner = ownerOf(e.subject, before, agents);
    return {
      key: `task:${e.subject}`,
      tone,
      title: owner && tone === 'good' ? `${oneLine(e.title)} · ${owner}` : oneLine(e.title),
      detail,
      agent: owner,
      target: { kind: 'page', path: '/tasks', params: { task: e.subject } },
    };
  }
  if ((e.kind === 'watch' || e.kind === 'agent') && e.subject !== '') {
    return {
      key: `agent:${e.subject}`,
      tone,
      title: oneLine(e.title),
      detail,
      agent: agents?.has(e.subject) === true ? e.subject : null,
      target: { kind: 'agent', id: e.subject },
    };
  }
  if (e.kind === 'worker' && e.subject !== '') {
    return { key: `worker:${e.subject}`, tone, title: oneLine(e.title), detail, agent: null, target: { kind: 'worker', id: e.subject } };
  }
  return { key: `event:${e.id}`, tone, title: oneLine(e.title), detail, agent: null, target: { kind: 'page', path: linkPath(e.link), params: {} } };
}

/** The agents' and workers' changes between two meshes, as pops. */
export function meshPops(
  before: ReadonlyMap<string, MeshAgent>,
  agents: ReadonlyMap<string, MeshAgent>,
  workersBefore: ReadonlySet<string>,
  workers: ReadonlySet<string>,
): Pop[] {
  const out: Pop[] = [];
  for (const a of agents.values()) {
    const was = before.get(a.id);
    if (!was) continue;
    const target: PopTarget = { kind: 'agent', id: a.id };
    if (HELD.has(a.state) && a.state !== was.state) {
      out.push({ key: `agent:${a.id}`, tone: 'bad', title: `${a.id} ${a.state}`, detail: oneLine(a.reason ?? ''), agent: a.id, target });
    } else if (!HELD.has(a.state) && was.task !== null && was.task !== a.task) {
      out.push({ key: `agent:${a.id}`, tone: 'good', title: `${a.id} finished ${was.task}`, detail: '', agent: a.id, target });
    }
  }
  for (const w of workersBefore) {
    if (workers.has(w)) continue;
    out.push({ key: `worker:${w}`, tone: 'bad', title: `Worker ${w} went offline`, detail: '', agent: null, target: { kind: 'worker', id: w } });
  }
  return out;
}

/** What an outcome had when last seen: whether it worked, and how each step last went. */
export interface Proven {
  readonly works: boolean;
  /** By step: its place and its words, as a rewritten list starts over. */
  readonly steps: ReadonlyMap<string, boolean>;
}

const stepKey = (i: number, says: string): string => `${String(i)} ${says}`;

/**
 * What the outcomes have now. A step the last run did not reach keeps how it went before, so it is
 * no news when the next run gets there again.
 */
export function provenBy(o: Outcomes | undefined, before: ReadonlyMap<string, Proven>): ReadonlyMap<string, Proven> {
  const out = new Map<string, Proven>();
  for (const { id, state, steps } of o?.list ?? []) {
    const was = before.get(id)?.steps;
    const now = new Map<string, boolean>();
    steps.forEach((s, i) => {
      const key = stepKey(i, s.says);
      const ok = s.ok ?? was?.get(key);
      if (ok !== undefined) now.set(key, ok);
    });
    out.set(id, { works: state === 'works', steps: now });
  }
  return out;
}

/** The outcomes that started to work and the steps that turned green since `before`, one pop each. */
export function outcomePops(before: ReadonlyMap<string, Proven>, o: Outcomes | undefined): Pop[] {
  const out: Pop[] = [];
  for (const { id, says, state, steps } of o?.list ?? []) {
    const was = before.get(id);
    if (!was) continue;
    const fresh = steps.flatMap((s, i) => (s.ok === true && was.steps.get(stepKey(i, s.says)) !== true ? [i] : []));
    const works = state === 'works' && !was.works;
    const first = fresh[0];
    if (!works && first === undefined) continue;
    const pop = { key: `outcome:${id}`, tone: 'good', agent: null, target: { kind: 'page', path: '/', params: {} }, outcome: { id, steps: fresh, works } } as const;
    if (works || first === undefined) out.push({ ...pop, title: 'Works now', detail: oneLine(says) });
    else if (fresh.length > 1) out.push({ ...pop, title: `${fmtCount(fresh.length)} more steps work now`, detail: oneLine(says) });
    else out.push({ ...pop, title: `Step ${fmtCount(first + 1)} of ${fmtCount(steps.length)} works now`, detail: oneLine(steps[first]?.says ?? '') });
  }
  return out;
}

/** What the gate did today, by the last overview. */
interface Tally {
  readonly run: string;
  readonly merged: number;
  readonly sentBack: number;
}

/** What the gate did between two overviews, as one pop; none after midnight, when it counts anew. */
function awayPops(left: Tally, now: Tally): Pop[] {
  const merged = now.merged - left.merged;
  const sentBack = now.sentBack - left.sentBack;
  if (now.run !== left.run || merged < 0 || sentBack < 0 || merged + sentBack === 0) return [];
  const parts = [...(merged > 0 ? [`${plural(merged, 'task')} merged`] : []), ...(sentBack > 0 ? [`${fmtCount(sentBack)} sent back`] : [])];
  return [
    { key: 'away', tone: merged > 0 ? 'good' : 'info', title: 'While you were away', detail: parts.join(', '), agent: null, target: { kind: 'page', path: '/tasks', params: {} } },
  ];
}

/** Turns each overview into the pops since the one before. */
export class PopWatch {
  #agents: ReadonlyMap<string, MeshAgent> | null = null;
  #workers: ReadonlySet<string> | null = null;
  #proven: ReadonlyMap<string, Proven> = new Map();
  /** The newest event seen. */
  #event = -1;
  #fresh = true;
  #tally: Tally | null = null;
  /** The tally when the panel was last seen; `null` while it is. */
  #left: Tally | null = null;

  /** The next overview only sets the baseline: after a reconnect, what was missed is not news. */
  reset(): void {
    this.#fresh = true;
  }

  /** Nobody sees the panel from now on, though no overview may come to say so. */
  leave(): void {
    this.#left ??= this.#tally;
  }

  /** The pops to show for `o`: none while nobody sees the panel (`seen`), then one for all of it. */
  observe(o: Overview, seen = true): Pop[] {
    if (!seen) this.leave();
    const left = this.#left;
    const now = { run: `${o.project.name} ${String(o.project.run)}`, merged: o.gate.merged, sentBack: o.gate.sent_back };
    this.#tally = now;
    const news = this.#news(o);
    if (!seen) return [];
    this.#left = null;
    return left === null ? news : awayPops(left, now);
  }

  #news(o: Overview): Pop[] {
    const fresh = this.#fresh;
    this.#fresh = false;
    const before = this.#agents;
    const workersBefore = this.#workers;
    const agents = o.mesh ? new Map(o.mesh.agents.map((a) => [a.id, a])) : null;
    this.#agents = agents;
    this.#workers = o.mesh ? new Set(o.mesh.workers) : null;
    const recent = o.recent ?? [];
    const since = this.#event;
    const newest = recent.reduce((m, e) => Math.max(m, e.id), -1);
    this.#event = fresh ? newest : Math.max(since, newest);
    const provenBefore = fresh ? new Map<string, Proven>() : this.#proven;
    this.#proven = provenBy(o.outcomes, provenBefore);
    // The sample run has no events of its own: the panel makes some up (`demoPop`).
    if (fresh || o.demo) return [];

    const pops = new Map<string, Pop>();
    if (before && agents && workersBefore && this.#workers) {
      for (const p of meshPops(before, agents, workersBefore, this.#workers)) pops.set(p.key, p);
    }
    // Oldest first; an event replaces a change of the same agent or worker, as it says why.
    const fresher = recent.filter((e) => e.id > since).sort((a, b) => a.id - b.id);
    for (const e of fresher) {
      const p = popOfEvent(e, agents, before);
      if (!p) continue;
      pops.delete(p.key);
      pops.set(p.key, p);
    }
    for (const p of outcomePops(provenBefore, o.outcomes)) pops.set(p.key, p);
    return [...pops.values()];
  }
}

/** The sample run's made-up pops, in turn, on the simulated mesh's agents (`MeshSim`). */
export function demoPop(n: number, agents: readonly string[], workers: readonly string[]): Pop {
  const pick = (k: number): string => agents[(n * 7 + k * 13) % Math.max(1, agents.length)] ?? 'builder-01';
  const agent = pick(0);
  const task = `T-${String(140 + n)}`;
  const page = (path: string, params: Record<string, string> = {}): PopTarget => ({ kind: 'page', path, params });
  const win: PopTarget = { kind: 'agent', id: agent };
  switch (n % 7) {
    case 0:
      return { key: `task:${task}`, tone: 'good', title: `${task} merged · ${agent}`, detail: 'Checkout: apply a coupon code at payment', agent, target: page('/tasks', { task }) };
    case 1:
      return { key: `agent:${agent}`, tone: 'bad', title: `${agent} paused by the watchdogs`, detail: 'Loops: the same tool call 6 times in a row. Two of three watchdogs voted to pause.', agent, target: win };
    case 2:
      return { key: `agent:${agent}`, tone: 'good', title: `${agent} finished ${task}`, detail: '', agent, target: win };
    case 3:
      return { key: `task:${task}`, tone: 'bad', title: `${task} sent back by the gate`, detail: 'Unit: 2 tests failed in cart::totals (expected 41.90, got 41.89)', agent, target: page('/tasks', { task }) };
    case 4:
      return { key: `event:demo-${String(n)}`, tone: 'info', title: 'The plan master finished a plan', detail: '12 new tasks: the billing pages and the invoice e-mails.', agent: null, target: page('/') };
    case 5: {
      const w = workers[n % Math.max(1, workers.length)] ?? 'w-03';
      return { key: `worker:${w}`, tone: 'bad', title: `Worker ${w} went offline`, detail: `${w} closed its control channel or stopped answering.`, agent: null, target: { kind: 'worker', id: w } };
    }
    default:
      return { key: `agent:${agent}`, tone: 'bad', title: `${agent} stopped`, detail: 'the session failed: the provider refused 5 turns in a row', agent, target: win };
  }
}
