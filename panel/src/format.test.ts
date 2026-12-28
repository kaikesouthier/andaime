import { describe, expect, it } from 'vitest';
import { DEMO_NOW, fmtAgo, fmtClock, fmtCount, fmtDate, fmtDollars, fmtElapsed, fmtGb, fmtK, fmtNum, fmtSpan, fmtStates, fmtTokens, fmtWait, fmtWhen, isoWhen, ordinal, pct, plural, r1 } from './format.ts';

describe('formatting', () => {
  it('rounds to one decimal', () => {
    expect(r1(47.38)).toBe(47.4);
    expect(r1(-0.04)).toBe(-0);
  });

  it('computes percentages within 0–100', () => {
    expect(pct(55, 64)).toBe(85.9);
    expect(pct(5, 0)).toBe(0);
    expect(pct(70, 64)).toBe(100);
    expect(pct(-1, 64)).toBe(0);
    expect(pct(1, Number.NaN)).toBe(0);
  });

  it('formats counts and plurals', () => {
    expect(fmtCount(1234567)).toBe('1,234,567');
    expect(fmtCount(340.6)).toBe('341');
    expect(plural(1, 'agent')).toBe('1 agent');
    expect(plural(26, 'agent')).toBe('26 agents');
    expect(plural(0, 'cluster')).toBe('0 clusters');
  });

  it('formats run time', () => {
    expect(fmtElapsed((14 * 60 + 22) * 60_000)).toBe('14h 22m');
    expect(fmtElapsed(59_999)).toBe('0h 0m');
    expect(fmtElapsed((26 * 60 + 5) * 60_000)).toBe('1d 2h 5m');
    expect(fmtElapsed(-5)).toBe('0h 0m');
  });

  it('formats tokens per minute', () => {
    expect(fmtTokens(2_100_000)).toBe('2.1 M');
    expect(fmtTokens(999_960)).toBe('1 M');
    expect(fmtTokens(12_400)).toBe('12.4 k');
    expect(fmtTokens(950)).toBe('950');
  });

  it('shows times of today as HH:MM, older ones with the date, labels as they are', () => {
    const now = new Date(2026, 11, 18, 15, 0);
    expect(fmtWhen(new Date(2026, 11, 18, 9, 5).getTime(), now)).toBe('09:05');
    expect(fmtWhen(new Date(2026, 11, 17, 23, 59).getTime(), now)).toBe('Dec 17 23:59');
    expect(fmtWhen('14:15', now)).toBe('14:15');
    expect(fmtWhen(undefined, now)).toBe('');
    expect(fmtWhen(Number.MAX_VALUE, now)).toBe('');
    expect(isoWhen('14:15')).toBeNull();
    expect(isoWhen(0)).toBe('1970-01-01T00:00:00.000Z');
  });

  it('lists agent states', () => {
    expect(fmtStates(58, 64, 33, 5)).toBe('58 thinking · 64 on tools · 33 queued · 5 paused');
  });
});

describe('formatting for the Agents and Tasks pages', () => {
  it('shows tokens in thousands', () => {
    expect(fmtK(3100)).toBe('3.1k');
    expect(fmtK(22_480)).toBe('22.5k');
    expect(fmtK(950)).toBe('950');
  });

  it('shows the sample run’s times in UTC, and real times in local time', () => {
    const at = Date.UTC(2026, 11, 18, 14, 8);
    expect(fmtClock(at, new Date(at), true)).toBe('14:08');
    expect(fmtClock(Number.NaN, new Date(at), true)).toBe('');
    const local = new Date(2026, 11, 18, 9, 5).getTime();
    expect(fmtClock(local, new Date(2026, 11, 18, 15, 0), false)).toBe(fmtWhen(local, new Date(2026, 11, 18, 15, 0)));
  });

  it('shows waits, places in line and rates', () => {
    expect([400, 1800, 9600, 42_000, 185_000, -5].map(fmtWait)).toEqual(['0.4 s', '1.8 s', '9.6 s', '42 s', '3m 5s', '0.0 s']);
    expect([1, 2, 3, 4, 11, 12, 13, 21, 22, 101, 111].map(ordinal)).toEqual([
      '1st',
      '2nd',
      '3rd',
      '4th',
      '11th',
      '12th',
      '13th',
      '21st',
      '22nd',
      '101st',
      '111th',
    ]);
    expect(fmtNum(6)).toBe('6');
    expect(fmtNum(1.62)).toBe('1.6');
  });
});

describe('formatting for the Fleet and Providers pages', () => {
  it('writes spans of time in the largest unit that reads well', () => {
    expect(fmtSpan(-5)).toBe('0 s');
    expect(fmtSpan(40_000)).toBe('40 s');
    expect(fmtSpan(12 * 60_000)).toBe('12 min');
    expect(fmtSpan(3 * 3_600_000)).toBe('3 h');
    expect(fmtSpan(47 * 3_600_000)).toBe('47 h');
    expect(fmtSpan(6 * 86_400_000)).toBe('6 days');
    expect(fmtSpan(2 * 86_400_000)).toBe('2 days');
  });

  it('says “just now” for under ten seconds', () => {
    expect(fmtAgo(9_999)).toBe('just now');
    expect(fmtAgo(180_000)).toBe('3 min ago');
  });

  it('writes dollars with cents, and megabytes as gigabytes', () => {
    expect(fmtDollars(2.3)).toBe('$2.30');
    expect(fmtDollars(31.204)).toBe('$31.20');
    expect(fmtGb(16_384)).toBe('16');
    expect(fmtGb(6554)).toBe('6.4');
    expect(fmtGb(65_536)).toBe('64');
  });

  it('pins the sample run’s clock at 14:22 UTC on its day', () => {
    expect(new Date(DEMO_NOW).toISOString()).toBe('2026-12-18T14:22:00.000Z');
  });
});

describe('dates on the Fleet and Providers pages', () => {
  it('adds the day when it is not today, in UTC for the sample run', () => {
    const now = new Date(DEMO_NOW);
    expect(fmtDate(DEMO_NOW - 9 * 86_400_000, now, true)).toBe('Dec 9 14:22');
    expect(fmtDate(DEMO_NOW - 3_600_000, now, true)).toBe('13:22');
    expect(fmtDate(DEMO_NOW - 365 * 86_400_000, now, true)).toBe('Dec 18 14:22');
    expect(fmtDate(Number.NaN, now, true)).toBe('');
    expect(fmtDate(DEMO_NOW, now, false)).toBe(fmtWhen(DEMO_NOW, now));
  });
});
