// The Tasks and merge gate page: its lists, and one task in detail.

import type { TaskDetail, TasksPage } from '../types.ts';
import { STATUS_BLOCK } from './agents.ts';
import { num, parse, str, withFields } from './check.ts';
import type { Schema } from './check.ts';

const PRIORITY = { oneOf: ['control', 'path', 'normal', 'improve'] } as const;

const TASK_ROW = {
  id: str,
  title: str,
  cluster: str,
  cluster_short: str,
  kind: { oneOf: ['build', 'research'] },
  state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
  priority: PRIORITY,
  owner: { nullable: str },
  deps: { array: str },
  unblocks: num,
} as const;

export const TASKS_PAGE_SCHEMA = {
  object: {
    counts: {
      object: { total: num, merged: num, running: num, ready: num, gate: num, waiting: num, held: num },
    },
    tasks: { array: { object: TASK_ROW } },
    queue: {
      array: {
        object: {
          pool: str,
          in_use: num,
          total: num,
          waiting: { array: { object: { agent: str, what: str, priority: PRIORITY, unblocks: num, waited_ms: num } } },
        },
      },
    },
    rate: { nullable: { object: { provider: str, rps: num, max_rps: num } } },
    gate: {
      object: {
        columns: { array: str },
        rows: {
          array: {
            object: {
              task: str,
              title: str,
              checks: { array: { oneOf: ['pass', 'fail', 'running', 'waiting', 'skipped', 'queued'] } },
              result: { oneOf: ['merged', 'checking', 'sent_back', 'queued'] },
              at: { nullable: num },
              position: { nullable: num },
              reason: str,
            },
          },
        },
        merged_today: num,
        sent_back_today: num,
      },
    },
  },
} as const satisfies Schema;

export const TASK_DETAIL_SCHEMA = {
  object: /* @__PURE__ */ withFields(TASK_ROW, {
    description: str,
    contract: str,
    done_test: str,
    files: { array: str },
    lease_mode: { oneOf: ['serial', 'optimistic'] },
    reads: { array: str },
    exclusive: { array: str },
    actual_files: { array: str },
    lease_rev: num,
    base_sha: str,
    worktree: str,
    history: { array: { object: { at: num, text: str } } },
    result: STATUS_BLOCK,
    tests: { nullable: { object: { passed: num, failed: num } } },
    parent: str,
    helpers: {
      array: {
        object: {
          id: str,
          title: str,
          state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
        },
      },
    },
  }),
} as const satisfies Schema;

export const parseTasksPage = (v: unknown): TasksPage => parse(v, TASKS_PAGE_SCHEMA);
export const parseTaskDetail = (v: unknown): TaskDetail => parse(v, TASK_DETAIL_SCHEMA);
