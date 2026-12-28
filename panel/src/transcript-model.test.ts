import { describe, expect, it } from 'vitest';
import { TRANSCRIPT } from './test/demo.ts';
import { KEEP, argLines, argSummary, lastSeq, mergeEntries, oneLine, rows, splitCode, transcriptStatus } from './transcript-model.ts';
import type { TranscriptEntry } from './types.ts';

const entry = (seq: number, patch: Partial<TranscriptEntry> = {}): TranscriptEntry => ({
  seq,
  at: null,
  role: 'assistant',
  title: '',
  folded: false,
  text: `turn ${String(seq)}`,
  reasoning: null,
  calls: [],
  call_id: null,
  tool: null,
  ...patch,
});

describe('a transcript', () => {
  it('gathers entries across reads, each once and in order, the newest kept', () => {
    const a = mergeEntries([], [entry(-1, { role: 'system', title: 'System prompt' }), entry(0, { role: 'user' }), entry(2)]);
    expect(a.entries.map((e) => e.seq)).toEqual([-1, 0, 2]);
    // The checkpoint shares its seq with the message after it, and goes first.
    const b = mergeEntries(a.entries, [entry(3), entry(2, { text: 'again' }), entry(3, { role: 'system', title: 'Checkpoint' })]);
    expect(b.entries.map((e) => `${String(e.seq)}${e.role}`)).toEqual(['-1system', '0user', '2assistant', '3system', '3assistant']);
    expect(b.entries[2]?.text).toBe('again');
    expect(b.dropped).toBe(0);
    expect(lastSeq(b.entries)).toBe(3);
    expect(lastSeq([entry(-1, { role: 'system' })])).toBeNull();
    const many = mergeEntries([], Array.from({ length: KEEP + 3 }, (_, i) => entry(i)));
    expect(many.dropped).toBe(3);
    expect(many.entries[0]?.seq).toBe(3);
  });

  it('adds newer entries on the end, keeping the ones it had', () => {
    const had = [entry(1), entry(2)];
    const next = mergeEntries(had, [entry(3), entry(4)]);
    expect(next.entries.map((e) => e.seq)).toEqual([1, 2, 3, 4]);
    expect(next.entries[0]).toBe(had[0]);
    expect(mergeEntries(had, []).entries).toEqual(had);
    const full = mergeEntries(Array.from({ length: KEEP }, (_, i) => entry(i)), [entry(KEEP), entry(KEEP + 1)]);
    expect([full.entries.length, full.dropped, full.entries[0]?.seq]).toEqual([KEEP, 2, 2]);
  });

  it('puts each tool result in the row of its call', () => {
    const r = rows(TRANSCRIPT.entries);
    expect(r.map((x) => x.kind).join(' ')).toBe('note note say call call say call say call call call say call call note say call');
    const first = r[3];
    expect(first?.kind === 'call' ? [first.call.name, first.result?.seq] : null).toEqual(['glob', 2]);
    const last = r[16];
    expect(last?.kind === 'call' ? last.result : 'no call').toBeNull();
    // A result whose call is gone has a row of its own.
    expect(rows([entry(9, { role: 'tool', call_id: 'c1', tool: 'shell' })]).map((x) => x.kind)).toEqual(['result']);
  });

  it('sums a call up in a line and writes its arguments out to read', () => {
    expect(argSummary('{"path":"a.rs","content":"x"}')).toBe('a.rs');
    expect(argSummary('{"command":"cargo test","timeout":600}')).toBe('cargo test');
    expect(argSummary('{"n":3}')).toBe('{"n":3}');
    expect(argSummary('{"note":"free text"}')).toBe('free text');
    expect(argSummary('not json')).toBe('not json');
    expect(argLines('{"path":"a.rs","content":"one\\ntwo","n":3}')).toBe('path: a.rs\ncontent:\none\ntwo\nn: 3');
    expect(argLines('[1,2]')).toBe('[\n  1,\n  2\n]');
    expect(argLines('{oops')).toBe('{oops');
    expect(oneLine(`a\n  b ${'x'.repeat(200)}`)).toHaveLength(160);
    expect(oneLine('a\n  b')).toBe('a b');
  });

  it('keeps code blocks apart from the prose', () => {
    expect(splitCode('Look:\n\n```rust\nfn main() {}\n```\nDone.')).toEqual([
      { code: false, text: 'Look:' },
      { code: true, text: 'fn main() {}' },
      { code: false, text: 'Done.' },
    ]);
    expect(splitCode('plain')).toEqual([{ code: false, text: 'plain' }]);
  });

  it('says where the session is', () => {
    expect(transcriptStatus(TRANSCRIPT)).toBe('Session 4 · task T-203 · cargo test -p panel-api (2m 10s)');
    expect(transcriptStatus({ ...TRANSCRIPT, kind: 'review', task: null, state: 'thinking' })).toBe('Session 4 · review · thinking');
    expect(transcriptStatus({ ...TRANSCRIPT, ended: 'task_done' })).toBe('Session 4 · task T-203 · ended: task done');
    expect(transcriptStatus({ ...TRANSCRIPT, session: 0 })).toBe('No session yet: it starts when the agent gets work.');
  });
});
