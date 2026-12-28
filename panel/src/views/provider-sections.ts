// The Providers page's other sections: the lanes and who calls which model, the day's spend, the
// bad turns with the recovery ladder, and the three oversight tiers. Each is built once and
// patched; while the page loads, each shows its layout with grey blocks.

import { KeyedList, h, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount, pct } from '../format.ts';
import { href } from '../routes.ts';
import {
  badTurnAction,
  breakerRule,
  breakerState,
  ladderSteps,
  lanes,
  oversightToday,
  roleLines,
  spendView,
  tiers,
} from '../provider-model.ts';
import type { LaneView, RoleLine, SpendView, Tier } from '../provider-model.ts';
import type { BadTurnKind, LadderSettings, ProvidersPage } from '../types.ts';

export interface Section {
  readonly el: HTMLElement;
  update(page: ProvidersPage | null): void;
}

/** A section's loading state: `busy` and `aria-busy` on it, its body hidden behind `sk`. */
function loading(el: HTMLElement, sk: HTMLElement, body: HTMLElement, page: ProvidersPage | null): page is null {
  const busy = page === null;
  el.classList.toggle('busy', busy);
  setAttr(el, 'aria-busy', busy ? 'true' : null);
  setHidden(sk, !busy);
  setHidden(body, busy);
  return busy;
}

const skelLines = (texts: readonly string[]): HTMLElement =>
  h('div', { class: 'sk-lines', 'aria-hidden': 'true' }, texts.map((t) => h('p', null, h('span', { class: 'skel' }, t))));

interface LaneEls {
  readonly title: HTMLElement;
  readonly text: HTMLElement;
  readonly fill: HTMLElement;
  readonly reserve: HTMLElement;
  readonly squares: KeyedList<boolean, HTMLSpanElement>;
  readonly reserveText: HTMLElement;
  readonly waiting: HTMLElement;
}

interface RoleEls {
  readonly role: HTMLElement;
  readonly model: HTMLElement;
  readonly more: HTMLElement;
  readonly note: HTMLElement;
}

