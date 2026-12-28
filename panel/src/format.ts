// Formatting for numbers, durations and times. Pure; the panel's language is English.

import type { When } from './types.ts';

const COUNT = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric' });

/** Rounds to one decimal, as the design's geometry does. */
export function r1(v: number): number {
  return Math.round(v * 10) / 10;
}

/** `part` as a percentage of `total`, 0–100 with one decimal; 0 when `total` is not positive. */
export function pct(part: number, total: number): number {
  if (!(total > 0)) return 0;
  return Math.max(0, Math.min(100, Math.round((part / total) * 1000) / 10));
}

/** A whole number with thousands separators: 1234 → "1,234". */
export function fmtCount(n: number): string {
  return COUNT.format(Math.round(n));
}

/** `n` with the word, singular for exactly one: "1 agent", "26 agents". */
export function plural(n: number, one: string, many = `${one}s`): string {
  return `${fmtCount(n)} ${n === 1 ? one : many}`;
}

/** Run time: "14h 22m", or "2d 3h 5m" from one day on. */
export function fmtElapsed(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 60_000));
  const d = Math.floor(total / 1440);
  const h = Math.floor((total % 1440) / 60);
  const m = total % 60;
  return d > 0 ? `${d}d ${h}h ${m}m` : `${h}h ${m}m`;
}

/** Tokens: "950", "12.4 k", "2.1 M", "8.4 B". */
export function fmtTokens(v: number): string {
  if (v >= 999_950_000) return `${r1(v / 1e9)} B`;
  if (v >= 999_950) return `${r1(v / 1e6)} M`;
  if (v >= 1000) return `${r1(v / 1e3)} k`;
  return fmtCount(v);
}

/** When something happened: "14:15" today, "Dec 17 14:15" before; a label is shown as is. */
export function fmtWhen(at: When | undefined, now: Date): string {
  if (at === undefined) return '';
  if (typeof at === 'string') return at;
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return '';
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  return d.toDateString() === now.toDateString() ? hm : `${DAY.format(d)} ${hm}`;
}

/** A machine-readable `datetime` for a `<time>` element, or `null` for a label. */
export function isoWhen(at: When | undefined): string | null {
  if (typeof at !== 'number') return null;
  const d = new Date(at);
  return Number.isNaN(d.getTime()) ? null : d.toISOString();
}

/** "58 thinking · 64 on tools · 33 queued · 5 paused" */
export function fmtStates(thinking: number, tools: number, queued: number, paused: number): string {
  return `${fmtCount(thinking)} thinking · ${fmtCount(tools)} on tools · ${fmtCount(queued)} queued · ${fmtCount(paused)} paused`;
}

/** Tokens as the context bars show them: 3100 → "3.1k", 950 → "950". */
export function fmtK(tokens: number): string {
  return tokens >= 1000 ? `${r1(tokens / 1000)}k` : fmtCount(tokens);
}

/**
 * A moment as "HH:MM" (with the date when it is not today). The sample run's times are written in
 * UTC, so the demo shows them in UTC and reads the same in every time zone.
 */
export function fmtClock(at: number, now: Date, utc: boolean): string {
  if (!utc) return fmtWhen(at, now);
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return '';
  return `${String(d.getUTCHours()).padStart(2, '0')}:${String(d.getUTCMinutes()).padStart(2, '0')}`;
}

/** How long a turn has waited: "0.4 s", "42 s", "3m 5s". */
export function fmtWait(ms: number): string {
  const s = Math.max(0, ms) / 1000;
  if (s < 10) return `${s.toFixed(1)} s`;
  if (s < 60) return `${Math.floor(s)} s`;
  const m = Math.floor(s / 60);
  return `${m}m ${Math.floor(s - m * 60)}s`;
}

/** 1 → "1st", 2 → "2nd", 13 → "13th", 22 → "22nd". */
export function ordinal(n: number): string {
  const tens = Math.abs(n) % 100;
  const suffix = tens >= 11 && tens <= 13 ? 'th' : (['th', 'st', 'nd', 'rd'][Math.abs(n) % 10] ?? 'th');
  return `${fmtCount(n)}${suffix}`;
}

/** A rate or ratio with at most one decimal: 6 → "6", 1.62 → "1.6". */
export function fmtNum(n: number): string {
  return String(r1(n));
}

// ---- The Fleet and Providers pages --------------------------------------------------------------

/** A span of time in words: "40 s", "12 min", "3 h", "6 days". */
export function fmtSpan(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s} s`;
  const min = Math.floor(s / 60);
  if (min < 60) return `${min} min`;
  const h = Math.floor(min / 60);
  if (h < 48) return `${h} h`;
  return plural(Math.floor(h / 24), 'day');
}

/** How long ago: "just now" under 10 s, else "3 min ago". */
export function fmtAgo(ms: number): string {
  return ms < 10_000 ? 'just now' : `${fmtSpan(ms)} ago`;
}

/** Dollars with cents: 2.3 → "$2.30". */
export function fmtDollars(n: number): string {
  return `$${(Math.round(n * 100) / 100).toFixed(2)}`;
}

/** Megabytes as gigabytes, with one decimal below 10: 16384 → "16", 6554 → "6.4". */
export function fmtGb(mb: number): string {
  const gb = mb / 1024;
  return gb < 10 ? fmtNum(gb) : fmtCount(gb);
}

/**
 * The sample run's "now": 2026-12-18 14:22 UTC. The Fleet and Providers demo files' times are
 * relative to it, so their "3 min ago" and "expires in 6 days" read as the mockup's on any day.
 */
export const DEMO_NOW = Date.UTC(2026, 11, 18, 14, 22);

const UTC_DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });

/** As `fmtWhen`, with the date when it is not `now`'s day; in UTC for the sample run's times. */
export function fmtDate(at: number, now: Date, utc: boolean): string {
  if (!utc) return fmtWhen(at, now);
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return '';
  const hm = fmtClock(at, now, true);
  return UTC_DAY.format(d) === UTC_DAY.format(now) && d.getUTCFullYear() === now.getUTCFullYear() ? hm : `${UTC_DAY.format(d)} ${hm}`;
}
