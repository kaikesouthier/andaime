// What an agent's window shows, worked out from the transcript the controller sends: the entries
// gathered across polls, each once and in order, then turned into rows. A tool call and its result
// make one row, so the result lands in the call's row when it arrives.

import { STATE_LABEL } from './agent-model.ts';
import type { Transcript, TranscriptCall, TranscriptEntry } from './types.ts';

/** Entries a window keeps at most; older ones go, and are counted as left out. */
export const KEEP = 1500;
/** Rows a window draws at first, and how many more each "Show earlier" adds: the DOM stays small
 * however long the session runs. */
export const SHOW_ROWS = 120;

export type Row =
  /** The system prompt, the packet, the checkpoint, a message to the agent. */
  | { readonly kind: 'note'; readonly key: string; readonly e: TranscriptEntry }
  /** What the model said, and its reasoning. */
  | { readonly kind: 'say'; readonly key: string; readonly e: TranscriptEntry }
  | { readonly kind: 'call'; readonly key: string; readonly call: TranscriptCall; readonly at: number | null; readonly result: TranscriptEntry | null }
  /** A tool result whose call is not in the window. */
  | { readonly kind: 'result'; readonly key: string; readonly e: TranscriptEntry };

/** An entry's identity: the checkpoint shares its seq with the message after it. */
export const entryKey = (e: TranscriptEntry): string => `${String(e.seq)}.${e.role}.${e.title}`;

/**
 * `have` and `next` together, each entry once (the newer copy), in order: at most `KEEP`, the
 * newest, and how many older ones that left out.
 */
export function mergeEntries(
  have: readonly TranscriptEntry[],
  next: readonly TranscriptEntry[],
): { readonly entries: TranscriptEntry[]; readonly dropped: number } {
  // The usual poll: only newer entries, in order. They go on the end, with no sort.
  const last = have.at(-1)?.seq ?? -Infinity;
  if (next.every((e, i) => e.seq > last && (i === 0 || e.seq > (next[i - 1]?.seq ?? -Infinity)))) {
    const all = have.concat(next);
    const dropped = Math.max(0, all.length - KEEP);
    return { entries: dropped > 0 ? all.slice(dropped) : all, dropped };
  }
  const by = new Map(have.map((e) => [entryKey(e), e]));
  for (const e of next) by.set(entryKey(e), e);
  const all = [...by.values()].sort((a, b) => a.seq - b.seq || Number(a.role !== 'system') - Number(b.role !== 'system'));
  const dropped = Math.max(0, all.length - KEEP);
  return { entries: all.slice(dropped), dropped };
}

/** The newest stored seq, or `null` when there is none yet. */
export function lastSeq(entries: readonly TranscriptEntry[]): number | null {
  const at = entries.reduce((m, e) => Math.max(m, e.seq), -1);
  return at >= 0 ? at : null;
}

export function rows(entries: readonly TranscriptEntry[]): Row[] {
  const results = new Map<string, TranscriptEntry>();
  for (const e of entries) if (e.role === 'tool' && e.call_id !== null) results.set(e.call_id, e);
  const called = new Set<string>();
  const out: Row[] = [];
  for (const e of entries) {
    if (e.role === 'assistant') {
      if (e.text !== '' || e.reasoning !== null) out.push({ kind: 'say', key: `s${String(e.seq)}`, e });
      for (const call of e.calls) {
        called.add(call.id);
        out.push({ kind: 'call', key: `c${String(e.seq)}.${call.id}`, call, at: e.at, result: results.get(call.id) ?? null });
      }
    } else if (e.role === 'tool') {
      if (e.call_id === null || !called.has(e.call_id)) out.push({ kind: 'result', key: `r${String(e.seq)}`, e });
    } else {
      out.push({ kind: 'note', key: `n${entryKey(e)}`, e });
    }
  }
  return out;
}

/** `text` on one line, at most 160 characters. */
export function oneLine(text: string): string {
  const t = text.replace(/\s+/g, ' ').trim();
  return t.length > 160 ? `${t.slice(0, 159)}…` : t;
}

const isRecord = (v: unknown): v is Readonly<Record<string, unknown>> => typeof v === 'object' && v !== null && !Array.isArray(v);
/** The arguments that say most about a call, in this order. */
const TELLING = ['command', 'path', 'pattern', 'query', 'url', 'id', 'title', 'text'];

/** A call's arguments in one line: its command, path or pattern, else its first text, else its JSON. */
export function argSummary(args: string): string {
  let v: unknown;
  try {
    v = JSON.parse(args);
  } catch {
    return oneLine(args);
  }
  if (isRecord(v)) {
    // A `look` call: the pages it shows say more than how they are built.
    if (Array.isArray(v['pages']) && v['pages'].length > 0) return oneLine(v['pages'].join(' '));
    const first = TELLING.map((k) => v[k]).find((x) => typeof x === 'string' && x !== '') ?? Object.values(v).find((x) => typeof x === 'string');
    if (typeof first === 'string') return oneLine(first);
  }
  return oneLine(JSON.stringify(v));
}

/** A call's arguments to read: `key: value` lines, a text of several lines below its key. */
export function argLines(args: string): string {
  let v: unknown;
  try {
    v = JSON.parse(args);
  } catch {
    return args;
  }
  if (!isRecord(v)) return JSON.stringify(v, null, 2);
  return Object.entries(v)
    .map(([k, x]) => (typeof x === 'string' ? (x.includes('\n') ? `${k}:\n${x}` : `${k}: ${x}`) : `${k}: ${JSON.stringify(x)}`))
    .join('\n');
}

/** A message's text in parts: prose, and the code between ``` fences (the language line dropped). */
export function splitCode(text: string): { readonly code: boolean; readonly text: string }[] {
  return text
    .split('```')
    .map((part, i) => (i % 2 === 1 ? { code: true, text: part.replace(/^[\w+-]*\n/, '').replace(/\n$/, '') } : { code: false, text: part.trim() }))
    .filter((p) => p.text !== '');
}

/** The window's line under its title: the session, its task and what the agent does now. */
export function transcriptStatus(t: Transcript): string {
  if (t.session === 0) return 'No session yet: it starts when the agent gets work.';
  const what = `Session ${String(t.session)} · ${t.task === null ? t.kind : `${t.kind} ${t.task}`}`;
  if (t.ended !== '') return `${what} · ended: ${t.ended.replace(/_/g, ' ')}`;
  return `${what} · ${t.state === 'tool' && t.doing !== '' ? t.doing : STATE_LABEL[t.state]}`;
}
