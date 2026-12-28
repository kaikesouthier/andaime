// The provider accounts as cards to pick from, and the picked account's settings, what it does
// now and its allowed request rate over the last 30 minutes. Built once, patched on each update.

import { KeyedList, h, s, setAttr, setAttrs, setHidden, setText, setWidthPct } from '../dom.ts';
import { CHART, accountCard, accountSettings, chartSummary, liveText, rateChart } from '../provider-model.ts';
import type { AccountCard, Setting } from '../provider-model.ts';
import { fmtNum } from '../format.ts';
import type { Account, ProvidersPage } from '../types.ts';

export interface AccountCardsView {
  readonly el: HTMLElement;
  /** `page: null` while loading. */
  update(page: ProvidersPage | null, selected: string | null): void;
}

interface CardEls {
  readonly name: HTMLElement;
  readonly env: HTMLElement;
  readonly roles: HTMLElement;
  readonly streams: HTMLElement;
  readonly rate: HTMLElement;
  readonly fill: HTMLElement;
  readonly note: HTMLElement;
}

export function createAccountCards(onPick: (id: string) => void): AccountCardsView {
  const parts = new WeakMap<HTMLElement, CardEls>();
  const grid = h('div', { class: 'acards' });
  const skeleton = h(
    'div',
    { class: 'acards busy', 'aria-hidden': 'true' },
    [0, 1].map(() =>
      h(
        'div',
        { class: 'acard' },
        h('span', { class: 'skel ac-name' }, 'account'),
        h('span', { class: 'skel ac-env' }, 'PROVIDER_API_KEY'),
        h('span', { class: 'skel ac-roles' }, 'overseer, masters and watchdogs'),
        h('span', { class: 'skel ac-n' }, 'streams 0 / 0 · 0 of 0 req/s'),
        h('span', { class: 'skel ac-note' }, 'No 429 in 30 min.'),
      ),
    ),
  );
  const empty = h('p', { class: 'empty' }, 'No provider in andaime.toml yet. Add one under [providers], with its API key in .env, and restart the controller.');
  const list = new KeyedList<AccountCard, HTMLButtonElement>(grid, {
    key: (c) => c.id,
    create: (c) => {
      const name = h('strong', { class: 'ac-name' });
      const env = h('span', { class: 'ac-env mono' });
      const roles = h('span', { class: 'ac-roles' });
      const streams = h('span');
      const rate = h('span');
      const fill = h('span', { class: 'fill' });
      const note = h('span', { class: 'ac-note' });
      const btn = h(
        'button',
        { class: 'acard', type: 'button' },
        name,
        env,
        roles,
        h('span', { class: 'ac-n' }, streams, rate),
        h('span', { class: 'bar', 'aria-hidden': 'true' }, fill),
        note,
      );
      btn.addEventListener('click', () => {
        onPick(c.id);
      });
      parts.set(btn, { name, env, roles, streams, rate, fill, note });
      return btn;
    },
    update: (btn, c) => {
      const e = parts.get(btn);
      if (!e) return;
      setText(e.name, c.id);
      setText(e.env, c.env);
      setText(e.roles, c.roles);
      setText(e.streams, c.streams);
      setText(e.rate, c.rate);
      setWidthPct(e.fill, c.share);
      e.fill.classList.toggle('is-warn', c.level === 'warn');
      setText(e.note, c.note);
      setAttr(e.note, 'class', `ac-note an-${c.level}`);
    },
  });
  const el = h('section', { class: 'accounts', 'aria-label': 'Provider accounts' }, skeleton, grid, empty);
  let selected: string | null = null;
  return {
    el,
    update(page, sel) {
      selected = sel;
      const loading = page === null;
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      setHidden(skeleton, !loading);
      setHidden(grid, loading || page.accounts.length === 0);
      setHidden(empty, loading || page.accounts.length > 0);
      list.update(page ? page.accounts.map((a) => accountCard(page, a)) : []);
      for (const btn of grid.children) setAttr(btn, 'aria-pressed', btn === list.get(selected ?? '') ? 'true' : 'false');
    },
  };
}

export interface AccountSettingsView {
  readonly el: HTMLElement;
  update(page: ProvidersPage | null, account: Account | null): void;
}

interface SettingEls {
  readonly dt: HTMLElement;
  readonly value: HTMLElement;
  readonly note: HTMLElement;
}

