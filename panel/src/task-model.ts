// What the Tasks and merge gate page shows, computed from the controller's data: the header's
// counts, the default selection, the graph's colors, the scheduler queue and the merge gate's
// cells. Pure, for tests.

import { fmtCount, fmtNum, ordinal, plural } from './format.ts';
import type { CheckState, GateRow, QueueEntry, QueuePool, RequestRate, TaskCounts, TaskPriority, TaskRow, TaskState } from './types.ts';

/** Above this many tasks the graph shows one cluster at a time. */
export const GRAPH_LIMIT = 40;

export const TASK_STATE_LABEL: Readonly<Record<TaskState, string>> = {
  waiting: 'Waiting',
  ready: 'Ready',
  running: 'Running',
  gate: 'At the merge gate',
  sent_back: 'Sent back',
  paused: 'Paused',
  merged: 'Done',
};

/** How a state is drawn: the graph legend's colors. */
export type Tone = 'done' | 'run' | 'gate' | 'ready' | 'wait' | 'hold';

export const TONE: Readonly<Record<TaskState, Tone>> = {
  merged: 'done',
  running: 'run',
  gate: 'gate',
  ready: 'ready',
  waiting: 'wait',
  paused: 'hold',
  sent_back: 'hold',
};

export const PRIORITY_LABEL: Readonly<Record<TaskPriority, string>> = {
  control: 'P0 control',
  path: 'P1 path',
  normal: 'P2',
  improve: 'P3 improve',
};

/** The priority one step up, or `null` at the top a task can have (the control lane is the center's). */
export function raised(p: TaskPriority): TaskPriority | null {
  if (p === 'improve') return 'normal';
  if (p === 'normal') return 'path';
  return null;
}

export function tasksLead(c: TaskCounts): string {
  const base = 'Every task has an owner, a contract it must keep and a done-test that proves it.';
  if (c.total <= 0) return `${base} No tasks yet: the plan master writes them in Discover.`;
  const held = c.held > 0 ? `, ${fmtCount(c.held)} paused or sent back` : '';
  return (
    `${base} ${plural(c.total, 'task')}: ${fmtCount(c.merged)} done, ${fmtCount(c.running)} running, ` +
    `${fmtCount(c.ready)} ready, ${fmtCount(c.gate)} at the merge gate, ${fmtCount(c.waiting)} waiting on others${held}.`
  );
}

const ATTENTION: readonly TaskState[] = ['paused', 'sent_back', 'gate', 'running', 'ready', 'waiting', 'merged'];

/** The task shown when none is picked: the first that most needs the owner (paused, then sent back, …). */
export function defaultTask(tasks: readonly TaskRow[]): string | null {
  for (const state of ATTENTION) {
    const t = tasks.find((x) => x.state === state);
    if (t) return t.id;
  }
  return null;
}

/** The clusters in the graph, by name. */
export function graphClusters(tasks: readonly TaskRow[]): readonly string[] {
  return [...new Set(tasks.map((t) => t.cluster))].sort((a, b) => a.localeCompare(b));
}

/** How a node reads to a screen reader: the edges are drawn, so the dependencies are said. */
export function taskLabel(t: TaskRow): string {
  const deps = t.deps.length > 0 ? `, depends on ${t.deps.join(', ')}` : '';
  return `${t.id} · ${t.cluster_short} ${t.title}, ${TASK_STATE_LABEL[t.state].toLowerCase()}${deps}`;
}

export interface QueueView {
  /** The next turns, in pool order and each pool's serving order. */
  readonly entries: readonly QueueEntry[];
  readonly total: number;
}

export function queueView(pools: readonly QueuePool[], shown = 5): QueueView {
  const all = pools.flatMap((p) => p.waiting);
  return { entries: all.slice(0, shown), total: all.length };
}

/** "builder-40 · T-224 unblocks 3" */
export function queueText(e: QueueEntry): string {
  return `${e.agent} · ${e.what}${e.unblocks > 0 ? ` unblocks ${fmtCount(e.unblocks)}` : ''}`;
}

/** What holds the queue back, or `null` when nothing is waiting. */
export function whyWaiting(rate: RequestRate | null, pools: readonly QueuePool[]): string | null {
  if (rate !== null) return `Why waiting: request rate on ${rate.provider} (${fmtNum(rate.rps)} of ${fmtNum(rate.max_rps)} req/s)`;
  const full = pools.find((p) => p.waiting.length > 0 && p.in_use >= p.total);
  return full ? `Why waiting: all ${plural(full.total, 'stream')} on ${full.pool} are in use` : null;
}

export type Cell = 'ok' | 'no' | 'run' | 'wait';

export const CHECK_CELL: Readonly<Record<CheckState, Cell>> = {
  pass: 'ok',
  fail: 'no',
  running: 'run',
  waiting: 'wait',
  skipped: 'wait',
  queued: 'wait',
};

/** The Result cell: its text and color. */
export function gateResult(row: GateRow, clock: (at: number) => string): { readonly text: string; readonly cell: Cell } {
  switch (row.result) {
    case 'merged':
      return { text: row.at === null ? 'Merged' : `Merged ${clock(row.at)}`, cell: 'ok' };
    case 'checking':
      return { text: 'Checking', cell: 'run' };
    case 'sent_back':
      return { text: row.at === null ? 'Sent back' : `Sent back ${clock(row.at)}`, cell: 'no' };
    case 'queued':
      return { text: row.position === null ? 'Queued' : `${ordinal(row.position)} in line`, cell: 'wait' };
  }
}
