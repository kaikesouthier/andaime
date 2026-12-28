// What the "What works" card says, computed from the controller's outcomes: each outcome's mark, its
// line in plain words, its bar, what is being done about it, and which ones fold away. Pure, for
// tests. A state or a result this panel does not know falls back to what the steps show.

import { fmtAgo, fmtCount, plural } from './format.ts';
import type { Outcome, OutcomeSlice, Outcomes } from './types.ts';

/** How an outcome is drawn. */
export type OutcomeMark = 'works' | 'broke' | 'to_do' | 'stuck' | 'waits' | 'untested';

/** What a screen reader hears before the outcome's sentence. */
export const MARK_LABEL: Readonly<Record<OutcomeMark, string>> = {
  works: 'Works',
  broke: 'Broke',
  to_do: 'Does not work yet',
  stuck: 'Stuck',
  waits: 'Waits for you',
  untested: 'Not tried yet',
};

/** One step of the bar: works, the one it stops at, or not there yet. */
export type StepMark = 'ok' | 'at' | 'rest';

export const STEP_LABEL: Readonly<Record<StepMark, string>> = {
  ok: 'works',
  at: 'does not work yet',
  rest: 'not reached yet',
};

/** Above this many outcomes, the working ones fold into one line. */
export const FOLD_OVER = 5;

/** So many of the outcomes nobody tried yet show as rows: the ones that come next. */
const NEXT_SHOWN = 2;

export function markOf(o: Outcome): OutcomeMark {
  switch (o.state) {
    case 'works':
    case 'broke':
    case 'to_do':
    case 'stuck':
    case 'waits':
    case 'untested':
      return o.state;
    default:
      return o.at === null ? 'untested' : 'to_do';
  }
}

/** The step the last run stopped at, or -1: the first that is wrong. */
export function stopsAt(o: Outcome): number {
  const wrong = o.steps.findIndex((s) => s.ok === false);
  if (wrong >= 0) return wrong;
  return o.result === 'wrong' || o.result === 'could_not_act' ? o.steps.findIndex((s) => s.ok !== true) : -1;
}

export function stepMarks(o: Outcome): readonly StepMark[] {
  const at = stopsAt(o);
  return o.steps.map((s, i) => (i === at ? 'at' : s.ok === true ? 'ok' : 'rest'));
}

/** The bar in words: "2 of 6 steps work". */
export function barLabel(o: Outcome): string {
  const n = o.steps.length;
  return `${fmtCount(o.steps.filter((s) => s.ok === true).length)} of ${fmtCount(n)} ${n === 1 ? 'step works' : 'steps work'}`;
}

/** "Proxmox", "Proxmox and Stripe", "Proxmox, Stripe and the mail server". */
export function listed(names: readonly string[]): string {
  const last = names.at(-1) ?? '';
  return names.length < 2 ? last : `${names.slice(0, -1).join(', ')} and ${last}`;
}

/** "tried 12 min ago, before the latest changes, with a stand-in for Proxmox"; empty before the first run. */
export function triedText(o: Outcome, now: number): string {
  if (o.at === null) return '';
  const tried = `tried ${fmtAgo(now - o.at)}${o.current ? '' : ', before the latest changes'}`;
  if (o.stand_ins.length === 0) return tried;
  return `${tried}${o.current ? '' : ','} with a stand-in for ${listed(o.stand_ins)}`;
}

/** An outcome's line: `head` stands out, `rest` follows it directly, `meta` is a quiet second part. */
export interface StatusLine {
  readonly head: string;
  readonly rest: string;
  readonly meta: string;
}

const capital = (s: string): string => s.charAt(0).toUpperCase() + s.slice(1);

function headAndRest(o: Outcome): readonly [head: string, rest: string] {
  const at = stopsAt(o);
  const step = o.steps[at];
  const nth = `step ${fmtCount(at + 1)} of ${fmtCount(o.steps.length)}`;
  const mark = markOf(o);
  switch (mark) {
    case 'works':
      return ['Works', ''];
    case 'stuck':
    case 'waits':
      if (o.why !== '') return [MARK_LABEL[mark], `: ${o.why}`];
      return step ? [`${MARK_LABEL[mark]} at ${nth}`, `: ${step.says}`] : [MARK_LABEL[mark], ''];
    case 'broke':
      if (o.result === 'not_started') return ['Broke', ': the product does not start any more'];
      return step ? ['Broke', `: ${nth} worked before (${step.says})`] : ['Broke', ': it worked before'];
    case 'untested':
      return ['Not tried yet', ''];
    case 'to_do':
      break;
  }
  if (o.result === 'not_started') return ['The product does not start yet', ''];
  if (o.result === 'broken') return ['The test itself failed, not the product', ''];
  if (step && o.result === 'could_not_act') return [`Nobody can get through ${nth} yet`, `: ${step.says}`];
  if (step) return [`${capital(nth)} does not work yet`, `: ${step.says}`];
  if (o.at === null) return ['Not tried yet', ''];
  return [o.steps.length > 0 && o.steps.every((s) => s.ok === true) ? 'Every step worked' : 'Does not work yet', ''];
}

