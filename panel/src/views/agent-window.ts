// An agent's floating window: its current session as a transcript, kept live by polling. What
// the model said reads as text with its code blocks; its reasoning sits folded and dimmer above
// it; each tool call is one line (the tool and its main argument) that opens to the arguments and
// the result, with the pictures it returned small under it. The transcript follows new entries while it is scrolled to the end; scrolled up, it
// stays put and offers a "Jump to latest" pill instead.
//
// While the model answers, the turn in flight grows at the bottom: its text and the tool calls
// as they form, then its thinking, open and dimmed, at the very bottom as it thinks, with a
// typing indicator. Once the turn is stored it comes as an entry like the others, its thinking
// folded.
//
// A long session stays cheap: a poll only adds rows (an unchanged row is not touched again), only
// the newest `SHOW_ROWS` rows are drawn until "Show earlier" asks for more, and the indicators
// animate opacity alone, which the compositor runs without the page.

import { STATE_LABEL } from '../agent-model.ts';
import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { plural } from '../format.ts';
import { SHOW_ROWS, argLines, argSummary, lastSeq, mergeEntries, oneLine, rows, splitCode, transcriptStatus } from '../transcript-model.ts';
import type { Row } from '../transcript-model.ts';
import type { LiveTurn, Transcript, TranscriptEntry, TranscriptPicture } from '../types.ts';
import { createPictures } from './pictures.ts';
import type { PictureUrl } from './pictures.ts';

/** How close to the end, in px, still counts as at the end. */
const AT_END = 32;

export interface AgentWindowView {
  /** The transcript's newest answer. */
  update(t: Transcript): void;
  /** Where the next poll reads from: the session shown and its newest seq. */
  readonly cursor: () => { readonly session: number | null; readonly after: number | null };
  /** Whether a turn is in flight, so the window reads more often. */
  readonly streaming: () => boolean;
  fail(text: string): void;
}

interface RowEls {
  readonly a: HTMLElement;
  readonly b: HTMLElement;
  readonly c: HTMLElement;
  readonly d: HTMLElement;
  /** A tool row's fold and its pictures. */
  readonly tool: { readonly fold: HTMLElement; readonly pictures: ReturnType<typeof createPictures> } | null;
  /** What `d` shows now, so an update that changes nothing does not rebuild it. */
  shown: string;
  /** The entries the row was last drawn from: a row whose entries are the same is not touched. */
  from: readonly unknown[];
}

const NONE: readonly TranscriptPicture[] = [];

/** A label above a block inside an open row. */
const label = (text: string): HTMLElement => h('div', { class: 'tx-lbl' }, text);

function fillText(el: HTMLElement, text: string): void {
  el.replaceChildren(...splitCode(text).map((p) => (p.code ? h('pre', { class: 'tx-code mono' }, p.text) : h('p', null, p.text))));
}

/** What a row is drawn from; the same objects mean the same row. */
function sources(r: Row): readonly unknown[] {
  return r.kind === 'call' ? [r.call, r.result, r.at] : [r.e];
}

/** Sets a growing text: appends what is new when it only grew, as a stream does. */
export function growText(node: Text, text: string): void {
  const had = node.data;
  if (had === text) return;
  if (had.length > 0 && text.startsWith(had)) node.appendData(text.slice(had.length));
  else node.data = text;
}

/** The turn in flight: its text and calls as they form, then its thinking (open while it streams)
 * at the bottom, so the streamed thinking is always what the reader sees last as the model thinks. */
