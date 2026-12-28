// "Progress": the few numbers a project is about, as it measured them itself, each with a line of how
// it went from landing to landing, and bars of what is good, bad and open. A project without
// `docs/progress.json` has no card.

import { KeyedList, h, s, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtDate, pct, plural } from '../format.ts';
import { barText, fmtAt, fmtValue, goalText, nearest, spark, withUnit } from '../results-model.ts';
import type { Landing, Progress, ProgressBar, ProgressNumber, Spark } from '../results-model.ts';

export interface NumbersView {
  readonly el: HTMLElement;
  /** Shows the numbers; no card without any. */
  update(p: Progress | null, now: Date): void;
  /** They could not be loaded; what was shown stays. */
  failed(why: string): void;
}

interface NumberEls {
  readonly label: HTMLElement;
  readonly value: HTMLElement;
  readonly unit: HTMLElement;
  readonly of: HTMLElement;
  readonly goal: HTMLElement;
  readonly line: SparkEls;
}

interface SparkEls {
  readonly el: HTMLElement;
  update(p: Progress, i: number, now: Date): void;
}

/** The height of a line, in pixels; its width is what there is. */
const LINE_HEIGHT = 40;

/** A line over time. Pointing at it says the value of the landing next to the pointer. */
function createSpark(utc: boolean): SparkEls {
  const goal = s('path', { class: 'nu-goal' });
  const path = s('path', { class: 'nu-line' });
  // A line of no length with a round end is a dot that no stretching makes an egg.
  const dot = s('path', { class: 'nu-dot' });
  const svg = s('svg', { class: 'nu-svg', viewBox: `0 0 100 ${LINE_HEIGHT}`, preserveAspectRatio: 'none', role: 'img' }, goal, path, dot);
  const says = h('span', { class: 'note' });
  const el = h('div', { class: 'nu-over' }, svg, says);
  let shown: Spark | null = null;
  let rest = '';
  let at: (ms: number) => string = String;
  let unit: string | undefined;
  const mark = (x: number, y: number): void => {
    setAttr(dot, 'd', `M${x} ${y}h0`);
  };
  const back = (): void => {
    if (!shown) return;
    mark(...shown.end);
    setText(says, rest);
  };
  svg.addEventListener('pointermove', (e) => {
    const box = svg.getBoundingClientRect();
    const p = shown && box.width > 0 ? nearest(shown.points, ((e.clientX - box.left) / box.width) * 100) : null;
    if (!p) return;
    mark(p.x, p.y);
    setText(says, `${withUnit(p.value, unit)} · ${at(p.at)}`);
  });
  svg.addEventListener('pointerleave', back);
  return {
    el,
    update(p, i, now) {
      shown = spark(p, i, LINE_HEIGHT);
      setHidden(el, shown === null);
      const [first, last] = [shown?.points[0], shown?.points.at(-1)];
      if (!shown || !first || !last) return;
      unit = p.present?.numbers[i]?.unit;
      at = (ms) => fmtDate(ms, now, utc);
      rest = `from ${withUnit(first.value, unit)} · ${at(first.at)}`;
      setAttr(path, 'd', shown.line);
      setAttr(goal, 'd', shown.goal === null ? '' : `M0 ${shown.goal}H100`);
      setAttr(svg, 'aria-label', `Over ${plural(shown.points.length, 'landing')}: from ${withUnit(first.value, unit)} on ${at(first.at)} to ${withUnit(last.value, unit)} on ${at(last.at)}`);
      back();
    },
  };
}