export function createAccountSettings(): AccountSettingsView {
  const title = h('span', { class: 'skel' }, 'account');
  const heading = h('h2', { id: 'pv-set-h' }, title, ' settings');
  const dl = h('dl', { class: 'set' });
  const pairs = new WeakMap<HTMLElement, SettingEls>();
  // A <div> per pair inside the <dl>, so the keyed list moves dt and dd together.
  const settings = new KeyedList<Setting, HTMLDivElement>(dl, {
    key: (x) => x.key,
    create: () => {
      const dt = h('dt');
      const value = h('span');
      const note = h('span', { class: 'dd-note' });
      const row = h('div', null, dt, h('dd', null, value, note));
      pairs.set(row, { dt, value, note });
      return row;
    },
    update: (row, x) => {
      const e = pairs.get(row);
      if (!e) return;
      setText(e.dt, x.key);
      setText(e.value, x.value);
      e.value.classList.toggle('mono', x.mono === true);
      setText(e.note, x.note ?? '');
      setHidden(e.note, x.note === undefined);
    },
  });
  const skel = h(
    'dl',
    { class: 'set', 'aria-hidden': 'true' },
    ['Endpoint', 'API key', 'Models', 'Max concurrency', 'Max request rate'].map((k) =>
      h('div', null, h('dt', null, k), h('dd', null, h('span', { class: 'skel' }, 'a value as long as most'))),
    ),
  );
  const live = h('p', { class: 'pv-live', role: 'status' });
  const where = h('p', { class: 'note' }, 'Providers and their limits are read from andaime.toml when the controller starts; to add or change one, edit [providers] there and restart it.');

  // The rate chart: lines only, stretched to the box; its labels are HTML, so they never scale.
  const top = s('line', { class: 'rc-top', x1: CHART.left, x2: CHART.right, 'vector-effect': 'non-scaling-stroke' });
  const axis = s('line', { class: 'c-axis', x1: CHART.left, x2: CHART.right, y1: CHART.bottom, y2: CHART.bottom, 'vector-effect': 'non-scaling-stroke' });
  const used = s('polyline', { class: 'rc-used', fill: 'none', 'vector-effect': 'non-scaling-stroke' });
  const allowed = s('path', { class: 'rc-allowed', fill: 'none', 'vector-effect': 'non-scaling-stroke' });
  const cutsG = s('g', { class: 'rc-cuts' });
  const cuts = new KeyedList<number, SVGLineElement>(cutsG, {
    key: (_x, i) => String(i),
    create: () => s('line', { y1: CHART.top, y2: CHART.bottom, 'vector-effect': 'non-scaling-stroke' }),
    update: (line, x) => {
      setAttrs(line, { x1: x, x2: x });
    },
  });
  const svg = s('svg', { viewBox: `0 0 ${CHART.w} ${CHART.h}`, preserveAspectRatio: 'none', 'aria-hidden': 'true' }, top, axis, used, allowed, cutsG);
  const maxLabel = h('span', { class: 'rc-max' });
  const chartBox = h('div', { class: 'rchart' }, svg, maxLabel, h('span', { class: 'rc-from' }, '30 min ago'), h('span', { class: 'rc-now' }, 'now'));
  const summary = h('p', { class: 'sr-only' });
  const noHistory = h('p', { class: 'note' }, 'Not enough history yet: a point is added every minute.');
  const legend = h(
    'p',
    { class: 'rc-legend', 'aria-hidden': 'true' },
    h('span', { class: 'rl rl-allowed' }, 'allowed'),
    h('span', { class: 'rl rl-used' }, 'used'),
    h('span', { class: 'rl rl-cut' }, 'a 429'),
    h('span', { class: 'rl rl-top' }, 'max rate'),
  );
  const figure = h('figure', { class: 'rfig' }, h('figcaption', null, 'Allowed request rate, last 30 minutes'), chartBox, legend, summary, noHistory);

  const body = h('div', { class: 'sec-body' }, skel, dl, live, where, figure);
  const none = h('p', { class: 'empty' }, 'Pick an account above.');
  const el = h('section', { class: 'panel pv-set', 'aria-labelledby': 'pv-set-h' }, h('div', { class: 'ph' }, heading), body, none);

  return {
    el,
    update(page, a) {
      const loading = page === null;
      el.classList.toggle('busy', loading);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      setHidden(body, !loading && a === null);
      setHidden(none, loading || a !== null);
      setHidden(skel, !loading);
      setHidden(dl, loading);
      for (const x of [live, where, figure]) setHidden(x, loading || a === null);
      if (loading || !a) {
        title.classList.add('skel');
        return;
      }
      title.classList.remove('skel');
      setText(title, a.id);
      settings.update(accountSettings(page, a));
      setText(live, liveText(a));
      const g = a.limiter ? rateChart(a.history, a.limiter.max_rps) : null;
      setHidden(chartBox, g === null);
      setHidden(legend, g === null);
      setHidden(noHistory, g !== null);
      setText(summary, chartSummary(a));
      if (!g || !a.limiter) return;
      setAttrs(top, { y1: g.top, y2: g.top });
      setAttr(allowed, 'd', g.allowed);
      setAttr(used, 'points', g.used);
      cuts.update(g.cuts);
      setText(maxLabel, `${fmtNum(a.limiter.max_rps)}/s`);
      maxLabel.style.setProperty('--y', `${Math.round((g.top / CHART.h) * 1000) / 10}%`);
    },
  };
}
