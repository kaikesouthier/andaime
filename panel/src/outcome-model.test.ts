import { describe, expect, it } from 'vitest';
import {
  barLabel,
  detailStep,
  doingText,
  factsText,
  foldLabel,
  laterLabel,
  listed,
  markOf,
  outcomeRows,
  restingText,
  sliceText,
  statusLine,
  stepMarks,
  stopsAt,
} from './outcome-model.ts';
import type { Outcome, OutcomeSlice } from './types.ts';

const NOW = 1_798_040_000_000;
const MIN = 60_000;

/** An outcome of six steps, tried 12 minutes ago, that stops at its second. */
const outcome = (over: Partial<Outcome> = {}): Outcome => ({
  id: 'A1',
  says: 'A visitor makes an account and is still signed in after a restart',
  state: 'to_do',
  why: '',
  steps: steps([true, false, null, null, null, null]),
  result: 'wrong',
  detail: '',
  log: '',
  at: NOW - 12 * MIN,
  commit: '4f2a91c',
  current: true,
  stand_ins: [],
  slice: null,
  tries: 0,
  ...over,
});

function steps(ok: readonly (boolean | null)[]): Outcome['steps'] {
  const says = ['The home page opens', 'Signing up lands on the dashboard', 'Signing out works', 'Signing in works', 'A restart is survived', 'The name is shown'];
  return ok.map((v, i) => ({ says: says[i] ?? `Step ${String(i + 1)}`, ok: v }));
}

/** The line as the row shows it: the head and what follows it, then the quiet part. */
const line = (over: Partial<Outcome> = {}): readonly [string, string] => {
  const s = statusLine(outcome(over), NOW);
  return [s.head + s.rest, s.meta];
};

const ALL = [true, true, true, true, true, true];
const NONE = [null, null, null, null, null, null];