function createLiveTurn(): { readonly el: HTMLElement; update(turn: LiveTurn | null): void } {
  const thinkText = document.createTextNode('');
  const thinkPre = h('pre', { class: 'tx-tt' }, thinkText);
  const thinking = h('details', { class: 'tx-think', open: true }, h('summary', null, h('span', null, 'Thinking')), h('div', { class: 'tx-in' }, thinkPre));
  const sayText = document.createTextNode('');
  const say = h('p', { class: 'tx-stream' }, sayText);
  const calls = h('div', { class: 'tx-forming' });
  const el = h('div', { class: 'tx-turn', hidden: true }, say, calls, thinking);
  const forming = new KeyedList<{ readonly id: string; readonly name: string; readonly arguments: string }, HTMLElement>(calls, {
    key: (c) => c.id,
    create: () => h('div', { class: 'tx-call tx-wait tx-fc' }, h('span', { class: 'tx-tool mono' }), h('span', { class: 'tx-arg' })),
    update: (row, c) => {
      const [tool, arg] = [row.firstElementChild, row.lastElementChild];
      if (tool) setText(tool, c.name);
      if (arg) setText(arg, argSummary(c.arguments));
    },
  });
  /** The turn shown, by when it started: a new turn opens its thinking again. */
  let started: number | null = null;
  return {
    el,
    update(turn) {
      setHidden(el, turn === null);
      if (turn === null) {
        started = null;
        return;
      }
      if (turn.started_at !== started) {
        started = turn.started_at;
        setAttr(thinking, 'open', true);
      }
      setHidden(thinking, turn.reasoning === '');
      growText(thinkText, turn.reasoning);
      // The thinking box has its own scrollbar; keep it pinned to the newest reasoning.
      thinkPre.scrollTop = thinkPre.scrollHeight;
      setHidden(say, turn.text === '');
      growText(sayText, turn.text);
      forming.update(turn.calls);
    },
  };
}

/** Fills `head` (the window's title area) and `body`; `clock` writes a stored time, and `picture`
 * says where a tool's picture is read from. */
