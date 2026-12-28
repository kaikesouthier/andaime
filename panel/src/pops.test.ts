import { describe, expect, it } from 'vitest';
import { PopWatch, demoPop, eventTone, oneLine, popHref } from './pops.ts';
import type { Pop } from './pops.ts';
import { DEMO, OUTCOMES, REAL } from './test/fixtures.ts';
import type { Level, MeshAgent, Outcome, Overview, RecentEvent } from './types.ts';

const agent = (id: string, state: MeshAgent['state'], task: string | null, reason?: string): MeshAgent => ({
  id,
  cluster_id: 'store',
  state,
  worker: 'w-01',
  task,
  ...(reason === undefined ? {} : { reason }),
});

let nextId = 1;
const event = (kind: string, level: Level, subject: string, title: string, detail = '', link = ''): RecentEvent => ({
  id: nextId++,
  at: 1_000,
  level,
  kind,
  subject,
  title,
  detail,
  link,
});

/** A real run's overview with these agents, workers online and events (newest first). */
function overview(agents: readonly MeshAgent[], workers: readonly string[], recent: readonly RecentEvent[] = []): Overview {
  return { ...REAL, mesh: { agents, workers }, recent: [...recent].reverse() };
}

const brief = (pops: readonly Pop[]) => pops.map((p) => [p.tone, p.title, p.detail, p.agent]);

describe('PopWatch', () => {
  it('pops nothing for the first overview, however much it holds', () => {
    const w = new PopWatch();
    const merged = event('gate', 'info', 'T-074', 'T-074 merged');
    expect(w.observe(overview([agent('builder-01', 'paused', null, 'stuck')], [], [merged]))).toEqual([]);
  });

  it('pops a merge in green with the agent that had the task, and a send-back in red', () => {
    const w = new PopWatch();
    const old = event('gate', 'info', 'T-070', 'T-070 merged');
    w.observe(overview([agent('builder-01', 'tool', 'T-074')], ['w-01'], [old]));
    const merged = event('gate', 'info', 'T-074', 'T-074 merged', 'Checkout: coupons', 'tasks');
    const back = event('gate', 'note', 'T-075', 'T-075 sent back by the gate', 'Unit: 2 failed\nmore lines');
    const pops = w.observe(overview([agent('builder-01', 'idle', null)], ['w-01'], [old, merged, back]));
    expect(brief(pops)).toEqual([
      ['good', 'builder-01 finished T-074', '', 'builder-01'],
      ['good', 'T-074 merged · builder-01', 'Checkout: coupons', 'builder-01'],
      ['bad', 'T-075 sent back by the gate', 'Unit: 2 failed', null],
    ]);
    expect(pops[1]?.target).toEqual({ kind: 'page', path: '/tasks', params: { task: 'T-074' } });
    // Seen once: the same events again pop nothing.
    expect(w.observe(overview([agent('builder-01', 'idle', null)], ['w-01'], [old, merged, back]))).toEqual([]);
  });

  it('pops an agent paused or stopped in red with its reason, and a worker gone', () => {
    const w = new PopWatch();
    const agents = [agent('a', 'thinking', 'T-1'), agent('b', 'tool', 'T-2'), agent('c', 'queued', null)];
    w.observe(overview(agents, ['w-01', 'w-02']));
    const pops = w.observe(
      overview([agent('a', 'paused', 'T-1', 'the session failed: 5 errors in a row'), agent('b', 'stopped', 'T-2'), agent('c', 'thinking', 'T-3')], ['w-01']),
    );
    expect(brief(pops)).toEqual([
      ['bad', 'a paused', 'the session failed: 5 errors in a row', 'a'],
      ['bad', 'b stopped', '', 'b'],
      ['bad', 'Worker w-02 went offline', '', null],
    ]);
    expect(pops.map((p) => p.target)).toEqual([
      { kind: 'agent', id: 'a' },
      { kind: 'agent', id: 'b' },
      { kind: 'worker', id: 'w-02' },
    ]);
  });

  it('lets an event replace the change it explains, and pops nothing routine', () => {
    const w = new PopWatch();
    w.observe(overview([agent('a', 'thinking', 'T-1')], ['w-01']));
    const paused = event('watch', 'warn', 'a', 'a paused by the watchdogs', 'Loops: the same call 6 times.');
    const routine = [
      event('exec', 'note', 'w-01', 'bash on w-01 failed', 'exit 1'),
      event('watch', 'info', 'a', 'The watchdogs let a continue'),
      event('token', 'info', '', 'Token made'),
      event('overseer', 'note', 'overseer', 'The overseer waits for tomorrow'),
    ];
    const offline = event('worker', 'warn', 'w-01', 'Worker w-01 went offline', 'It stopped answering.', 'fleet');
    const pops = w.observe(overview([agent('a', 'paused', 'T-1', 'watchdogs: loops')], [], [paused, ...routine, offline]));
    expect(brief(pops)).toEqual([
      ['bad', 'a paused by the watchdogs', 'Loops: the same call 6 times.', 'a'],
      ['bad', 'Worker w-01 went offline', 'It stopped answering.', null],
    ]);
  });

  it('pops a new plan as news and a finished run in green', () => {
    const w = new PopWatch();
    w.observe(overview([], []));
    const plan = event('plan', 'info', 'master-plan', 'The plan master finished a plan', '12 new tasks', 'overview');
    const done = event('run', 'info', 'shop', 'Run done', '', 'overview');
    const pops = w.observe(overview([], [], [plan, done]));
    expect(pops.map((p) => [p.tone, p.title, p.target])).toEqual([
      ['info', 'The plan master finished a plan', { kind: 'page', path: '/', params: {} }],
      ['good', 'Run done', { kind: 'page', path: '/', params: {} }],
    ]);
  });

  it('takes a new baseline after a reconnect: what was missed is not news', () => {
    const w = new PopWatch();
    w.observe(overview([agent('a', 'thinking', 'T-1')], ['w-01']));
    w.reset();
    const missed = event('gate', 'info', 'T-1', 'T-1 merged');
    expect(w.observe(overview([agent('a', 'stopped', null)], [], [missed]))).toEqual([]);
    const next = event('gate', 'warn', 'T-2', 'T-2 held by the gate for the overseer');
    expect(brief(w.observe(overview([agent('a', 'stopped', null)], [], [missed, next])))).toEqual([
      ['bad', 'T-2 held by the gate for the overseer', '', null],
    ]);
  });

  it('pops nothing for the sample run, which has no events of its own', () => {
    const w = new PopWatch();
    w.observe(DEMO);
    expect(w.observe({ ...DEMO, gate: { ...DEMO.gate, merged: DEMO.gate.merged + 1 } })).toEqual([]);
  });
});

