// What a project shows of its own work: its few numbers (`docs/progress.json`) and what it found and
// confirmed (`docs/findings/*.jsonl`). The shapes of the controller's answers, and the pure parts of
// how they are shown. Every text in them was written by somebody unknown: it is only ever set as text.

import { fmtCount, fmtDate } from './format.ts';
import { check } from './schema.ts';
import type { Infer, Schema } from './schema.ts';

const num = 'number';
const str = 'string';

const LANDING_SCHEMA = { object: { commit: str, at: num, title: str, task: { optional: str } } } as const satisfies Schema;

export const PROGRESS_SCHEMA = {
  object: {
    file: str,
    present: {
      optional: {
        object: {
          title: str,
          measured: str,
          numbers: {
            array: { object: { label: str, value: num, of: { optional: num }, unit: { optional: str }, target: { optional: num } } },
          },
          bars: { array: { object: { label: str, good: num, bad: num, open: num } } },
          note: { optional: str },
          landing: LANDING_SCHEMA,
        },
      },
    },
    history: { array: { object: { at: num, values: { array: { nullable: num } } } } },
    unread: { optional: { object: { why: str, since: LANDING_SCHEMA } } },
  },
} as const satisfies Schema;

const STATE = { oneOf: ['found', 'confirmed', 'disputed', 'withdrawn'] } as const;

const CHOICES = { array: { object: { name: str, count: num } } } as const;

export const FINDINGS_SCHEMA = {
  object: {
    commit: str,
    total: num,
    states: { object: { found: num, confirmed: num, disputed: num, withdrawn: num } },
    groups: CHOICES,
    results: CHOICES,
    news: { optional: num },
    matching: num,
    offset: num,
    list: {
      array: {
        object: {
          id: str,
          title: str,
          group: { optional: str },
          result: { optional: str },
          state: STATE,
          claimed: { optional: 'boolean' },
          how: { array: str },
          proof: { optional: str },
          links: { array: str },
          at: str,
          seen: {
            optional: {
              object: { count: num, of: str, noun: { optional: str }, query: str, at: str, link: { optional: str } },
            },
          },
          file: str,
          line: num,
          news: { optional: { oneOf: ['new', 'changed'] } },
          asked: { optional: num },
        },
      },
    },
    faults: num,
    told: { array: { object: { file: str, line: { optional: num }, why: str } } },
  },
} as const satisfies Schema;

export type Progress = Infer<typeof PROGRESS_SCHEMA>;
export type ProgressNumber = NonNullable<Progress['present']>['numbers'][number];
export type ProgressBar = NonNullable<Progress['present']>['bars'][number];
export type Landing = NonNullable<Progress['present']>['landing'];
export type Findings = Infer<typeof FINDINGS_SCHEMA>;
export type Finding = Findings['list'][number];
export type FindingState = Finding['state'];
export type Seen = NonNullable<Finding['seen']>;

export function parseProgress(v: unknown): Progress {
  check(v, PROGRESS_SCHEMA);
  return v as Progress;
}

export function parseFindings(v: unknown): Findings {
  check(v, FINDINGS_SCHEMA);
  return v as Findings;
}

// ---- Numbers and times ---------------------------------------------------------------------------

const PLAIN = new Intl.NumberFormat('en-US', { maximumFractionDigits: 2 });
const SMALL = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 3 });

/** A measured number: 12300 → "12,300", 94.2 → "94.2", 0.00123 → "0.00123". */
export function fmtValue(v: number): string {
  return v !== 0 && Math.abs(v) < 0.1 ? SMALL.format(v) : PLAIN.format(v);
}

/** With its unit: "94.2%", "1.8 s". */
export function withUnit(v: number, unit: string | undefined): string {
  if (unit === undefined || unit === '') return fmtValue(v);
  return unit === '%' ? `${fmtValue(v)}%` : `${fmtValue(v)} ${unit}`;
}

const DAY = /^\d{4}-\d{2}-\d{2}$/;
const DAY_NAME = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
const DAY_YEAR = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });
const DAY_LONG = new Intl.DateTimeFormat('en-GB', { month: 'long', day: 'numeric', timeZone: 'UTC' });
const DAY_LONG_YEAR = new Intl.DateTimeFormat('en-GB', { month: 'long', day: 'numeric', year: 'numeric', timeZone: 'UTC' });

/** A day or a moment as a project wrote it: "Dec 26", "Dec 26 14:05". A day is that day everywhere;
 * a moment is shown in the reader's time, or in UTC for the sample. */
export function fmtAt(text: string, now: Date, utc: boolean): string {
  const ms = Date.parse(text);
  if (Number.isNaN(ms)) return text;
  const d = new Date(ms);
  const old = d.getUTCFullYear() !== now.getUTCFullYear();
  if (DAY.test(text)) return (old ? DAY_YEAR : DAY_NAME).format(d);
  return old ? DAY_YEAR.format(d) : fmtDate(ms, now, utc);
}