export function createAgentWindow(
  head: HTMLElement,
  body: HTMLElement,
  clock: (at: number) => string,
  picture: PictureUrl = (file) => `/api/pictures/${encodeURIComponent(file)}`,
): AgentWindowView {
  const dot = h('span', { class: 'dot8 fd-idle', 'aria-hidden': 'true' });
  const role = h('span', { class: 'fw-role' });
  head.prepend(dot);
  head.append(role);

  const status = h('p', { class: 'fw-sub' });
  const error = h('p', { class: 'fw-err', role: 'status', hidden: true });
  const skipped = h('p', { class: 'tx-skip', hidden: true });
  const more = h('button', { class: 'tx-more', type: 'button', hidden: true });
  const list = h('div', { class: 'tx-rows' });
  const empty = h('p', { class: 'fw-empty' }, 'Loading…');
  const turn = createLiveTurn();
  const liveText = h('span');
  const typing = h('span', { class: 'tx-typing' }, h('i'), h('i'), h('i'));
  const live = h('p', { class: 'tx-live', 'aria-hidden': 'true', hidden: true }, liveText, typing);
  const log = h('div', { class: 'tx', role: 'log', 'aria-live': 'polite', tabindex: 0 }, skipped, more, list, empty, turn.el, live);
  const jump = h('button', { class: 'tx-jump', type: 'button', hidden: true }, 'Jump to latest');
  body.append(status, error, log, jump);

  const parts = new WeakMap<HTMLElement, RowEls>();
  const block = (cls: string, summary: Node[], inner: Node[]): HTMLElement =>
    h('details', { class: cls }, h('summary', null, summary), h('div', { class: 'tx-in' }, inner));

  const view = new KeyedList<Row, HTMLElement>(list, {
    key: (r) => r.key,
    create: (r) => {
      const a = h('span', { class: 'tx-tool mono' });
      const b = h('span', { class: 'tx-arg' });
      const c = h('pre', { class: 'tx-pre mono' });
      const d = r.kind === 'say' ? h('div', { class: 'tx-text' }) : h('pre', { class: 'tx-pre mono' });
      let el: HTMLElement;
      let tool: RowEls['tool'] = null;
      if (r.kind === 'say') {
        setAttr(c, 'class', 'tx-tt');
        el = h('div', { class: 'tx-say' }, block('tx-think', [h('span', null, 'Thinking')], [c]), d);
      } else if (r.kind === 'note') {
        setAttr(a, 'class', null);
        el = block('tx-note', [a], [d]);
        if (!r.e.folded) setAttr(el, 'open', true);
      } else {
        const fold = block('tx-call', [a, b], r.kind === 'call' ? [label('Arguments'), c, label('Result'), d] : [d]);
        tool = { fold, pictures: createPictures(picture) };
        el = h('div', null, fold, tool.pictures.el);
      }
      parts.set(el, { a, b, c, d, tool, shown: '', from: [] });
      return el;
    },
    update: (el, r) => {
      const p = parts.get(el);
      const from = sources(r);
      if (!p || (from.length === p.from.length && from.every((x, i) => x === p.from[i]))) return;
      p.from = from;
      const at = r.kind === 'call' ? r.at : r.e.at;
      setAttr(p.tool?.fold ?? el, 'title', at === null ? null : clock(at));
      if (r.kind === 'say') {
        setHidden(p.c.parentElement?.parentElement ?? p.c, r.e.reasoning === null);
        setText(p.c, r.e.reasoning ?? '');
        if (p.shown !== r.e.text) fillText(p.d, r.e.text);
        p.shown = r.e.text;
        return;
      }
      if (r.kind === 'note') {
        setText(p.a, r.e.title === '' ? (r.e.role === 'user' ? 'Message' : 'Note') : r.e.title);
        setText(p.d, r.e.text);
        return;
      }
      const result: TranscriptEntry | null = r.kind === 'call' ? r.result : r.e;
      setText(p.a, r.kind === 'call' ? r.call.name : (r.e.tool ?? 'result'));
      setText(p.b, r.kind === 'call' ? argSummary(r.call.arguments) : oneLine(r.e.text));
      if (r.kind === 'call') setText(p.c, argLines(r.call.arguments));
      setText(p.d, result?.text ?? 'Waiting for the result…');
      p.tool?.fold.classList.toggle('tx-wait', result === null);
      p.tool?.pictures.update(result?.pictures ?? NONE);
    },
  });

  let session: number | null = null;
  let entries: TranscriptEntry[] = [];
  let left = 0;
  let follow = true;
  /** Rows drawn: the newest this many. */
  let showing = SHOW_ROWS;
  let all: Row[] = [];
  let inFlight = false;
  const atEnd = (): boolean => log.scrollHeight - log.scrollTop - log.clientHeight <= AT_END;
  const toEnd = (): void => {
    log.scrollTop = log.scrollHeight;
  };
  log.addEventListener('scroll', () => {
    follow = atEnd();
    if (follow) setHidden(jump, true);
  });
  jump.addEventListener('click', () => {
    follow = true;
    setHidden(jump, true);
    toEnd();
    log.focus({ preventScroll: true });
  });

  /** Draws the newest `showing` rows, and offers the rest. */
  const draw = (): void => {
    const hidden = Math.max(0, all.length - showing);
    view.update(hidden > 0 ? all.slice(hidden) : all);
    setText(more, `Show ${plural(Math.min(SHOW_ROWS, hidden), 'earlier row')} (${String(hidden)} in all)`);
    setHidden(more, hidden === 0);
  };
  more.addEventListener('click', () => {
    // Rows come in above: keep what is on screen where it is.
    const from = log.scrollHeight - log.scrollTop;
    showing += SHOW_ROWS;
    draw();
    log.scrollTop = log.scrollHeight - from;
  });

  return {
    cursor: () => ({ session, after: lastSeq(entries) }),
    streaming: () => inFlight,
    fail(text) {
      setText(error, text);
      setHidden(error, false);
      if (entries.length === 0) setText(empty, text);
    },
    update(t) {
      setHidden(error, true);
      const restart = t.session !== session;
      if (restart) {
        session = t.session;
        entries = [];
        left = 0;
        showing = SHOW_ROWS;
      }
      const last = lastSeq(entries);
      const merged = mergeEntries(entries, t.entries);
      left += t.skipped + merged.dropped;
      const changed = restart || t.entries.length > 0;
      entries = merged.entries;
      const added = lastSeq(entries) !== last;

      setText(role, t.role);
      setAttr(dot, 'class', `dot8 fd-${t.state}`);
      setText(status, transcriptStatus(t));
      setAttr(log, 'aria-label', `What ${t.agent} is doing`);
      setText(skipped, `${plural(left, 'earlier entry', 'earlier entries')} not shown.`);
      setHidden(skipped, left === 0);
      if (changed) {
        all = rows(entries);
        draw();
      }
      setHidden(empty, entries.length > 0);
      setText(empty, t.session === 0 ? 'No messages yet.' : 'Nothing stored yet.');
      const turnNow = t.live ?? null;
      inFlight = turnNow !== null;
      turn.update(turnNow);
      const busy = t.ended === '' && t.mid_turn;
      setHidden(live, !busy);
      setText(liveText, t.state === 'tool' && t.doing !== '' ? `running ${t.doing}` : STATE_LABEL[t.state]);
      if (follow) toEnd();
      else if (added || inFlight) setHidden(jump, false);
    },
  };
}
