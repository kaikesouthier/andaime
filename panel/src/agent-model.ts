// What the Agents page shows, computed from the controller's data: the filters, the search, the
// default selection and the detail's sentences. Pure, for tests.

import { fmtCount, fmtK, pct, plural } from './format.ts';
import type { AgentCounts, AgentDetail, AgentRow, AgentState, AgentsPage, BadTurns, LastCall } from './types.ts';

export type AgentFilter = 'all' | 'thinking' | 'tool' | 'queued' | 'paused' | 'idle';

export const STATE_LABEL: Readonly<Record<AgentState, string>> = {
  thinking: 'thinking',
  tool: 'on a tool',
  queued: 'queued',
  paused: 'paused',
  idle: 'idle',
  stopped: 'stopped',
};

export interface FilterPill {
  readonly id: AgentFilter;
  readonly label: string;
  readonly n: number;
}

/** The filter pills with their counts; Idle only when some agents are idle. */
export function filterPills(c: AgentCounts): readonly FilterPill[] {
  const pills: FilterPill[] = [
    { id: 'all', label: 'All', n: c.all },
    { id: 'thinking', label: 'Thinking', n: c.thinking },
    { id: 'tool', label: 'On a tool', n: c.tool },
    { id: 'queued', label: 'Queued', n: c.queued },
    { id: 'paused', label: 'Paused', n: c.paused },
  ];
  if (c.idle > 0) pills.push({ id: 'idle', label: 'Idle', n: c.idle });
  return pills;
}

/** The agents in a state (or all), whose id, role, cluster, task or worker contains the query. */
export function filterAgents(agents: readonly AgentRow[], filter: AgentFilter, query: string): readonly AgentRow[] {
  const q = query.trim().toLowerCase();
  if (filter === 'all' && q === '') return agents;
  return agents.filter(
    (a) =>
      (filter === 'all' || a.state === filter) &&
      (q === '' || [a.id, a.role, a.cluster, a.task ?? '', a.worker ?? ''].some((v) => v.toLowerCase().includes(q))),
  );
}

/** The agent shown when none is picked: the first paused one, as it is likely to need the owner. */
export function defaultAgent(agents: readonly AgentRow[]): string | null {
  return (agents.find((a) => a.state === 'paused') ?? agents[0])?.id ?? null;
}

/** The header's sentence under the title. */
export function agentsLead(p: AgentsPage): string {
  const all = p.counts.all;
  return (
    `${plural(all, 'agent')} ${all === 1 ? 'shares' : 'share'} ${plural(p.streams.total, 'API stream')} and ` +
    `${plural(p.workers, 'worker')}. An agent is a record in the database; it holds a stream only while the model ` +
    'is answering it. While its command runs, the stream goes to the next agent in the ready queue.'
  );
}

/** "Builder · Storefront · worker w-02 · task T-188 · qwen-3.8-max" */
export function agentMeta(a: AgentDetail): string {
  return [
    a.role,
    a.cluster,
    a.worker === null ? null : `worker ${a.worker}`,
    a.task === null ? null : `task ${a.task}`,
    a.model === '' ? null : a.model,
  ]
    .filter((v) => v !== null)
    .join(' · ');
}

/** How a list row reads to a screen reader. */
export function agentLabel(a: AgentRow): string {
  return [
    a.id,
    a.role,
    a.cluster,
    STATE_LABEL[a.state],
    a.doing,
    a.worker === null ? '' : `worker ${a.worker}`,
    `network ${a.network}`,
    plural(a.turns, 'turn'),
  ]
    .filter((v) => v !== '')
    .join(', ');
}

export interface LayerBar {
  readonly name: string;
  readonly note: string;
  /** "3.1k" */
  readonly size: string;
  /** Share of the context window, 0–100. */
  readonly pct: number;
}

/** The base context's layers, numbered, with bar widths as shares of the context window. */
export function layerBars(a: AgentDetail): readonly LayerBar[] {
  return a.layers.map((l, i) => ({
    name: `${i + 1} ${l.name}`,
    note: l.note,
    size: fmtK(l.tokens),
    pct: pct(l.tokens, a.context_window),
  }));
}

/** The last tool call as a terminal shows it: the command, its last lines, and how it ended. */
export function lastCallLines(c: LastCall, clock: string): { readonly body: string; readonly tail: string } {
  const first = c.tool === 'shell' ? `$ ${c.command}` : `${c.tool} ${c.command}`;
  const output = c.output === '' ? [] : c.output.split('\n').slice(-12).map((l) => `  ${l}`);
  const ended = c.running ? 'still running' : c.exit_code !== null ? `exit ${c.exit_code}` : c.is_error ? 'failed' : 'done';
  return {
    body: [first, ...output].join('\n'),
    tail: [ended, c.worker, c.running ? '' : clock].filter((v) => v !== '').join(' · '),
  };
}

/** "4 today, all fixed by a retry: 2 blocked by the content filter, 1 dropped stream. Nothing lost." */
export function badTurnsText(b: BadTurns): string {
  if (b.today <= 0) return 'None today.';
  const kinds = b.kinds.filter((k) => k.n > 0).map((k) => `${fmtCount(k.n)} ${k.label}`);
  const what = kinds.length > 0 ? `: ${kinds.join(', ')}` : '';
  if (b.parked <= 0 && b.fixed >= b.today) {
    return `${fmtCount(b.today)} today, ${b.today === 1 ? '' : 'all '}fixed by a retry${what}. Nothing lost.`;
  }
  const open = b.today - b.fixed - b.parked;
  const outcomes = [
    b.fixed > 0 ? `${fmtCount(b.fixed)} fixed by a retry` : '',
    b.parked > 0 ? `${fmtCount(b.parked)} parked the agent` : '',
    open > 0 ? `${fmtCount(open)} still being retried` : '',
  ].filter((v) => v !== '');
  return `${fmtCount(b.today)} today${what}. ${outcomes.join(', ')}.`;
}

/** The confidence row: "High", or a dash when the turn did not say. */
export function confidenceText(c: 'high' | 'medium' | 'low' | null): string {
  return c === null ? '—' : `${c.charAt(0).toUpperCase()}${c.slice(1)}`;
}