describe('PopWatch while nobody sees the panel', () => {
  /** An overview after the gate merged and sent back so many today, with an event for the last. */
  const gate = (merged: number, sentBack: number, run = REAL.project.run): Overview => ({
    ...overview([agent('a', 'thinking', 'T-1')], ['w-01'], [event('gate', 'info', 'T-1', 'T-1 merged')]),
    project: { ...REAL.project, run },
    gate: { ...REAL.gate, merged, sent_back: sentBack },
  });
  const away = (detail: string, tone = 'good') => [[tone, 'While you were away', detail, null]];

  it('keeps quiet, and makes one pop of all of it afterwards', () => {
    const w = new PopWatch();
    w.observe(gate(5, 1));
    for (let i = 1; i <= 100; i++) expect(w.observe(gate(5 + i, 1 + Math.floor(i / 50)), false)).toEqual([]);
    expect(brief(w.observe(gate(106, 3)))).toEqual(away('101 tasks merged, 2 sent back'));
    expect(brief(w.observe(gate(107, 3)))).toEqual([['good', 'T-1 merged · a', '', 'a']]);
  });

  it('does so too when no overview came meanwhile', () => {
    const w = new PopWatch();
    w.observe(gate(5, 1));
    w.leave();
    expect(brief(w.observe(gate(5, 2)))).toEqual(away('1 sent back', 'info'));
  });

  it('says nothing when nothing was merged or sent back, or the counts began anew', () => {
    const w = new PopWatch();
    w.leave();
    w.observe(gate(5, 1));
    w.leave();
    expect(w.observe(gate(5, 1))).toEqual([]);
    w.leave();
    expect(w.observe(gate(0, 0))).toEqual([]);
    w.leave();
    expect(w.observe(gate(9, 9, REAL.project.run + 1))).toEqual([]);
  });
});

