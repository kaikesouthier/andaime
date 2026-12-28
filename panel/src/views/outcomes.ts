// "What works, one by one": the project's outcomes, each a sentence in a customer's words with one segment per
// step, a line that says where it stands, and the task that is on it. A row opens to its steps, what
// went wrong and what the product printed; what is open stays open through the live updates. With
// more than a few outcomes the working ones fold into one line, and so do those nobody tried yet
// beyond the next two. A pop (`pulse`) bursts the mesh's
// ring from a step that just turned green, or from the mark of an outcome that starts to work.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtAgo, fmtCount } from '../format.ts';
import { CHEVRON_ICON, icon } from '../icons.ts';
import {
  MARK_LABEL,
  STEP_LABEL,
  barLabel,
  detailStep,
  factsText,
  foldLabel,
  laterLabel,
  markOf,
  outcomeRows,
  restingText,
  doingText,
  statusLine,
  stepMarks,
  taskOf,
} from '../outcome-model.ts';
import type { OutcomeMark, StepMark } from '../outcome-model.ts';
import type { OutcomePop } from '../pops.ts';
import type { IconPart } from '../routes.ts';
import type { Outcome, OutcomeStep, Outcomes } from '../types.ts';
import { POP_MS } from './mesh-view.ts';

const CHECK: readonly IconPart[] = [{ path: 'M6 12.5l4 4 8-9' }];
const BANG: readonly IconPart[] = [{ path: 'M12 6v7' }, { path: 'M12 17v.5' }];

/** A shape for each mark, so none is told by its colour alone. */
const MARK_ICON: Readonly<Record<OutcomeMark, readonly IconPart[]>> = {
  works: CHECK,
  broke: BANG,
  to_do: [{ path: 'M7 12h10M13 8l4 4-4 4' }],
  stuck: [{ path: 'M7 12h10' }],
  waits: [{ path: 'M9 9.5a3 3 0 115 2.2c-1.2.9-2 1.4-2 2.8M12 18v.3' }],
  untested: [],
};
const STEP_ICON: Readonly<Record<StepMark, readonly IconPart[]>> = { ok: CHECK, at: BANG, rest: [] };

export interface OutcomesOptions {
  /** A link to a task's page. */
  readonly taskHref: (id: string) => string;
}

export interface OutcomesView {
  readonly el: HTMLElement;
  /** Shows the outcomes; false when there are none, and so no card. */
  update(outcomes: Outcomes | undefined, now: number): boolean;
  /** Bursts a ring from what just began to work. */
  pulse(pops: readonly { readonly outcome?: OutcomePop }[]): void;
}

/** A mark's circle, redrawn only when the mark changes. */
interface MarkEls {
  readonly el: HTMLSpanElement;
  show(cls: string, parts: readonly IconPart[]): void;
}

function createMark(size: number): MarkEls {
  const el = h('span', { 'aria-hidden': 'true' });
  let shown = '';
  return {
    el,
    show(cls, parts) {
      if (cls === shown) return;
      shown = cls;
      setAttr(el, 'class', cls);
      el.replaceChildren(...(parts.length > 0 ? [icon(parts, size)] : []));
    },
  };
}

/** Bursts the mesh's ring from an element. */
export function burst(at: Element | null | undefined): void {
  if (!at) return;
  at.querySelector('.oc-pop')?.remove();
  const ring = h('span', { class: 'oc-pop', 'aria-hidden': 'true' }, h('i'), h('i'));
  at.append(ring);
  setTimeout(() => {
    ring.remove();
  }, POP_MS);
}

/** One step of an opened row: its mark, its number and sentence, and what went wrong with it. */
interface StepEls {
  readonly mark: MarkEls;
  readonly no: HTMLSpanElement;
  readonly says: Text;
  readonly heard: HTMLSpanElement;
  readonly detail: HTMLParagraphElement;
}

/** The part of a row that opens; filled only while it is open. */
interface BodyEls {
  readonly el: HTMLDivElement;
  readonly detail: HTMLParagraphElement;
  readonly steps: KeyedList<OutcomeStep, HTMLLIElement>;
  readonly stepEls: WeakMap<HTMLLIElement, StepEls>;
  readonly logBox: HTMLDivElement;
  readonly log: HTMLPreElement;
  readonly facts: HTMLParagraphElement;
}

interface RowEls {
  readonly mark: MarkEls;
  readonly heard: HTMLSpanElement;
  readonly says: HTMLSpanElement;
  readonly button: HTMLButtonElement;
  readonly bar: HTMLDivElement;
  readonly segments: KeyedList<StepMark, HTMLSpanElement>;
  readonly live: HTMLParagraphElement;
  readonly liveText: HTMLSpanElement;
  readonly line: HTMLParagraphElement;
  readonly head: HTMLSpanElement;
  readonly rest: HTMLSpanElement;
  readonly meta: HTMLParagraphElement;
  readonly doing: HTMLParagraphElement;
  readonly link: HTMLAnchorElement;
  readonly doingText: HTMLSpanElement;
  readonly body: BodyEls;
}

