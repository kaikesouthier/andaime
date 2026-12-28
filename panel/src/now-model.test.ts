import { describe, expect, it } from 'vitest';
import { asks, columnsOf, current, gist, goalMarks, goalsLabel, looksText, needsText, nowLine, pageName, phonePicture, seatsText } from './now-model.ts';
import { DEMO, OUTCOMES, REAL, withChanges } from './test/fixtures.ts';
import type { Outcome, Outcomes, Overview } from './types.ts';

const [A1, A2, A3] = OUTCOMES.list as readonly [Outcome, Outcome, Outcome];
const outcomes = (list: readonly Outcome[], patch: Partial<Outcomes> = {}): Outcomes => ({
  works: list.filter((o) => o.state === 'works').length,
  total: list.length,
  resting: false,
  running: null,
  list,
  ...patch,
});
const line = (o: Outcomes, paused = false): string => {
  const { tone, head, text } = nowLine(withChanges(DEMO, { outcomes: o }), paused);
  return `${tone}: ${head} | ${text}`;
};

describe('the line that says what goes on', () => {
  it('keeps the first thing a sentence says', () => {
    expect(gist('Signing out ends the session: the dashboard is closed, also for a copy of the old cookie.')).toBe('Signing out ends the session');
    expect(gist('The page opens in Dutch (or English), and stays so')).toBe('The page opens in Dutch');
    expect(gist('A visitor signs up, and lands on the dashboard')).toBe('A visitor signs up');
    // Too short to say anything alone, or nothing to cut.
    expect(gist('Then: the balance rises exactly once.')).toBe('Then: the balance rises exactly once');
    expect(gist('Servers, sites, and mail work.')).toBe('Servers, sites');
    expect(gist('')).toBe('');
  });

  it('names the step the work is for', () => {
    expect(line(OUTCOMES)).toBe('go: Building | Picking a plan opens the checkout with that plan in it');
    const gate = { ...A2, slice: { id: 'T-171', title: 'Plan picker', state: 'gate', agent: 'builder-02' } } as Outcome;
    expect(line(outcomes([A1, gate, A3]))).toBe('go: Checking | Picking a plan opens the checkout with that plan in it');
    expect(line(outcomes([A1, { ...A2, slice: null }]))).toBe('go: Planning | Picking a plan opens the checkout with that plan in it');
    // Never tried, it has no step that is known to be missing: first somebody writes its test.
    expect(line(outcomes([A1, A3]))).toBe('go: Writing its test | A customer asks for help and reads the answer');
    expect(line(outcomes([A1, { ...A3, writing: null }]))).toBe('wait: Next | A customer asks for help and reads the answer');
    const other = { ...A2, id: 'A4' } as Outcome;
    expect(line(outcomes([A1, A2, other, A3]))).toBe('go: Building | 2 goals at once');
    expect(line(outcomes([A1, A2, A3], { running: { id: 'A3', since: 0 } }))).toBe('go: Trying it out | A customer asks for help and reads the answer');
  });

  it('says when nothing is worked on, and why', () => {
    expect(line(OUTCOMES, true)).toBe('rest: Paused | Nothing is worked on until you resume');
    const waits = { ...A3, state: 'waits', why: 'It needs your prices' } as Outcome;
    expect(line(outcomes([A1, waits], { resting: true }))).toBe('wait: Waiting | Nothing is being worked on: what is left waits for you.');
    expect(line(outcomes([A1]))).toBe('done: Everything works | ');
    const done = withChanges(DEMO, { project: { ...DEMO.project, done_at: 1, done_summary: '412 tests passed. All is well.' } });
    expect(nowLine(done, true)).toEqual({ tone: 'done', head: 'Done', text: '412 tests passed' });
  });

  it('names what only waits for a look, before and after the project is done', () => {
    const look = { ...A3, state: 'waits', writing: null, look: true } as Outcome;
    expect(line(outcomes([A1, look]))).toBe('go: Finishing | You are asked for a look when it is ready');
    const all = outcomes([A1, look], { looks: 1, resting: true });
    const done = withChanges(DEMO, { outcomes: all, project: { ...DEMO.project, done_at: 1, done_summary: 'All is well.' } });
    expect(nowLine(done, false)).toEqual({ tone: 'done', head: 'Done', text: '1 of 2 work, 1 waits for your look' });
  });

  it('speaks of the agents when the project has no outcomes', () => {
    expect(nowLine(REAL, false)).toEqual({ tone: 'rest', head: 'Quiet', text: 'No agent is at work' });
    const busy = withChanges(REAL, { agents: { total: 9, thinking: 2, tools: 3, queued: 1, paused: 1 } });
    expect(nowLine(busy, false)).toEqual({ tone: 'go', head: 'Working', text: '6 agents' });
  });

  it('says that the brief is read until there is a list', () => {
    const reads = (state: string, o: Overview = REAL): Overview => withChanges(o, { brief: { state, since: 1, task: 'T-1' } });
    expect(nowLine(reads('reading'), false)).toEqual({ tone: 'go', head: 'Reading your brief', text: 'The list of goals comes next' });
    expect(nowLine(reads('stuck'), false)).toEqual({ tone: 'wait', head: 'Waiting', text: 'Your brief did not become a list of goals' });
    expect(nowLine(reads('reading'), true).head).toBe('Paused');
    expect(nowLine(reads('reading'), false, true)).toEqual({ tone: 'rest', head: 'Not started', text: 'It begins with your brief once you start it' });
    expect(nowLine(REAL, false, true).text).toBe('Write its brief in Project settings, then start it');
    // The work on the list there is goes on while it is brought up to a new brief.
    const working = withChanges(DEMO, { outcomes: OUTCOMES });
    expect(nowLine(reads('again', working), false)).toEqual(nowLine(working, false));
  });

  it('says how far the planning is while the building waits for it', () => {
    const plans = (state: string, holds = true): Overview =>
      withChanges(REAL, { planning: { state, line: 'planning', done: 14, total: 20, since: 1, task: null, holds } });
    expect(nowLine(plans('documents'), false)).toEqual({ tone: 'go', head: 'Planning', text: '14 of 20 documents' });
    expect(nowLine(plans('plan'), false).text).toBe('One plan is made of 14 documents');
    expect(nowLine(plans('plan'), true).head).toBe('Paused');
    expect(nowLine(plans('plan', false), false)).toEqual(nowLine(REAL, false));
  });
});