/** The day of it in a sentence: "26 December", and the year where it is another one. */
export function dayInWords(text: string, now: Date): string {
  const d = new Date(Date.parse(text));
  if (Number.isNaN(d.getTime())) return text;
  return (d.getUTCFullYear() === now.getUTCFullYear() ? DAY_LONG : DAY_LONG_YEAR).format(d);
}

// ---- The numbers over time -----------------------------------------------------------------------

export interface Spark {
  /** The line, in a box of 100 by `height`. */
  readonly line: string;
  /** Where it ends. */
  readonly end: readonly [number, number];
  /** How high the goal is, when it was given. */
  readonly goal: number | null;
  readonly points: readonly { readonly x: number; readonly y: number; readonly at: number; readonly value: number }[];
}

const r = (v: number): number => Math.round(v * 100) / 100;

/** The line of number `i` over the landings; null when it was measured only once. */
export function spark(p: Progress, i: number, height: number): Spark | null {
  const all = p.history.flatMap((h) => {
    const value = h.values[i];
    return value === null || value === undefined ? [] : [{ at: h.at, value }];
  });
  const first = all[0];
  const last = all[all.length - 1];
  if (!first || !last || all.length < 2) return null;
  const target = p.present?.numbers[i]?.target;
  const values = [...all.map((a) => a.value), ...(target === undefined ? [] : [target])];
  const [low, high] = [Math.min(...values), Math.max(...values)];
  const pad = 4;
  const y = (v: number): number => r(high === low ? height / 2 : height - pad - ((v - low) / (high - low)) * (height - 2 * pad));
  // Landings of one moment stand side by side.
  const span = last.at - first.at;
  const points = all.map((a, n) => ({ ...a, x: r(2 + (span > 0 ? (a.at - first.at) / span : n / (all.length - 1)) * 96), y: y(a.value) }));
  return {
    line: points.map((a, n) => `${n === 0 ? 'M' : 'L'}${a.x} ${a.y}`).join(''),
    end: [points[points.length - 1]?.x ?? 0, y(last.value)],
    goal: target === undefined ? null : y(target),
    points,
  };
}

/** The point next to `x`, of 100. */
export function nearest(points: Spark['points'], x: number): Spark['points'][number] | null {
  return points.reduce<Spark['points'][number] | null>((best, p) => (best === null || Math.abs(p.x - x) < Math.abs(best.x - x) ? p : best), null);
}

/** "goal 97%"; "goal: all of them" when the goal is the whole. */
export function goalText(n: ProgressNumber): string {
  if (n.target === undefined) return '';
  return n.target === n.of ? 'goal: all of them' : `goal ${withUnit(n.target, n.unit)}`;
}

/** "88 good, 3 bad, 2 open", without those that are none. */
export function barText(b: ProgressBar): string {
  const parts = ([['good', b.good], ['bad', b.bad], ['open', b.open]] as const).filter(([, n]) => n > 0);
  return parts.length === 0 ? 'none yet' : parts.map(([word, n]) => `${fmtCount(n)} ${word}`).join(', ');
}

// ---- The findings --------------------------------------------------------------------------------

export const STATES: readonly { readonly id: FindingState; readonly label: string }[] = [
  { id: 'confirmed', label: 'Confirmed' },
  { id: 'found', label: 'Found' },
  { id: 'disputed', label: 'Disputed' },
  { id: 'withdrawn', label: 'Withdrawn' },
];

export const stateLabel = (s: FindingState): string => STATES.find((x) => x.id === s)?.label ?? s;

/** What stands over the list of `how`. */
export function howLabel(s: FindingState): string {
  switch (s) {
    case 'confirmed':
      return 'How it was confirmed';
    case 'disputed':
      return 'Why it is disputed';
    case 'withdrawn':
      return 'Why it was withdrawn';
    case 'found':
      return 'What was looked at';
  }
}

/** "12,300 devices seen", or "12,300 seen" where nobody said what they are. */
export function seenShort(s: Seen): string {
  return s.noun === undefined || s.count === 1 ? `${fmtCount(s.count)} seen` : `${fmtCount(s.count)} ${s.noun} seen`;
}

/** "12,300 devices of this model seen on 26 December". It is how many there are to see, never how many
 * have the fault. */
export function seenText(s: Seen, now: Date): string {
  const noun = s.noun === undefined || s.count === 1 ? '' : ` ${s.noun}`;
  return `${fmtCount(s.count)}${noun} of this ${s.of} seen on ${dayInWords(s.at, now)}`;
}

/** The address, if it is one a browser may open; the controller lets no other through. */
export function safeLink(url: string): string | null {
  return /^https?:\/\/[^\s]+$/i.test(url) ? url : null;
}

/** What a link leads to, in short: "example.org/advisories/…". */
export function linkText(url: string): string {
  const text = url.replace(/^https?:\/\/(?:www\.)?/i, '').replace(/\/$/, '');
  return text.length > 60 ? `${text.slice(0, 59)}…` : text;
}

/** Which findings the list shows; what is empty is not asked for. */
export interface Ask {
  readonly state: string;
  readonly group: string;
  readonly result: string;
  readonly q: string;
  readonly question: string;
  readonly sort: string;
}