function createBody(id: string): BodyEls {
  const stepEls = new WeakMap<HTMLLIElement, StepEls>();
  const steps = new KeyedList<OutcomeStep, HTMLLIElement>(h('ol', { class: 'oc-steps' }), {
    key: (_, i) => String(i),
    create: () => {
      const mark = createMark(14);
      const no = h('span', { class: 'oc-no', 'aria-hidden': 'true' });
      const says = document.createTextNode('');
      const heard = h('span', { class: 'sr-only' });
      const detail = h('p', { class: 'oc-dt' });
      const li = h('li', null, mark.el, no, h('div', { class: 'oc-sb' }, h('span', { class: 'oc-ss' }, says, heard), detail));
      stepEls.set(li, { mark, no, says, heard, detail });
      return li;
    },
    update: () => undefined,
  });
  const detail = h('p', { class: 'oc-dt' });
  const log = h('pre', { class: 'callbox mono', tabindex: 0, 'aria-label': 'What the product printed last' });
  const logBox = h('div', { class: 'oc-log' }, h('p', { class: 'working-k', 'aria-hidden': 'true' }, 'What the product printed last'), log);
  const facts = h('p', { class: 'note oc-facts' });
  const el = h('div', { class: 'oc-d', id: `${id}-d`, role: 'group', 'aria-labelledby': `${id}-t` }, detail, steps.parent, logBox, facts);
  setHidden(el, true);
  return { el, detail, steps, stepEls, logBox, log, facts };
}

function paintBody(b: BodyEls, o: Outcome): void {
  const about = detailStep(o);
  setText(b.detail, about < 0 ? o.detail : '');
  setHidden(b.detail, about >= 0 || o.detail === '');
  b.steps.update(o.steps);
  setHidden(b.steps.parent as HTMLElement, o.steps.length === 0);
  const marks = stepMarks(o);
  Array.from(b.steps.parent.children).forEach((li, i) => {
    const e = b.stepEls.get(li as HTMLLIElement);
    const mark = marks[i] ?? 'rest';
    if (!e) return;
    e.mark.show(`oc-mk oc-mk-s mk-${mark}`, STEP_ICON[mark]);
    setAttr(li, 'class', `is-${mark}`);
    setText(e.no, String(i + 1));
    setText(e.says, o.steps[i]?.says ?? '');
    setText(e.heard, `: ${STEP_LABEL[mark]}`);
    setText(e.detail, i === about ? o.detail : '');
    setHidden(e.detail, i !== about);
  });
  setHidden(b.logBox, o.log === '');
  if (b.log.textContent !== o.log) {
    // The last lines say the most: a log read at its end stays there.
    const atEnd = b.log.scrollTop + b.log.clientHeight >= b.log.scrollHeight - 4;
    setText(b.log, o.log);
    if (atEnd) b.log.scrollTop = b.log.scrollHeight;
  }
  const facts = factsText(o);
  setText(b.facts, facts);
  setHidden(b.facts, facts === '');
}