export function statusLine(o: Outcome, now: number): StatusLine {
  const [head, rest] = headAndRest(o);
  const tried = triedText(o, now);
  if (tried === '') return { head, rest, meta: '' };
  // "Works, tried 12 min ago" reads as one; a step's own words end first.
  return markOf(o) === 'works' ? { head, rest: `, ${tried}`, meta: '' } : { head, rest, meta: capital(tried) };
}

/** The task that is on it: a piece of work, else the one that writes its test. */
export function taskOf(o: Outcome): OutcomeSlice | null {
  return o.slice ?? o.writing ?? null;
}

/** What is being done about it, after the link to that task; empty when nothing is. */
export function doingText(o: Outcome): string {
  if (o.slice) return sliceText(o.slice);
  if (!o.writing) return '';
  const { agent, state } = o.writing;
  return agent === null || state !== 'running' ? 'its test is written next' : `${agent} writes its test`;
}

/** How a piece of work stands: "builder-03 is working on it". */
export function sliceText(s: OutcomeSlice): string {
  switch (s.state) {
    case 'running':
      return s.agent === null ? 'being worked on' : `${s.agent} is working on it`;
    case 'waiting':
    case 'ready':
      return 'next in line';
    case 'gate':
      return 'finished, being checked';
    case 'sent_back':
      return s.agent === null ? 'sent back to be corrected' : `sent back, ${s.agent} corrects it`;
    case 'paused':
      return 'on hold';
    case 'merged':
      return 'done, the next try will tell';
    default:
      return s.agent === null ? '' : `${s.agent} has it`;
  }
}

/** Where the detail goes: under the step it is about, or above them all when no step was the matter. */
export function detailStep(o: Outcome): number {
  if (o.detail === '' || o.result === 'not_started' || o.result === 'broken') return -1;
  return o.steps.findIndex((s) => s.ok !== true);
}

/** The facts under an opened outcome's steps. */
export function factsText(o: Outcome): string {
  const facts: string[] = [];
  if (o.stand_ins.length > 0) {
    facts.push(`A stand-in plays ${listed(o.stand_ins)}: the real ${o.stand_ins.length === 1 ? 'service is' : 'services are'} not used.`);
  }
  // What only the owner can judge is never tried: they said yes to it.
  if (o.commit !== '') facts.push(`${o.at === null ? 'You said yes to' : 'Tried on'} version ${o.commit}.`);
  if (o.faults) facts.push(`Its test was tried on ${plural(o.faults, 'wrong product')} and noticed ${o.faults === 1 ? 'it' : 'every one'}.`);
  if (o.tries > 1 && markOf(o) !== 'works') facts.push(`${fmtCount(o.tries)} pieces of work so far without a new step working.`);
  return facts.join(' ');
}

export interface OutcomeRows {
  readonly shown: readonly Outcome[];
  /** Those nobody tried yet, beyond the next ones, folded into one line. */
  readonly later: readonly Outcome[];
  /** The working ones, folded into one line. */
  readonly folded: readonly Outcome[];
}

/** The rows of a list; `trying` is the outcome being tried now, which never folds as an untried one. */
export function outcomeRows(list: readonly Outcome[], trying?: string): OutcomeRows {
  if (list.length <= FOLD_OVER) return { shown: list, later: [], folded: [] };
  // One alone would take the line its fold takes.
  const fold = (rows: readonly Outcome[]): readonly Outcome[] => (rows.length < 2 ? [] : rows);
  const folded = fold(list.filter((o) => markOf(o) === 'works'));
  const later = fold(list.filter((o) => markOf(o) === 'untested' && taskOf(o) === null && o.id !== trying).slice(NEXT_SHOWN));
  const away = new Set([...folded, ...later]);
  return { shown: list.filter((o) => !away.has(o)), later, folded };
}

/** "14 more not tried yet". */
export function laterLabel(rows: OutcomeRows): string {
  return `${fmtCount(rows.later.length)} more not tried yet`;
}

/** "4 more work", or "All 8 work" when nothing else is left. */
export function foldLabel(rows: OutcomeRows): string {
  const n = fmtCount(rows.folded.length);
  return rows.shown.length + rows.later.length === 0 ? `All ${n} work` : `${n} more work`;
}

/** Why nothing moves, when nothing does. */
export function restingText(o: Outcomes): string {
  if (!o.resting || o.works >= o.total) return '';
  const left = o.list.map(markOf).filter((m) => m !== 'works');
  if (o.works + (o.looks ?? 0) >= o.total) return 'What is left waits for your look. Nothing else waits for that.';
  if (left.length > 0 && left.every((m) => m === 'waits')) return 'Nothing is being worked on: what is left waits for you.';
  if (left.length > 0 && left.every((m) => m === 'stuck')) return 'Taking a break: what is left is stuck and is tried again by itself.';
  return 'Taking a break: some of what is left is tried again by itself, the rest waits for you.';
}