export function createNumbers(opts: { readonly utc: boolean; readonly taskHref: (id: string) => string }): NumbersView {
  const parts = new WeakMap<HTMLLIElement, NumberEls>();
  let shown: Progress | null = null;
  let now = new Date(0);

  const numbers = new KeyedList<ProgressNumber, HTMLLIElement>(h('ul', { class: 'nu-list' }), {
    key: (n) => n.label,
    create: () => {
      const e: NumberEls = {
        label: h('span', { class: 'nu-label' }),
        value: h('strong', { class: 'nu-v' }),
        unit: h('span', { class: 'nu-unit' }),
        of: h('span', { class: 'nu-of' }),
        goal: h('span', { class: 'note' }),
        line: createSpark(opts.utc),
      };
      const li = h('li', { class: 'nu' }, h('div', { class: 'nu-h' }, e.label, e.goal), h('div', { class: 'nu-n' }, e.value, e.unit, e.of), e.line.el);
      parts.set(li, e);
      return li;
    },
    update: (li, n, i) => {
      const e = parts.get(li);
      if (!e || !shown) return;
      setText(e.label, n.label);
      setText(e.value, fmtValue(n.value));
      setText(e.unit, n.unit ?? '');
      setHidden(e.unit, n.unit === undefined);
      setText(e.of, n.of === undefined ? '' : `of ${fmtValue(n.of)}`);
      setHidden(e.of, n.of === undefined);
      setText(e.goal, goalText(n));
      e.line.update(shown, i, now);
    },
  });

  const bars = new KeyedList<ProgressBar, HTMLLIElement>(h('ul', { class: 'nb-list' }), {
    key: (b) => b.label,
    create: () =>
      h(
        'li',
        { class: 'nb' },
        h('span', { class: 'nb-label' }),
        h('span', { class: 'nb-bar', 'aria-hidden': 'true' }, h('i', { class: 'nb-good' }), h('i', { class: 'nb-bad' }), h('i', { class: 'nb-open' })),
        h('span', { class: 'nb-says note' }),
      ),
    update: (li, b) => {
      const [label, bar, says] = Array.from(li.children);
      if (!(label && bar && says)) return;
      setText(label, b.label);
      setText(says, barText(b));
      [b.good, b.bad, b.open].forEach((n, i) => {
        const part = bar.children[i];
        if (!(part instanceof HTMLElement)) return;
        setHidden(part, n === 0);
        setWidthPct(part, pct(n, b.good + b.bad + b.open));
      });
    },
  });

  const title = h('p', { class: 'nu-title' });
  const measured = h('span');
  const from = h('a');
  const where = h('p', { class: 'note nu-from' }, measured, from);
  const fault = h('p', { class: 'rs-fault', hidden: true });
  const note = h('p', { class: 'nu-note' });
  const legend = h(
    'p',
    { class: 'nb-legend note', 'aria-hidden': 'true' },
    h('span', null, h('i', { class: 'nb-good' }), 'good'),
    h('span', null, h('i', { class: 'nb-bad' }), 'bad'),
    h('span', null, h('i', { class: 'nb-open' }), 'open'),
  );
  const barBox = h('div', { class: 'nb-box' }, legend, bars.parent);
  const body = h('div', { class: 'nu-body' }, numbers.parent, barBox, note);
  const el = h('section', { class: 'panel', 'aria-labelledby': 'nu-h' }, h('div', { class: 'rs-h' }, h('div', null, h('h2', { id: 'nu-h' }, 'Progress'), title), where), fault, body);
  setHidden(el, true);

  const name = (l: Landing): string => l.task ?? l.commit.slice(0, 8);

  return {
    el,
    update(p, at) {
      shown = p;
      now = at;
      setHidden(el, p === null);
      if (!p) return;
      const o = p.present;
      setHidden(body, o === undefined);
      setHidden(where, o === undefined);
      setText(title, o?.title ?? '');
      setHidden(title, o === undefined);
      setHidden(fault, p.unread === undefined);
      if (p.unread) {
        const { why, since } = p.unread;
        const rest = o ? 'Below are the last numbers that could be read.' : 'No numbers could be read before.';
        setText(fault, `${p.file} cannot be read since ${fmtDate(since.at, at, opts.utc)} (${name(since)}): ${why}. ${rest}`);
      }
      if (!o) return;
      numbers.update(o.numbers);
      setHidden(numbers.parent as HTMLElement, o.numbers.length === 0);
      bars.update(o.bars);
      setHidden(barBox, o.bars.length === 0);
      setText(note, o.note ?? '');
      setHidden(note, o.note === undefined);
      setText(measured, `Measured ${fmtAt(o.measured, at, opts.utc)} · landed with `);
      setText(from, name(o.landing));
      setAttr(from, 'href', o.landing.task === undefined ? null : opts.taskHref(o.landing.task));
      setAttr(from, 'title', `${o.landing.title} (${o.landing.commit.slice(0, 8)}, ${fmtDate(o.landing.at, at, opts.utc)})`);
      setAttr(where, 'title', p.file);
    },
    failed(why) {
      setHidden(el, false);
      setHidden(fault, false);
      if (!shown) {
        setHidden(body, true);
        setHidden(where, true);
        setHidden(title, true);
      }
      setText(fault, `The numbers could not be loaded: ${why} They are asked for again.`);
    },
  };
}