export function createOutcomes(opts: OutcomesOptions): OutcomesView {
  let now = 0;
  let last: Outcomes | null = null;
  /** The outcomes whose rows are open: kept here, as a row moves in and out of the fold. */
  const open = new Set<string>();
  const parts = new WeakMap<HTMLLIElement, RowEls>();

  const create = (first: Outcome): HTMLLIElement => {
    const id = `oc-${first.id.replace(/[^\w-]/g, '_')}`;
    const mark = createMark(16);
    const heard = h('span', { class: 'sr-only' });
    const says = h('span', { class: 'oc-says', id: `${id}-t` });
    const body = createBody(id);
    const button = h(
      'button',
      { class: 'oc-b', type: 'button', 'aria-expanded': 'false', 'aria-controls': body.el.id },
      mark.el,
      h('span', null, heard, says),
      h('span', { class: 'oc-chev', 'aria-hidden': 'true' }, icon(CHEVRON_ICON, 16)),
    );
    const bar = h('div', { class: 'oc-bar', role: 'img' });
    const segments = new KeyedList<StepMark, HTMLSpanElement>(bar, {
      key: (_, i) => String(i),
      create: () => h('span'),
      update: (el, m) => {
        setAttr(el, 'class', `oc-seg sg-${m}`);
      },
    });
    const liveText = h('span');
    const live = h('p', { class: 'oc-live' }, h('span', { class: 'dot8', 'aria-hidden': 'true' }), liveText);
    const head = h('span', { class: 'oc-st' });
    const rest = h('span');
    const line = h('p', { class: 'oc-line' }, head, rest);
    const meta = h('p', { class: 'note oc-meta' });
    const link = h('a');
    const doingText = h('span');
    const doing = h('p', { class: 'oc-line oc-do' }, link, doingText);
    const li = h(
      'li',
      { class: 'oc' },
      h('div', { class: 'oc-top' }, h('h3', { class: 'oc-h' }, button), h('div', { class: 'oc-m' }, bar, live, line, meta, doing)),
      body.el,
    );
    const e: RowEls = { mark, heard, says, button, bar, segments, live, liveText, line, head, rest, meta, doing, link, doingText, body };
    parts.set(li, e);
    button.addEventListener('click', () => {
      const on = !open.has(first.id);
      if (on) open.add(first.id);
      else open.delete(first.id);
      const o = last?.list.find((x) => x.id === first.id);
      if (o) showBody(e, o);
      if (on) e.body.log.scrollTop = e.body.log.scrollHeight;
    });
    return li;
  };

  const showBody = (e: RowEls, o: Outcome): void => {
    const on = open.has(o.id);
    setAttr(e.button, 'aria-expanded', on ? 'true' : 'false');
    setHidden(e.body.el, !on);
    if (on) paintBody(e.body, o);
  };

  const update = (li: HTMLLIElement, o: Outcome): void => {
    const e = parts.get(li);
    if (!e) return;
    const mark = markOf(o);
    setAttr(li, 'class', `oc is-${mark}`);
    e.mark.show(`oc-mk mk-${mark}`, MARK_ICON[mark]);
    setText(e.heard, `${MARK_LABEL[mark]}: `);
    setText(e.says, o.says);
    e.segments.update(stepMarks(o));
    setAttr(e.bar, 'aria-label', barLabel(o));
    setHidden(e.bar, o.steps.length === 0);
    const live = last?.running?.id === o.id ? last.running : null;
    setText(e.liveText, live ? `Being tried now, started ${fmtAgo(now - live.since)}` : '');
    setHidden(e.live, live === null);
    const s = statusLine(o, now);
    setText(e.head, s.head);
    setText(e.rest, s.rest);
    // "Not tried yet" is no longer the news while it is being tried.
    setHidden(e.line, live !== null && mark === 'untested');
    setText(e.meta, s.meta);
    setHidden(e.meta, s.meta === '');
    const task = taskOf(o);
    setHidden(e.doing, task === null);
    if (task) {
      const text = doingText(o);
      setText(e.link, `${task.id} ${task.title}`);
      setAttr(e.link, 'href', opts.taskHref(task.id));
      setText(e.doingText, text === '' ? '' : ` · ${text}`);
    }
    showBody(e, o);
  };

  const rows = (cls: string): KeyedList<Outcome, HTMLLIElement> =>
    new KeyedList<Outcome, HTMLLIElement>(h('ul', { class: cls }), { key: (o) => o.id, create, update });

  const count = h('strong', { class: 'oc-n' });
  const resting = h('p', { class: 'oc-line oc-rest' });
  const shown = rows('oc-list');
  const folded = rows('oc-list');
  const later = rows('oc-list');
  const foldText = h('span');
  const foldLive = h('span', { class: 'oc-live' }, h('span', { class: 'dot8', 'aria-hidden': 'true' }), 'one is being tried now');
  const foldMark = createMark(16);
  foldMark.show('oc-mk mk-works', CHECK);
  const fold = h('details', { class: 'fold oc-fold oc-worked' }, h('summary', null, foldMark.el, foldText, foldLive), folded.parent);
  const laterText = h('span');
  const laterMark = createMark(16);
  laterMark.show('oc-mk mk-untested', MARK_ICON.untested);
  const laterFold = h('details', { class: 'fold oc-fold oc-later' }, h('summary', null, laterMark.el, laterText), later.parent);
  const el = h(
    'section',
    { class: 'panel outcomes', 'aria-labelledby': 'oc-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'oc-h' }, 'What works, one by one'), h('span', { class: 'oc-c' }, count, h('span', { class: 'sr-only' }, ' work'))),
    resting,
    shown.parent,
    laterFold,
    fold,
  );
  setHidden(el, true);

  return {
    el,
    update(o, at) {
      now = at;
      last = o ?? null;
      const some = o !== undefined && o.list.length > 0;
      setHidden(el, !some);
      if (!some) return false;
      for (const id of open) if (!o.list.some((x) => x.id === id)) open.delete(id);
      setText(count, `${fmtCount(o.works)} of ${fmtCount(o.total)}`);
      count.classList.toggle('all', o.works > 0 && o.works >= o.total);
      const why = restingText(o);
      setText(resting, why);
      setHidden(resting, why === '');
      const r = outcomeRows(o.list, o.running?.id);
      shown.update(r.shown);
      setHidden(shown.parent as HTMLElement, r.shown.length === 0);
      later.update(r.later);
      setHidden(laterFold, r.later.length === 0);
      setText(laterText, laterLabel(r));
      folded.update(r.folded);
      setHidden(fold, r.folded.length === 0);
      setText(foldText, foldLabel(r));
      setHidden(foldLive, !r.folded.some((x) => x.id === o.running?.id));
      return true;
    },
    pulse(pops) {
      for (const { outcome: p } of pops) {
        if (!p) continue;
        const away = folded.get(p.id);
        // Folded away, its good news shows on the fold's own mark.
        if (away && !fold.open) {
          if (p.works) burst(foldMark.el);
          continue;
        }
        const li = away ?? shown.get(p.id);
        const e = li ? parts.get(li) : undefined;
        if (!e) continue;
        for (const i of p.steps) burst(e.bar.children[i]);
        if (p.works) burst(e.mark.el);
      }
    },
  };
}