export function createLanes(demo: boolean): Section {
  const laneParts = new WeakMap<HTMLElement, LaneEls>();
  const laneList = h('ul', { class: 'lanes' });
  const laneItems = new KeyedList<LaneView, HTMLLIElement>(laneList, {
    key: (l) => l.account,
    create: () => {
      const title = h('strong');
      const text = h('span', { class: 'ln-n' });
      const fill = h('span', { class: 'fill' });
      const squaresEl = h('span', { class: 'sq', 'aria-hidden': 'true' });
      const squares = new KeyedList<boolean, HTMLSpanElement>(squaresEl, {
        key: (_on, i) => String(i),
        create: () => h('span'),
        update: (sq, on) => {
          sq.classList.toggle('on', on);
        },
      });
      const reserveText = h('span', { class: 'note' });
      const reserve = h('div', { class: 'ln-res' }, squaresEl, reserveText);
      const waiting = h('span', { class: 'note' });
      const li = h(
        'li',
        null,
        h('div', { class: 'ln-h' }, title, text),
        h('span', { class: 'bar', 'aria-hidden': 'true' }, fill),
        reserve,
        waiting,
      );
      laneParts.set(li, { title, text, fill, reserve, squares, reserveText, waiting });
      return li;
    },
    update: (li, l) => {
      const e = laneParts.get(li);
      if (!e) return;
      setText(e.title, l.title);
      setText(e.text, l.text);
      setWidthPct(e.fill, l.share);
      e.fill.classList.toggle('is-ctl', l.lane === 'control');
      setHidden(e.reserve, l.reserve === null);
      if (l.reserve) {
        const { n, used } = l.reserve;
        e.squares.update(Array.from({ length: Math.min(n, 32) }, (_x, i) => i < used));
        setText(e.reserveText, `${fmtCount(n)} kept for the control lane, ${fmtCount(used)} in use`);
      }
      setText(e.waiting, l.waiting);
    },
  });
  const noLanes = h('p', { class: 'note' }, 'No account is in use yet.');
  const roleParts = new WeakMap<HTMLElement, RoleEls>();
  const roleList = h('dl', { class: 'roles' });
  const roleItems = new KeyedList<RoleLine, HTMLDivElement>(roleList, {
    key: (r) => r.role,
    create: () => {
      const role = h('dt');
      const model = h('span', { class: 'mono' });
      const more = h('span', { class: 'note' });
      const note = h('span', { class: 'rl-note' });
      const row = h('div', null, role, h('dd', null, model, more, note));
      roleParts.set(row, { role, model, more, note });
      return row;
    },
    update: (row, r) => {
      const e = roleParts.get(row);
      if (!e) return;
      setText(e.role, r.role);
      setText(e.model, r.model);
      setText(e.more, r.more);
      setHidden(e.more, r.more === '');
      setText(e.note, r.note);
      setHidden(e.note, r.note === '');
      e.note.classList.toggle('is-bad', r.state === 'over_budget' || r.state === 'not_configured');
    },
  });
  const queueLink = h('a', { href: href('/tasks', demo) }, 'the task queue');
  const body = h(
    'div',
    { class: 'sec-body' },
    laneList,
    noLanes,
    h('p', { class: 'note' }, 'Turns wait for a stream in priority order: control first, then the critical path, then the rest. Tasks wait in ', queueLink, '.'),
    h('h3', null, 'Who calls which model'),
    roleList,
  );
  const sk = skelLines(['Control lane · account', '0 of 0 streams in use', 'Bulk lane · account', '0 of 0 streams in use', 'Who calls which model']);
  const el = h('section', { class: 'panel pv-lanes', 'aria-labelledby': 'lanes-h' }, h('div', { class: 'ph' }, h('h2', { id: 'lanes-h' }, 'Lanes')), sk, body);
  return {
    el,
    update(page) {
      if (loading(el, sk, body, page)) return;
      const ls = lanes(page);
      laneItems.update(ls);
      setHidden(noLanes, ls.length > 0);
      roleItems.update(roleLines(page.roles));
    },
  };
}

interface SpendEls {
  readonly provider: HTMLElement;
  readonly badge: HTMLElement;
  readonly title: HTMLElement;
  readonly cap: HTMLElement;
  readonly fill: HTMLElement;
  readonly target: HTMLElement;
  readonly balance: HTMLElement;
}

const SPEND_STATE: Readonly<Record<SpendView['state'], readonly [string, string]>> = {
  normal: ['Under target', 'b-thinking'],
  warn: ['Past target', 'b-paused'],
  capped: ['At the cap', 'b-stopped'],
};

export function createSpend(clock: () => (at: number) => string): Section {
  const parts = new WeakMap<HTMLElement, SpendEls>();
  const list = h('ul', { class: 'spend' });
  const items = new KeyedList<SpendView, HTMLLIElement>(list, {
    key: (x) => x.provider,
    create: () => {
      const provider = h('strong');
      const badge = h('span', { class: 'badge' });
      const title = h('span');
      const cap = h('span', { class: 'note' });
      const fill = h('span', { class: 'fill' });
      const target = h('span', { class: 'sp-target' });
      const balance = h('span', { class: 'note' });
      const li = h(
        'li',
        null,
        h('div', { class: 'sp-h' }, provider, badge),
        h('div', { class: 'sp-n' }, title, cap),
        h('span', { class: 'bar sp-bar', 'aria-hidden': 'true' }, fill, target),
        balance,
      );
      parts.set(li, { provider, badge, title, cap, fill, target, balance });
      return li;
    },
    update: (li, x) => {
      const e = parts.get(li);
      if (!e) return;
      const [label, cls] = SPEND_STATE[x.state];
      setText(e.provider, x.provider);
      setText(e.badge, label);
      setAttr(e.badge, 'class', `badge ${cls}`);
      setText(e.title, x.title);
      setText(e.cap, x.cap);
      setWidthPct(e.fill, x.share);
      e.fill.classList.toggle('is-warn', x.state !== 'normal');
      e.target.style.setProperty('--at', `${x.targetAt}%`);
      setText(e.balance, x.balance);
    },
  });
  const none = h('p', { class: 'note' }, 'No provider has a daily budget. Set budget_target and budget_cap on a paid one in andaime.toml.');
  const body = h(
    'div',
    { class: 'sec-body' },
    list,
    none,
    h('p', { class: 'note' }, 'Days are UTC. At the cap an account is skipped until the next UTC day and the role keeps its other pool routes. With no route left, masters move to the worker model, watchdogs use rules only, and the overseer waits.'),
  );
  const sk = skelLines(['provider · Under target', '$0.00 of a $0.00 target', 'cap $0.00']);
  const el = h('section', { class: 'panel pv-spend', 'aria-labelledby': 'spend-h' }, h('div', { class: 'ph' }, h('h2', { id: 'spend-h' }, 'Spend today')), sk, body);
  return {
    el,
    update(page) {
      if (loading(el, sk, body, page)) return;
      const c = clock();
      items.update(page.spend.map((x) => spendView(x, c)));
      setHidden(list, page.spend.length === 0);
      setHidden(none, page.spend.length > 0);
    },
  };
}

