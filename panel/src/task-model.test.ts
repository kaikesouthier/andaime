import { describe, expect, it } from 'vitest';
import {
  defaultTask,
  gateResult,
  graphClusters,
  queueText,
  queueView,
  raised,
  taskLabel,
  tasksLead,
  whyWaiting,
} from './task-model.ts';
import { TASKS } from './test/demo.ts';
import { must } from './test/page.ts';
import type { GateRow, QueuePool } from './types.ts';

const tasks = TASKS.tasks;

describe('task texts', () => {
  it('the lead sentence uses the counts, and the held ones when there are any', () => {
    expect(tasksLead(TASKS.counts)).toBe(
      'Every task has an owner, a contract it must keep and a done-test that proves it. 312 tasks: 186 done, 61 running, 18 ready, 9 at the merge gate, 38 waiting on others.',
    );
    expect(tasksLead({ ...TASKS.counts, held: 4 })).toMatch(/waiting on others, 4 paused or sent back\.$/);
    expect(tasksLead({ ...TASKS.counts, total: 0 })).toMatch(/No tasks yet/);
  });

  it('a node reads with its state and dependencies', () => {
    const t = must(tasks.find((x) => x.id === 'T-188'));
    expect(taskLabel(t)).toBe('T-188 · Store Checkout page, paused, depends on T-150, T-171');
    expect(taskLabel(must(tasks.find((x) => x.id === 'T-150')))).toBe('T-150 · Arch Billing contract v3, done');
  });

  it('lists the clusters by name', () => {
    expect(graphClusters(tasks)).toEqual(['Architecture', 'Audit', 'Billing', 'Ops', 'QA', 'Storefront']);
  });
});

describe('defaultTask', () => {
  it('is the task that most needs the owner', () => {
    expect(defaultTask(tasks)).toBe('T-188');
    expect(defaultTask(tasks.filter((t) => t.state !== 'paused'))).toBe('T-212');
    expect(defaultTask(tasks.filter((t) => t.state === 'merged'))).toBe('T-150');
    expect(defaultTask([])).toBeNull();
  });
});

describe('raised', () => {
  it('goes up one step, up to the critical path', () => {
    expect(raised('improve')).toBe('normal');
    expect(raised('normal')).toBe('path');
    expect(raised('path')).toBeNull();
    expect(raised('control')).toBeNull();
  });
});

describe('queue', () => {
  it('shows the first turns of the pools in order, and counts them all', () => {
    const q = queueView(TASKS.queue);
    expect(q.total).toBe(33);
    expect(q.entries.map(queueText)).toEqual([
      'master-build · re-plan Billing',
      'builder-40 · T-224 unblocks 3',
      'auditor-07 · T-241 contract tests',
      'builder-52 · T-233 hosting FAQ page',
      'improver-02 · mine sent-back merges',
    ]);
    expect(queueView([]).entries).toEqual([]);
  });

  it('says why turns wait: the request rate, else a full pool', () => {
    expect(whyWaiting(TASKS.rate, TASKS.queue)).toBe('Why waiting: request rate on bulk (6 of 12 req/s)');
    const pool: QueuePool = { pool: 'bulk', in_use: 40, total: 40, waiting: TASKS.queue[1]?.waiting ?? [] };
    expect(whyWaiting(null, [pool])).toBe('Why waiting: all 40 streams on bulk are in use');
    expect(whyWaiting(null, [{ ...pool, in_use: 3 }])).toBeNull();
  });
});

describe('gateResult', () => {
  const clock = (at: number): string => `@${at}`;
  const row: GateRow = { task: 'T-1', title: 'x', checks: [], result: 'merged', at: 5, position: null, reason: '' };

  it('words each result with its time or place in line', () => {
    expect(gateResult(row, clock)).toEqual({ text: 'Merged @5', cell: 'ok' });
    expect(gateResult({ ...row, at: null }, clock).text).toBe('Merged');
    expect(gateResult({ ...row, result: 'checking' }, clock)).toEqual({ text: 'Checking', cell: 'run' });
    expect(gateResult({ ...row, result: 'sent_back' }, clock)).toEqual({ text: 'Sent back @5', cell: 'no' });
    expect(gateResult({ ...row, result: 'queued', position: 2 }, clock)).toEqual({ text: '2nd in line', cell: 'wait' });
    expect(gateResult({ ...row, result: 'queued', position: null }, clock).text).toBe('Queued');
  });
});
