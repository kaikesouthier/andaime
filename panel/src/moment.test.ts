import { describe, expect, it } from 'vitest';
import { clockSecs, when } from './moment.ts';

const at = (d: number, h: number, m: number, s = 0): number => Date.UTC(2026, 11, d, h, m, s);

describe('moments', () => {
  it('write a clock with seconds', () => {
    expect(clockSecs(at(18, 14, 5, 7), true)).toBe('14:05:07');
    expect(clockSecs(Number.NaN, true)).toBe('');
    const local = new Date(at(18, 14, 5, 7));
    expect(clockSecs(local.getTime(), false)).toBe(
      [local.getHours(), local.getMinutes(), local.getSeconds()].map((n) => String(n).padStart(2, '0')).join(':'),
    );
  });

  it('write today as a time, and another day with its date', () => {
    const now = new Date(at(18, 14, 41));
    expect(when(at(18, 6, 40), now, true)).toBe('06:40');
    expect(when(at(17, 20, 0), now, true)).toBe('17 Dec, 20:00');
    expect(when(Number.NaN, now, true)).toBe('');
    expect(when(now.getTime() - 60_000, now, false)).toMatch(/^\d\d:\d\d$/);
    expect(when(now.getTime() - 3 * 86_400_000, now, false)).toMatch(/^\d{1,2} \w{3}, \d\d:\d\d$/);
  });
});
