// The six key numbers under the header: API slots, agents, tests, the merge gate, throughput and
// workers. Built once; each update only rewrites the texts and bar widths that changed.

import { h, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount, fmtStates, fmtTokens, pct } from '../format.ts';
import type { Overview } from '../types.ts';

/** Bar segment colors, as in the design. */
export type Seg = 's-green' | 's-ink' | 's-blue' | 's-gray' | 's-orange';

export interface StatProps {
  readonly value: string;
  readonly unit: string | null;
  readonly detail: string;
  /** Detail in the accent color: progress. */
  readonly up: boolean;
  /** Segment widths in percent, in the card's segment order. */
  readonly bar: readonly number[];
  /** Show the empty track behind the segments. */
  readonly track: boolean;
}

export interface StatCard {
  readonly el: HTMLElement;
  update(p: StatProps): void;
}

export function createCard(label: string, segs: readonly Seg[] | null): StatCard {
  const num = h('span', null);
  const unit = h('span', { class: 'card-u' });
  const detail = h('span', { class: 'card-d sk' });
  const segEls = (segs ?? []).map((c) => h('span', { class: c }));
  const bar = segs ? h('div', { class: 'bar', 'aria-hidden': 'true' }, segEls) : null;
  const el = h('div', { class: 'card' }, h('span', { class: 'card-k' }, label), h('span', { class: 'card-v sk' }, num, ' ', unit), bar, detail);
  return {
    el,
    update(p) {
      setText(num, p.value);
      setText(unit, p.unit ?? '');
      setHidden(unit, p.unit === null);
      setText(detail, p.detail);
      detail.classList.toggle('up', p.up);
      bar?.classList.toggle('track', p.track);
      segEls.forEach((s, i) => {
        setWidthPct(s, p.bar[i] ?? 0);
      });
    },
  };
}

/** The six cards' contents. Pure, for tests. */
export function statProps(o: Overview): readonly StatProps[] {
  const { slots: sl, agents: a, tests: t, gate: g, throughput: th, workers: w } = o;
  const testsDetail =
    t.last_hour > 0
      ? `+${fmtCount(t.last_hour)} in the last hour`
      : t.last_hour < 0
        ? `−${fmtCount(-t.last_hour)} in the last hour`
        : t.defined > 0
          ? 'no change in the last hour'
          : 'no done-tests defined yet';
  const cache = th.cache_hit_pct === null ? 'prompt-cache hits not measured yet' : `${fmtCount(th.cache_hit_pct)}% prompt-cache hits`;
  const idle = Math.max(0, a.total - a.thinking - a.tools - a.queued - a.paused);
  const agentsDetail = idle > 0 ? `${fmtStates(a.thinking, a.tools, a.queued, a.paused)} · ${fmtCount(idle)} idle/stopped` : fmtStates(a.thinking, a.tools, a.queued, a.paused);
  return [
    {
      value: fmtCount(sl.in_use),
      unit: `/ ${fmtCount(sl.total)}`,
      detail:
        sl.total > 0
          ? `bulk ${fmtCount(sl.bulk_in_use)}/${fmtCount(sl.bulk_total)} · control lane ${fmtCount(sl.control_in_use)}/${fmtCount(sl.control_total)}`
          : 'no provider configured yet',
      up: false,
      bar: [pct(sl.bulk_in_use, sl.total), pct(sl.control_in_use, sl.total)],
      track: true,
    },
    {
      value: fmtCount(a.total),
      unit: null,
      detail: agentsDetail,
      up: false,
      bar: [pct(a.thinking, a.total), pct(a.tools, a.total), pct(a.queued, a.total), pct(a.paused, a.total)],
      track: a.total <= 0 || idle > 0,
    },
    {
      value: fmtCount(t.passing),
      unit: `/ ${fmtCount(t.defined)}`,
      detail: testsDetail,
      up: t.last_hour > 0,
      bar: [pct(t.passing, t.defined)],
      track: true,
    },
    {
      value: fmtCount(g.waiting),
      unit: 'waiting',
      detail: `${fmtCount(g.merged)} merged today · ${fmtCount(g.sent_back)} sent back today`,
      up: false,
      bar: [],
      track: false,
    },
    {
      value: fmtCount(th.turns_per_min),
      unit: 'turns/min',
      detail: `${fmtTokens(th.tokens_per_min)} tokens/min · ${cache}`,
      up: false,
      bar: [],
      track: false,
    },
    {
      value: fmtCount(w.online),
      unit: 'online',
      detail: `${fmtCount(w.draining)} draining · ${fmtCount(w.slots_free)} machine slots free`,
      up: false,
      bar: [],
      track: false,
    },
  ];
}

export interface StatsView {
  readonly el: HTMLElement;
  update(o: Overview): void;
}

export function createStats(): StatsView {
  const cards = [
    createCard('API slots', ['s-green', 's-ink']),
    createCard('Agents', ['s-green', 's-blue', 's-gray', 's-orange']),
    createCard('Tests passing', ['s-green']),
    createCard('Merge gate', null),
    createCard('Throughput', null),
    createCard('Workers', null),
  ];
  const el = h('section', { class: 'stats', 'aria-label': 'Key numbers' }, cards.map((c) => c.el));
  return {
    el,
    update(o) {
      statProps(o).forEach((p, i) => cards[i]?.update(p));
    },
  };
}