describe('an outcome in plain words', () => {
  it('says that it works, when it was tried and on what', () => {
    const works: Partial<Outcome> = { state: 'works', result: 'green', steps: steps(ALL) };
    expect(line(works)).toEqual(['Works, tried 12 min ago', '']);
    expect(line({ ...works, stand_ins: ['Proxmox'] })).toEqual(['Works, tried 12 min ago with a stand-in for Proxmox', '']);
    expect(line({ ...works, current: false })).toEqual(['Works, tried 12 min ago, before the latest changes', '']);
    expect(line({ ...works, current: false, stand_ins: ['Proxmox', 'Stripe'] })).toEqual([
      'Works, tried 12 min ago, before the latest changes, with a stand-in for Proxmox and Stripe',
      '',
    ]);
    expect(line({ ...works, at: null })).toEqual(['Works', '']);
  });

  it('names the step it stops at, and whose fault that is', () => {
    expect(line()).toEqual(['Step 2 of 6 does not work yet: Signing up lands on the dashboard', 'Tried 12 min ago']);
    expect(line({ result: 'could_not_act' })[0]).toBe('Nobody can get through step 2 of 6 yet: Signing up lands on the dashboard');
    expect(line({ result: 'not_started', steps: steps(NONE) })[0]).toBe('The product does not start yet');
    expect(line({ result: 'broken', steps: steps(NONE) })[0]).toBe('The test itself failed, not the product');
    // Wrong, but the run marked no step: the first it did not pass.
    expect(line({ steps: steps([true, null, null, null, null, null]) })[0]).toBe('Step 2 of 6 does not work yet: Signing up lands on the dashboard');
  });

  it('says what broke', () => {
    expect(line({ state: 'broke' })[0]).toBe('Broke: step 2 of 6 worked before (Signing up lands on the dashboard)');
    expect(line({ state: 'broke', result: 'not_started', steps: steps(NONE) })[0]).toBe('Broke: the product does not start any more');
    expect(line({ state: 'broke', result: null, steps: steps(NONE) })[0]).toBe('Broke: it worked before');
  });

  it('says why it is stuck or waits, else where', () => {
    expect(line({ state: 'stuck', why: 'Two ways were tried and neither works' })[0]).toBe('Stuck: Two ways were tried and neither works');
    expect(line({ state: 'stuck' })[0]).toBe('Stuck at step 2 of 6: Signing up lands on the dashboard');
    expect(line({ state: 'waits', why: 'choose the prices' })[0]).toBe('Waits for you: choose the prices');
    expect(line({ state: 'waits', result: null, steps: steps(NONE), at: null })).toEqual(['Waits for you', '']);
  });

  it('says that nobody tried it yet', () => {
    const fresh: Partial<Outcome> = { state: 'untested', result: null, at: null, steps: steps(NONE), stand_ins: ['Proxmox'] };
    expect(line(fresh)).toEqual(['Not tried yet', '']);
    expect(line({ ...fresh, state: 'to_do' })).toEqual(['Not tried yet', '']);
  });

  it('falls back to the steps for a state or a result it does not know', () => {
    expect(markOf(outcome({ state: 'dreaming' }))).toBe('to_do');
    expect(markOf(outcome({ state: 'dreaming', at: null }))).toBe('untested');
    expect(line({ state: 'dreaming', result: 'odd' })[0]).toBe('Step 2 of 6 does not work yet: Signing up lands on the dashboard');
    expect(line({ state: 'dreaming', result: 'odd', steps: steps(ALL) })[0]).toBe('Every step worked');
    expect(line({ state: 'dreaming', result: 'odd', steps: [] })[0]).toBe('Does not work yet');
  });

  it('marks the steps: what works, the first that does not, and the rest', () => {
    expect(stepMarks(outcome({ steps: steps([true, false, false, null, true, null]) }))).toEqual(['ok', 'at', 'rest', 'rest', 'ok', 'rest']);
    expect(stopsAt(outcome({ result: 'not_started', steps: steps(NONE) }))).toBe(-1);
    expect(barLabel(outcome())).toBe('1 of 6 steps work');
    expect(barLabel(outcome({ steps: steps([true]) }))).toBe('1 of 1 step works');
  });

  it('puts the detail under its step, or above them when it is about the start', () => {
    expect(detailStep(outcome({ detail: 'It showed an error.' }))).toBe(1);
    expect(detailStep(outcome({ detail: 'Ended with code 1.', result: 'not_started' }))).toBe(-1);
    expect(detailStep(outcome({ detail: '' }))).toBe(-1);
  });

  it('says what is being done about it', () => {
    const slice = (state: string, agent: string | null = 'builder-03'): string => {
      const s: OutcomeSlice = { id: 'T-5000', title: 'Serve the sign-in addresses', state, agent };
      return sliceText(s);
    };
    expect(slice('running')).toBe('builder-03 is working on it');
    expect(slice('running', null)).toBe('being worked on');
    expect(slice('ready', null)).toBe('next in line');
    expect(slice('waiting', null)).toBe('next in line');
    expect(slice('gate')).toBe('finished, being checked');
    expect(slice('sent_back')).toBe('sent back, builder-03 corrects it');
    expect(slice('paused')).toBe('on hold');
    expect(slice('merged')).toBe('done, the next try will tell');
    expect(slice('dreaming')).toBe('builder-03 has it');
    expect(slice('dreaming', null)).toBe('');
  });

  it('says who writes its test while nobody works on it', () => {
    const writing: OutcomeSlice = { id: 'T-9', title: 'Write the test of A1', state: 'running', agent: 'research-02' };
    expect(doingText(outcome({ writing }))).toBe('research-02 writes its test');
    expect(doingText(outcome({ writing: { ...writing, state: 'ready', agent: null } }))).toBe('its test is written next');
    expect(doingText(outcome({ writing, slice: { ...writing, state: 'gate' } }))).toBe('finished, being checked');
    expect(doingText(outcome())).toBe('');
  });

  it('gathers the facts for an open row', () => {
    expect(factsText(outcome({ commit: '', faults: 9 }))).toBe('Its test was tried on 9 wrong products and noticed every one.');
    expect(factsText(outcome({ stand_ins: ['Proxmox'], tries: 1 }))).toBe('A stand-in plays Proxmox: the real service is not used. Tried on version 4f2a91c.');
    expect(factsText(outcome({ stand_ins: ['Proxmox', 'Stripe', 'the mail server'], commit: '', tries: 3 }))).toBe(
      'A stand-in plays Proxmox, Stripe and the mail server: the real services are not used. 3 pieces of work so far without a new step working.',
    );
    expect(factsText(outcome({ commit: '' }))).toBe('');
    expect(listed([])).toBe('');
  });
});