describe('what works, in segments', () => {
  it('is about the one tried, else the one worked on, else the next in line', () => {
    expect(current(OUTCOMES)?.id).toBe('A2');
    expect(current({ ...OUTCOMES, running: { id: 'A3', since: 0 } })?.id).toBe('A3');
    expect(current(outcomes([A1, { ...A2, state: 'stuck', slice: null }, A3]))?.id).toBe('A3');
    expect(current(outcomes([A1, { ...A2, state: 'waits', slice: null }]))).toBeNull();
  });

  it('puts what works first and what waits for the owner last', () => {
    const waits = { ...A3, id: 'A4', state: 'waits' } as Outcome;
    expect(goalMarks(outcomes([waits, A3, A2, A1]))).toEqual(['ok', 'at', 'rest', 'you']);
    expect(goalMarks(outcomes([A1, A2, { ...A2, id: 'A5' }, A3]))).toEqual(['ok', 'at', 'at', 'rest']);
    expect(goalsLabel(OUTCOMES)).toBe('1 of 3 work');
    expect(goalsLabel(outcomes([A1]))).toBe('1 of 1 works');
    expect(goalsLabel(outcomes([A1, A2], { works: 17, total: 19, looks: 2 }))).toBe('17 of 19 work, 2 wait for your look');
    expect(looksText({ looks: 1 })).toBe('1 waits for your look');
    expect(looksText({})).toBe('');
  });
});

describe('who works, and why the others do not', () => {
  const seats = { total: 30, working: 8, free: 22, why: 'the providers are full', fault: false };

  it('is one line, with a reason only where somebody is free', () => {
    expect(seatsText(seats)).toBe('8 agents work, 22 are free: the providers are full');
    expect(seatsText({ ...seats, working: 1, free: 1, total: 4 })).toBe('1 agent works, 1 is free, 2 on hold: the providers are full');
    expect(seatsText({ ...seats, working: 30, free: 0, why: '' })).toBe('30 agents work');
    expect(seatsText({ ...seats, working: 0, free: 30, why: '' })).toBe('No agent works, 30 are free');
    expect(seatsText({ ...seats, total: 0, working: 0, free: 0 })).toBe('');
    expect(seatsText(undefined)).toBe('');
  });
});

describe('what needs the owner', () => {
  it('counts decisions, outcomes that wait for words, and items, not what is only good to know', () => {
    const none: Overview = withChanges(DEMO, { attention: [], desk: { decisions: [], statuses: DEMO.desk?.statuses ?? [], machine: 3, machine_items: [] } });
    expect(needsText(none)).toBe('');
    const asking = withChanges(none, { outcomes: outcomes([A1, { ...A3, state: 'waits', asks: true }]) });
    expect(asks(asking).map((o) => o.id)).toEqual(['A3']);
    expect(needsText(asking)).toBe('1 thing needs you');
    expect(needsText(withChanges(asking, { desk: DEMO.desk ?? { decisions: [], statuses: [], machine: 0, machine_items: [] } }))).toBe('2 things need you');
  });
});

describe('the names of pages', () => {
  it('says what a person calls them', () => {
    expect(['/', '/pricing', '/account/security', '/web-hosting'].map(pageName)).toEqual(['Home', 'Pricing', 'Account, security', 'Web hosting']);
  });

  it('knows in how many columns a long page is drawn', () => {
    expect(columnsOf('/specimen at 1440 px, light, in 2 columns to read from left to right')).toBe(2);
    expect(columnsOf('/servers at 1440 px, light')).toBe(1);
  });

  it('finds how a page looks on a phone beside its wide picture', () => {
    const of = (...labels: string[]): string | undefined => phonePicture(labels.map((label) => ({ label })))?.label;
    expect(of('/ at 1440 px, light', '/ at 768 px, light', '/ at 390 px, light')).toBe('/ at 390 px, light');
    expect(of('/ at 1440 px, light', '/ at 768 px, light')).toBeUndefined();
    expect(of('/ at 390 px, light')).toBeUndefined();
  });
});
