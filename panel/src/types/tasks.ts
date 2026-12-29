// The Tasks and merge gate page: the tasks, the queue, the gate, and one task in detail.

import type { StatusBlock } from './agents.ts';

export type TaskState = 'waiting' | 'ready' | 'running' | 'gate' | 'sent_back' | 'paused' | 'merged';
export type TaskPriority = 'control' | 'path' | 'normal' | 'improve';

export interface TaskRow {
  /** "T-188" */
  readonly id: string;
  /** "Checkout page" */
  readonly title: string;
  /** "Storefront" */
  readonly cluster: string;
  /** "Store": at most 6 characters, for graph nodes. */
  readonly cluster_short: string;
  readonly kind: 'build' | 'research';
  readonly state: TaskState;
  readonly priority: TaskPriority;
  /** "builder-17" */
  readonly owner: string | null;
  /** Ids it depends on. */
  readonly deps: readonly string[];
  /** Tasks waiting on it, directly or not. */
  readonly unblocks: number;
}

export interface QueueEntry {
  readonly agent: string;
  /** "T-224 proration" */
  readonly what: string;
  /** After aging. */
  readonly priority: TaskPriority;
  readonly unblocks: number;
  readonly waited_ms: number;
}

export interface QueuePool {
  /** Provider account, "driftwood". */
  readonly pool: string;
  readonly in_use: number;
  readonly total: number;
  /** In serving order. */
  readonly waiting: readonly QueueEntry[];
}

export type CheckState = 'pass' | 'fail' | 'running' | 'waiting' | 'skipped' | 'queued';
export type GateResult = 'merged' | 'checking' | 'sent_back' | 'queued';

export interface GateRow {
  readonly task: string;
  readonly title: string;
  /** One per column. */
  readonly checks: readonly CheckState[];
  readonly result: GateResult;
  /** When it was merged, sent back or started. */
  readonly at: number | null;
  /** Place in line when queued (2 is "2nd in line"). */
  readonly position: number | null;
  /** Why it was sent back. */
  readonly reason: string;
}

export interface TaskCounts {
  readonly total: number;
  readonly merged: number;
  readonly running: number;
  readonly ready: number;
  readonly gate: number;
  readonly waiting: number;
  readonly held: number;
}

export interface RequestRate {
  /** "driftwood" */
  readonly provider: string;
  readonly rps: number;
  readonly max_rps: number;
}

export interface GateTable {
  /** The configured checks, then "Audit lens". */
  readonly columns: readonly string[];
  /** Newest first, at most 20. */
  readonly rows: readonly GateRow[];
  readonly merged_today: number;
  readonly sent_back_today: number;
}

export interface TasksPage {
  readonly counts: TaskCounts;
  readonly tasks: readonly TaskRow[];
  readonly queue: readonly QueuePool[];
  /** What limits the queue: "request rate on driftwood (1.6 of 2 req/s)". */
  readonly rate: RequestRate | null;
  readonly gate: GateTable;
}

export interface HistoryItem {
  readonly at: number;
  readonly text: string;
}

export interface TaskDetail extends TaskRow {
  readonly description: string;
  readonly contract: string;
  readonly done_test: string;
  /** The file lease. */
  readonly files: readonly string[];
  /** How `files` is enforced: legacy `serial`, or opt-in `optimistic`. */
  readonly lease_mode: 'serial' | 'optimistic';
  /** Advisory read intent. */
  readonly reads: readonly string[];
  /** Scopes (path globs or `resource:<name>`) that always serialize. */
  readonly exclusive: readonly string[];
  /** Files the committed branch actually changed. */
  readonly actual_files: readonly string[];
  /** Bumped on every lease change for compare-and-set. */
  readonly lease_rev: number;
  /** Commit the task branch was based on, when claimed. */
  readonly base_sha: string;
  /** "task/T-188 on w-02", or empty. */
  readonly worktree: string;
  /** The task that delegated this helper, or empty. */
  readonly parent: string;
  /** Child helper tasks that have not been replaced, in sequence order. */
  readonly helpers: readonly { readonly id: string; readonly title: string; readonly state: TaskState }[];
  readonly history: readonly HistoryItem[];
  readonly result: StatusBlock | null;
  readonly tests: { readonly passed: number; readonly failed: number } | null;
}