describe('the list', () => {
  const works = (id: string): Outcome => outcome({ id, state: 'works', result: 'green', steps: steps(ALL) });
  const left = (id: string, state = 'to_do'): Outcome => outcome({ id, state });
  const ids = (list: readonly Outcome[]): readonly string[] => list.map((o) => o.id);

  it('shows up to five as they are, and folds the working ones of a longer one', () => {
    const five = [works('A'), works('B'), works('C'), works('D'), left('E')];
    expect(outcomeRows(five).folded).toEqual([]);
    const rows = outcomeRows([...five, left('F')]);
    expect([ids(rows.shown), ids(rows.folded)]).toEqual([['E', 'F'], ['A', 'B', 'C', 'D']]);
    expect(foldLabel(rows)).toBe('4 more work');
    const all = outcomeRows(['A', 'B', 'C', 'D', 'E', 'F'].map(works));
    expect(foldLabel(all)).toBe('All 6 work');
    // One alone takes a line either way.
    expect(outcomeRows([works('A'), ...['B', 'C', 'D', 'E', 'F'].map((id) => left(id))]).folded).toEqual([]);
  });

  it('folds what nobody tried yet beyond the next two, never what is being tried or worked on', () => {
    const untried = (id: string, over: Partial<Outcome> = {}): Outcome =>
      outcome({ id, state: 'untested', result: null, at: null, slice: null, steps: steps([null, null]), ...over });
    const list = [works('A'), left('B'), ...['C', 'D', 'E', 'F', 'G'].map((id) => untried(id)), left('H', 'waits')];
    const rows = outcomeRows(list);
    expect([ids(rows.shown), ids(rows.later), ids(rows.folded)]).toEqual([['A', 'B', 'C', 'D', 'H'], ['E', 'F', 'G'], []]);
    expect(laterLabel(rows)).toBe('3 more not tried yet');
    expect(ids(outcomeRows(list, 'F').shown)).toEqual(['A', 'B', 'C', 'D', 'F', 'H']);
    const worked = list.map((o) => (o.id === 'G' ? untried('G', { slice: { id: 'T-1', title: 'A task', state: 'running', agent: null } }) : o));
    expect(ids(outcomeRows(worked).later)).toEqual(['E', 'F']);
    // One alone takes a line either way, and a short list shows them all.
    expect(outcomeRows(list.filter((o) => o.id !== 'F' && o.id !== 'G')).later).toEqual([]);
    expect(outcomeRows(['A', 'B', 'C', 'D', 'E'].map((id) => untried(id))).later).toEqual([]);
    // With something untried left, "All" would be wrong.
    const rest = outcomeRows([works('A'), works('B'), ...['C', 'D', 'E', 'F'].map((id) => untried(id))]);
    expect(foldLabel(rest)).toBe('2 more work');
  });

  it('says why nothing moves, only when nothing does', () => {
    const resting = (list: readonly Outcome[], on = true): string => restingText({ works: 1, total: list.length, resting: on, running: null, list });
    expect(resting([works('A'), left('B', 'stuck'), left('C', 'waits')])).toBe('Taking a break: some of what is left is tried again by itself, the rest waits for you.');
    expect(resting([works('A'), left('B', 'stuck')])).toBe('Taking a break: what is left is stuck and is tried again by itself.');
    expect(resting([works('A'), left('B', 'waits')])).toBe('Nothing is being worked on: what is left waits for you.');
    expect(resting([works('A'), left('B')], false)).toBe('');
    expect(resting([works('A')])).toBe('');
    const looks = restingText({ works: 1, total: 2, looks: 1, resting: true, running: null, list: [works('A'), left('B', 'waits')] });
    expect(looks).toBe('What is left waits for your look. Nothing else waits for that.');
  });
});
