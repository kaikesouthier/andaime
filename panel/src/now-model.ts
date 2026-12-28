// The Overview at a glance: one line that says what goes on now, how many things need the owner,
// and the names of the project's pages. Pure, for tests.

import { fmtCount, plural } from './format.ts';
import { markOf, restingText, taskOf } from './outcome-model.ts';
import type { Outcome, Outcomes, Overview, Seats } from './types.ts';

/** How the line is drawn: work goes on, it waits for the owner, nothing happens, or it is done. */
export type NowTone = 'go' | 'wait' | 'rest' | 'done';

export interface NowLine {
  readonly tone: NowTone;
  /** One word or two that stand out: "Building". */
  readonly head: string;
  readonly text: string;
}

/** The widest a phone is, in pixels. */
const PHONE = 480;

/** A shorter first part than this says too little alone. */
const GIST_MIN = 12;

/** The first thing a long sentence says: "Signing out ends the session" of "Signing out ends the
 * session: the dashboard is closed, also for a copy of the old session cookie." */
export function gist(says: string): string {
  const text = says.trim().replace(/\.$/, '');
  const cut = /[:;] |\. | \(|, (?:and|but|so|also) /g;
  for (const m of text.matchAll(cut)) if (m.index >= GIST_MIN) return text.slice(0, m.index);
  return text;
}

/** The outcome it is about now: tried, worked on, its test written, or next in line; null when none
 * is left to do. */
export function current(o: Outcomes): Outcome | null {
  const left = o.list.filter((x) => markOf(x) !== 'works');
  return (
    o.list.find((x) => x.id === o.running?.id) ??
    left.find((x) => x.slice !== null) ??
    left.find((x) => taskOf(x) !== null) ??
    left.find((x) => markOf(x) !== 'waits' && markOf(x) !== 'stuck') ??
    null
  );
}

/** What it needs next, in a few words: the first step that does not work. */
function next(o: Outcome): string {
  return gist(o.steps.find((s) => s.ok !== true)?.says ?? o.says);
}

/** `idle`: the project was made and not started yet. */
export function nowLine(o: Overview, paused: boolean, idle = false): NowLine {
  if (o.project.done_at !== undefined) {
    const text = o.outcomes && looksText(o.outcomes) !== '' ? goalsLabel(o.outcomes) : gist(o.project.done_summary ?? '');
    return { tone: 'done', head: 'Done', text };
  }
  if (idle) return { tone: 'rest', head: 'Not started', text: o.brief ? 'It begins with your brief once you start it' : 'Write its brief in Project settings, then start it' };
  if (paused) return { tone: 'rest', head: 'Paused', text: 'Nothing is worked on until you resume' };
  const plan = o.planning;
  if (plan?.holds) {
    const documents = plural(plan.state === 'plan' ? plan.done : plan.total, 'document');
    const text = plan.state === 'plan' ? `One plan is made of ${documents}` : `${fmtCount(plan.done)} of ${documents}`;
    return { tone: 'go', head: 'Planning', text };
  }
  const all = o.outcomes;
  if (!all || all.list.length === 0) {
    if (o.brief?.state === 'stuck') return { tone: 'wait', head: 'Waiting', text: 'Your brief did not become a list of goals' };
    if (o.brief) return { tone: 'go', head: 'Reading your brief', text: 'The list of goals comes next' };
    const n = o.agents.thinking + o.agents.tools + o.agents.queued;
    return n > 0 ? { tone: 'go', head: 'Working', text: plural(n, 'agent') } : { tone: 'rest', head: 'Quiet', text: 'No agent is at work' };
  }
  if (all.works >= all.total) return { tone: 'done', head: 'Everything works', text: '' };
  const it = current(all);
  // What only the owner can judge comes last: they are asked once the rest is good.
  if (!it && !all.resting) return { tone: 'go', head: 'Finishing', text: 'You are asked for a look when it is ready' };
  if (!it || all.resting) return { tone: 'wait', head: 'Waiting', text: restingText(all) };
  if (all.running?.id === it.id) return { tone: 'go', head: 'Trying it out', text: gist(it.says) };
  // Nobody can start on what was never tried: there is nothing yet that says what is missing.
  if (it.slice === null && markOf(it) === 'untested') {
    return taskOf(it) ? { tone: 'go', head: 'Writing its test', text: gist(it.says) } : { tone: 'wait', head: 'Next', text: gist(it.says) };
  }
  const n = all.list.filter((x) => x.slice !== null && markOf(x) !== 'works').length;
  if (n > 1) return { tone: 'go', head: 'Building', text: `${fmtCount(n)} goals at once` };
  const head = it.slice === null ? 'Planning' : it.slice.state === 'gate' ? 'Checking' : 'Building';
  return { tone: 'go', head, text: next(it) };
}

/** The outcomes that wait for something the owner can say now. */
export function asks(o: Overview): readonly Outcome[] {
  return o.outcomes?.list.filter((x) => x.asks) ?? [];
}

/** "2 things need you"; empty when nothing does. */
export function needsText(o: Overview): string {
  const n = (o.desk?.decisions.length ?? 0) + asks(o).length + o.attention.length;
  return n === 0 ? '' : `${plural(n, 'thing')} ${n === 1 ? 'needs' : 'need'} you`;
}

/** "Every goal": one segment each, those that work first and those that wait for the owner last. */
export type GoalMark = 'ok' | 'at' | 'rest' | 'you';

const GOAL_ORDER: readonly GoalMark[] = ['ok', 'at', 'rest', 'you'];

export function goalMarks(o: Outcomes): readonly GoalMark[] {
  const it = current(o);
  const marks = o.list.map((x): GoalMark => {
    const mark = markOf(x);
    if (mark === 'works') return 'ok';
    if (mark === 'waits') return 'you';
    // One that is stuck is tried again by itself: nobody waits for the owner.
    return x === it || x.slice !== null || mark === 'broke' ? 'at' : 'rest';
  });
  return marks.sort((a, b) => GOAL_ORDER.indexOf(a) - GOAL_ORDER.indexOf(b));
}

/** "2 wait for your look"; empty when none does. */
export function looksText(o: Pick<Outcomes, 'looks'>): string {
  const n = o.looks ?? 0;
  return n === 0 ? '' : `${fmtCount(n)} ${n === 1 ? 'waits' : 'wait'} for your look`;
}

/** "2 of 18 work", or "17 of 19 work, 2 wait for your look". */
export function goalsLabel(o: Outcomes): string {
  const looks = looksText(o);
  return `${fmtCount(o.works)} of ${fmtCount(o.total)} ${o.total === 1 ? 'works' : 'work'}${looks === '' ? '' : `, ${looks}`}`;
}

/** "8 agents work, 22 are free: 2 goals are being built, nothing else is left to do". */
export function seatsText(s: Seats | undefined): string {
  if (!s || s.total === 0) return '';
  const held = s.total - s.working - s.free;
  const parts = [s.working === 0 ? 'No agent works' : `${plural(s.working, 'agent')} ${s.working === 1 ? 'works' : 'work'}`];
  if (s.free > 0) parts.push(`${fmtCount(s.free)} ${s.free === 1 ? 'is' : 'are'} free`);
  if (held > 0) parts.push(`${fmtCount(held)} on hold`);
  return `${parts.join(', ')}${s.free === 0 || s.why === '' ? '' : `: ${s.why}`}`;
}

/** What a person calls a page: "Home", "Pricing", "Account, profile". */
export function pageName(path: string): string {
  const words = path.split('/').filter((p) => p !== '');
  const text = words.map((w) => w.replace(/[-_]+/g, ' ')).join(', ');
  return text === '' ? 'Home' : text.charAt(0).toUpperCase() + text.slice(1);
}

/** The narrow picture of a page, where it was also seen wide: how it looks on a phone. */
export function phonePicture<P extends { readonly label: string }>(pictures: readonly P[]): P | null {
  const wide = (p: P): number => Number(/ at (\d+) px/.exec(p.label)?.[1] ?? Infinity);
  return pictures.slice(1).find((p) => wide(p) <= PHONE) ?? null;
}

/** In how many columns a long page was laid out in its picture: "…, in 2 columns to read from left…". */
export function columnsOf(label: string): number {
  return Number(/, in (\d+) columns/.exec(label)?.[1] ?? 1);
}
