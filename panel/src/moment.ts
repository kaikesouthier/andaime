// Moments as the Network, Playbooks and Settings pages write them. The sample run's times are
// written in UTC, so the demo shows them in UTC and reads the same in every time zone.

import { fmtClock } from './format.ts';

/** "14:21:07" */
export function clockSecs(at: number, utc: boolean): string {
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return '';
  const parts = utc ? [d.getUTCHours(), d.getUTCMinutes(), d.getUTCSeconds()] : [d.getHours(), d.getMinutes(), d.getSeconds()];
  return parts.map((n) => String(n).padStart(2, '0')).join(':');
}

/** "14:15" today, else with the day: "17 Dec, 20:00". */
export function when(at: number, now: Date, utc: boolean): string {
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return '';
  const time = utc
    ? fmtClock(at, now, true)
    : `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  const day = (x: Date): string => (utc ? x.toISOString().slice(0, 10) : x.toDateString());
  if (day(d) === day(now)) return time;
  const date = d.toLocaleDateString('en-GB', { day: 'numeric', month: 'short', ...(utc ? { timeZone: 'UTC' } : {}) });
  return `${date}, ${time}`;
}

/** "today", else the day alone: "17 Dec". */
export function onDay(at: number, now: Date, utc: boolean): string {
  const text = (d: Date): string => d.toLocaleDateString('en-GB', { day: 'numeric', month: 'short', year: 'numeric', ...(utc ? { timeZone: 'UTC' } : {}) });
  const day = text(new Date(at));
  return day === text(now) ? 'today' : day.replace(/ \d{4}$/, '');
}