describe('pops of outcomes', () => {
  /** The sample order (A2) with these steps, and the overview it is in. */
  const at = (ok: readonly (boolean | null)[], over: Partial<Outcome> = {}): Overview => ({
    ...REAL,
    outcomes: { ...OUTCOMES, list: OUTCOMES.list.map((o) => (o.id === 'A2' ? { ...o, ...over, steps: o.steps.map((s, i) => ({ ...s, ok: ok[i] ?? null })) } : o)) },
  });
  const said = (pops: readonly Pop[]) => pops.map((p) => [p.tone, p.title, p.detail, p.outcome]);

  it('pops a step that turns green, and several as one', () => {
    const w = new PopWatch();
    expect(w.observe(at([true, true, false]))).toEqual([]);
    expect(said(w.observe(at([true, true, true, false])))).toEqual([
      ['good', 'Step 3 of 6 works now', 'Picking a plan opens the checkout with that plan in it', { id: 'A2', steps: [2], works: false }],
    ]);
    expect(said(w.observe(at([true, true, true, true, true, false])))).toEqual([
      ['good', '2 more steps work now', 'A customer orders a plan and gets a website that answers', { id: 'A2', steps: [3, 4], works: false }],
    ]);
    expect(w.observe(at([true, true, true, true, true, false]))).toEqual([]);
  });

  it('pops an outcome that starts to work, on the Overview', () => {
    const w = new PopWatch();
    w.observe(at([true, true, true, true, true, false]));
    const pops = w.observe(at([true, true, true, true, true, true], { state: 'works', result: 'green' }));
    expect(said(pops)).toEqual([['good', 'Works now', 'A customer orders a plan and gets a website that answers', { id: 'A2', steps: [5], works: true }]]);
    expect(pops[0]?.target).toEqual({ kind: 'page', path: '/', params: {} });
  });

  it('is no news when a run only gets back to where one was, but is after a step broke', () => {
    const w = new PopWatch();
    w.observe(at([true, true, false]));
    // The product did not start once: no step was reached.
    expect(w.observe(at([], { result: 'not_started' }))).toEqual([]);
    expect(w.observe(at([true, true, false]))).toEqual([]);
    expect(w.observe(at([true, false]))).toEqual([]);
    expect(w.observe(at([true, true, false])).map((p) => p.title)).toEqual(['Step 2 of 6 works now']);
  });

  it('pops nothing for a new outcome, after a reconnect, or when the list goes', () => {
    const w = new PopWatch();
    w.observe(REAL);
    expect(w.observe(at([true]))).toEqual([]);
    w.reset();
    expect(w.observe(at([true, true]))).toEqual([]);
    expect(w.observe(REAL)).toEqual([]);
    expect(w.observe(at([true, true, true]))).toEqual([]);
  });
});

describe('pops', () => {
  it('cuts a detail to its first line', () => {
    expect(oneLine('  first\nsecond')).toBe('first');
    expect(oneLine('x'.repeat(200), 10)).toBe(`${'x'.repeat(9)}…`);
  });

  it('pops gate events by outcome and others by level', () => {
    const tone = (kind: string, level: Level) => eventTone(event(kind, level, '', ''));
    expect([tone('gate', 'info'), tone('gate', 'note'), tone('gate', 'warn')]).toEqual(['good', 'bad', 'bad']);
    expect([tone('agent', 'warn'), tone('owner', 'bad'), tone('exec', 'warn'), tone('agent', 'info'), tone('overseer', 'note')]).toEqual([
      'bad',
      'bad',
      null,
      null,
      null,
    ]);
  });

  it('links a page keeping the sample data', () => {
    expect(popHref({ kind: 'page', path: '/tasks', params: { task: 'T-1' } }, true)).toBe('/tasks?demo&task=T-1');
  });

  it("makes up the sample run's pops on its own agents, red and green in turn", () => {
    const ids = ['store-1', 'store-2', 'bill-1'];
    const pops = Array.from({ length: 7 }, (_, n) => demoPop(n, ids, ['w-01']));
    expect(new Set(pops.map((p) => p.tone))).toEqual(new Set(['good', 'bad', 'info']));
    for (const p of pops) if (p.agent !== null) expect(ids).toContain(p.agent);
  });
});