interface KindEls {
  readonly label: HTMLElement;
  readonly n: HTMLElement;
  readonly action: HTMLElement;
}

export function createBadTurns(): Section {
  const tile = (label: string): readonly [HTMLElement, HTMLElement] => {
    const value = h('strong');
    return [h('div', { class: 'tile' }, h('span', { class: 'note' }, label), value), value];
  };
  const [todayTile, today] = tile('Bad turns today');
  const [fixedTile, fixed] = tile('Fixed by the ladder');
  const [parkedTile, parked] = tile('Parked for the owner');
  const [breakerTile, breaker] = tile('Breakers open');
  const kindParts = new WeakMap<HTMLElement, KindEls>();
  /** The day's bad turns and the ladder, for the rows' shares and actions. */
  let total = 0;
  let ladder: LadderSettings = { max_retries: 0, filter_streak: 0 };
  const tbody = h('tbody');
  const kinds = new KeyedList<BadTurnKind, HTMLTableRowElement>(tbody, {
    key: (k) => k.label,
    create: () => {
      const label = h('th', { scope: 'row' });
      const n = h('td', { class: 'num' });
      const action = h('td');
      const tr = h('tr', null, label, n, action);
      kindParts.set(tr, { label, n, action });
      return tr;
    },
    update: (tr, k) => {
      const e = kindParts.get(tr);
      if (!e) return;
      setText(e.label, k.label);
      setText(e.n, total === 0 ? fmtCount(k.n) : `${fmtCount(k.n)} · ${Math.round(pct(k.n, total))}%`);
      setText(e.action, badTurnAction(k.label, ladder));
    },
  });
  const table = h(
    'div',
    { class: 'tbl-x' },
    h(
      'table',
      { class: 't bt-tbl' },
      h('caption', { class: 'sr-only' }, 'Bad turns today, by what went wrong'),
      h('thead', null, h('tr', null, h('th', { scope: 'col' }, 'What went wrong'), h('th', { scope: 'col', class: 'num' }, 'Today'), h('th', { scope: 'col' }, 'What Andaime does'))),
      tbody,
    ),
  );
  const noBad = h('p', { class: 'note' }, 'No bad turn today.');
  const steps = h('ol', { class: 'ladder' });
  const stepParts = new WeakMap<HTMLElement, readonly [HTMLElement, HTMLElement]>();
  const stepItems = new KeyedList<{ readonly name: string; readonly text: string }, HTMLLIElement>(steps, {
    key: (x) => x.name,
    create: () => {
      const name = h('strong', { class: 'mono' });
      const text = h('span');
      const li = h('li', null, name, text);
      stepParts.set(li, [name, text]);
      return li;
    },
    update: (li, x) => {
      const e = stepParts.get(li);
      if (!e) return;
      setText(e[0], x.name);
      setText(e[1], x.text);
    },
  });
  const rule = h('dd');
  const breakersList = h('dd');
  const retries = h('dd');
  const streak = h('dd');
  const body = h(
    'div',
    { class: 'sec-body' },
    h('div', { class: 'tiles' }, todayTile, fixedTile, parkedTile, breakerTile),
    table,
    noBad,
    h('h3', null, 'The recovery ladder, for one turn'),
    steps,
    h(
      'dl',
      { class: 'set' },
      h('div', null, h('dt', null, 'Retries before compacting'), retries),
      h('div', null, h('dt', null, 'Content-filter stops before rescue'), streak),
      h('div', null, h('dt', null, 'Circuit breaker'), rule),
      h('div', null, h('dt', null, 'Breakers now'), breakersList),
    ),
  );
  const sk = skelLines(['0 bad turns today · 0 fixed · 0 parked', 'What went wrong · Today · What Andaime does', 'The recovery ladder, for one turn']);
  const el = h(
    'section',
    { class: 'panel pv-bad', 'aria-labelledby': 'bad-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'bad-h' }, 'Bad answers and retries')),
    sk,
    body,
  );
  return {
    el,
    update(page) {
      if (loading(el, sk, body, page)) return;
      const b = page.bad_turns;
      const open = page.providers.filter((p) => p.breaker?.open === true).length;
      setText(today, fmtCount(b.today));
      setText(fixed, b.today === 0 ? '0' : `${fmtCount(b.fixed)} · ${Math.round(pct(b.fixed, b.today))}%`);
      setText(parked, fmtCount(b.parked));
      setText(breaker, `${fmtCount(open)} of ${fmtCount(page.providers.filter((p) => p.breaker !== null).length)}`);
      breakerTile.classList.toggle('is-bad', open > 0);
      total = b.today;
      ladder = page.ladder;
      kinds.update(b.kinds);
      setHidden(table, b.kinds.length === 0);
      setHidden(noBad, b.kinds.length > 0);
      stepItems.update(ladderSteps(page.ladder));
      setText(retries, fmtCount(page.ladder.max_retries));
      setText(streak, fmtCount(page.ladder.filter_streak));
      setText(rule, breakerRule(page.breaker));
      const ready = page.providers.filter((p) => p.breaker !== null);
      setText(breakersList, ready.length === 0 ? 'none in use' : ready.map(breakerState).join('; '));
    },
  };
}

interface TierEls {
  readonly tag: HTMLElement;
  readonly title: HTMLElement;
  readonly text: HTMLElement;
  readonly note: HTMLElement;
}

export function createOversight(): Section {
  const parts = new WeakMap<HTMLElement, TierEls>();
  const list = h('ol', { class: 'tiers' });
  const items = new KeyedList<Tier, HTMLLIElement>(list, {
    key: (t) => t.tag,
    create: () => {
      const tag = h('span', { class: 'tier-tag mono' });
      const title = h('strong');
      const text = h('span');
      const note = h('span', { class: 'tier-note' });
      const li = h('li', null, tag, title, text, note);
      parts.set(li, { tag, title, text, note });
      return li;
    },
    update: (li, t) => {
      const e = parts.get(li);
      if (!e) return;
      setText(e.tag, t.tag);
      setText(e.title, t.title);
      setText(e.text, t.text);
      setText(e.note, t.note);
      setHidden(e.note, t.note === '');
    },
  });
  const today = h('p', { class: 'ov-today' });
  const body = h('div', { class: 'sec-body' }, list, today);
  const sk = skelLines(['Tier 0 · milliseconds', 'Tier 1 · seconds', 'Tier 2 · 20 to 60 seconds']);
  const el = h(
    'section',
    { class: 'oversight', 'aria-labelledby': 'ov-h' },
    h('h2', { id: 'ov-h' }, 'Oversight: fast watchers, slow judges'),
    h('p', { class: 'ov-lead' }, 'Cheap checks run on every step; a model is asked only when they raise a flag, and the strong one only when the fast ones agree.'),
    sk,
    body,
  );
  return {
    el,
    update(page) {
      if (loading(el, sk, body, page)) return;
      items.update(tiers(page));
      setText(today, oversightToday(page.oversight));
    },
  };
}
