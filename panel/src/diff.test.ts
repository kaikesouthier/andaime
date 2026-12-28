import { describe, expect, it } from 'vitest';
import { diffLines, diffStats, withContext } from './diff.ts';
import type { DiffLine } from './diff.ts';

const ops = (lines: readonly DiffLine[]): string => lines.map((l) => `${l.op === 'same' ? ' ' : l.op === 'add' ? '+' : '-'}${l.text}`).join('|');

describe('diffLines', () => {
  it('keeps the same text as unchanged lines, with or without a final newline', () => {
    expect(ops(diffLines('a\nb\n', 'a\nb'))).toBe(' a| b');
    expect(diffLines('', '')).toEqual([]);
  });

  it('marks added and removed lines in place', () => {
    expect(ops(diffLines('a\nb\nc\n', 'a\nx\nb\nc\n'))).toBe(' a|+x| b| c');
    expect(ops(diffLines('a\nb\nc\n', 'a\nc\n'))).toBe(' a|-b| c');
    expect(ops(diffLines('', 'a\nb\n'))).toBe('+a|+b');
    expect(ops(diffLines('a\n', ''))).toBe('-a');
  });

  it('reads a changed line as old, then new', () => {
    expect(ops(diffLines('a\nold\nz\n', 'a\nnew\nz\n'))).toBe(' a|-old|+new| z');
    expect(ops(diffLines('one\ntwo\n', 'uno\ndos\n'))).toBe('-one|-two|+uno|+dos');
  });

  it('finds the longest run in common between the changes', () => {
    const lines = diffLines('a\nb\nc\nd\ne\n', 'b\nc\nX\nd\nY\n');
    expect(ops(lines)).toBe('-a| b| c|+X| d|-e|+Y');
    expect(diffStats(lines)).toEqual({ added: 2, removed: 2 });
  });

  it('shows a very long change as removed, then added, without a huge table', () => {
    const a = Array.from({ length: 2500 }, (_, i) => `a${i}`).join('\n');
    const b = Array.from({ length: 2500 }, (_, i) => `b${i}`).join('\n');
    const lines = diffLines(`head\n${a}\ntail`, `head\n${b}\ntail`);
    expect(lines[0]).toEqual({ op: 'same', text: 'head' });
    expect(lines.at(-1)).toEqual({ op: 'same', text: 'tail' });
    expect(diffStats(lines)).toEqual({ added: 2500, removed: 2500 });
    expect(lines[1]?.op).toBe('del');
    expect(lines[2501]?.op).toBe('add');
  });
});

describe('withContext', () => {
  const same = (n: number, from = 0): DiffLine[] => Array.from({ length: n }, (_, i) => ({ op: 'same', text: `s${from + i}` }));

  it('folds unchanged runs beyond the context into one skip', () => {
    const lines: DiffLine[] = [...same(10), { op: 'add', text: 'new' }, ...same(10, 10)];
    const rows = withContext(lines, 3);
    expect(rows[0]).toEqual({ op: 'skip', n: 7 });
    expect(rows.slice(1, 4).map((r) => (r.op === 'skip' ? '' : r.text))).toEqual(['s7', 's8', 's9']);
    expect(rows[4]).toEqual({ op: 'add', text: 'new' });
    expect(rows.at(-1)).toEqual({ op: 'skip', n: 7 });
    expect(rows).toHaveLength(9);
  });

  it('keeps everything when the changes are close, and skips all of an unchanged text', () => {
    const lines: DiffLine[] = [{ op: 'del', text: 'a' }, ...same(4), { op: 'add', text: 'b' }];
    expect(withContext(lines, 3)).toEqual(lines);
    expect(withContext(same(5))).toEqual([{ op: 'skip', n: 5 }]);
  });
});