export const ASK_KEYS = ['state', 'group', 'result', 'q', 'question', 'sort'] as const satisfies readonly (keyof Ask)[];

/** From the page's address; a value it does not know is left out. */
export function askOf(params: URLSearchParams): Ask {
  const get = (key: keyof Ask): string => params.get(key) ?? '';
  return {
    state: STATES.some((s) => s.id === get('state')) ? get('state') : '',
    group: get('group'),
    result: get('result'),
    q: get('q'),
    question: get('question'),
    sort: get('sort') === 'seen' ? 'seen' : '',
  };
}

/** "13 findings", "3 of 13 findings". */
export function countText(f: Pick<Findings, 'matching' | 'total'>): string {
  const all = `${fmtCount(f.total)} ${f.total === 1 ? 'finding' : 'findings'}`;
  return f.matching === f.total ? all : `${fmtCount(f.matching)} of ${all}`;
}

/** "3 new or changed since your last visit"; empty when nothing is. */
export function newsText(f: Findings): string {
  return f.news === undefined || f.news === 0 ? '' : `${fmtCount(f.news)} new or changed since your last visit`;
}

/** "2 lines cannot be read and are left out". */
export function faultText(f: Findings): string {
  return `${fmtCount(f.faults)} ${f.faults === 1 ? 'entry cannot be read and is' : 'entries cannot be read and are'} left out`;
}

// ---- Since when a finding is new -----------------------------------------------------------------

/** What this browser saw of a project's findings: the commit a visit compares with, the last one it
 * was shown, and when. */
export interface Visit {
  readonly since: string;
  readonly last: string;
  readonly at: number;
}

const VISITS_KEY = 'andaime-findings';
const VISITS_MAX = 30;
/** After such a pause it is another visit. */
const VISIT_GAP_MS = 30 * 60_000;

function readVisits(storage: Storage | null): Readonly<Record<string, Visit>> {
  try {
    const all: unknown = JSON.parse(storage?.getItem(VISITS_KEY) ?? '{}');
    if (typeof all !== 'object' || all === null) return {};
    const is = (v: unknown): v is Visit =>
      typeof v === 'object' && v !== null && 'since' in v && 'last' in v && 'at' in v && typeof v.since === 'string' && typeof v.last === 'string' && typeof v.at === 'number';
    return Object.fromEntries(Object.entries(all).filter((e): e is [string, Visit] => is(e[1])));
  } catch {
    return {};
  }
}

/** The commit whose findings the owner knows; null at the first visit, when nothing is marked. */
export function knownCommit(storage: Storage | null, project: string, now: number): string | null {
  const v = readVisits(storage)[project];
  if (!v) return null;
  return now - v.at > VISIT_GAP_MS ? v.last : v.since;
}

/** Remembers that the findings of `commit` were shown, compared with those of `known`. */
export function rememberVisit(storage: Storage | null, project: string, known: string | null, commit: string, now: number): void {
  const others = Object.entries(readVisits(storage)).filter(([p]) => p !== project);
  const newest = others.sort((a, b) => b[1].at - a[1].at).slice(0, VISITS_MAX - 1);
  try {
    storage?.setItem(VISITS_KEY, JSON.stringify(Object.fromEntries([[project, { since: known ?? commit, last: commit, at: now }], ...newest])));
  } catch {
    // Without storage nothing is marked as new.
  }
}

// ---- Loading ------------------------------------------------------------------------------------

/** After a failed load it is tried again with the first live message after this. */
const AGAIN_MS = 15_000;

export interface Follow {
  /** What main has now; `undefined` when it has none of it. */
  update(stamp: string | undefined): void;
}

/** Loads something when its stamp in the Overview changes, and once more when it changed meanwhile.
 * `show` gets null when there is nothing; `failed` leaves what was shown before. */
export function follow<T>(o: {
  readonly load: () => Promise<T>;
  readonly show: (data: T | null) => void;
  readonly failed: (e: unknown) => void;
  readonly now: () => number;
}): Follow {
  let wanted: string | undefined;
  let shown: string | undefined;
  let busy = false;
  let failedAt: number | null = null;
  const start = (): void => {
    if (busy || wanted === undefined || wanted === shown) return;
    if (failedAt !== null && o.now() - failedAt < AGAIN_MS) return;
    const stamp = wanted;
    busy = true;
    o.load()
      .then(
        (data) => {
          failedAt = null;
          if (wanted === undefined) return;
          shown = stamp;
          o.show(data);
        },
        (e: unknown) => {
          failedAt = o.now();
          if (wanted !== undefined) o.failed(e);
        },
      )
      .finally(() => {
        busy = false;
        start();
      });
  };
  return {
    update(stamp) {
      const before = wanted;
      wanted = stamp;
      if (stamp !== before) failedAt = null;
      if (stamp === undefined) {
        shown = undefined;
        if (before !== undefined) o.show(null);
        return;
      }
      start();
    },
  };
}
