// The Settings page's sections that show andaime.toml: the run (goal, done-test, the merge gate's
// checks), the budget per paid provider, and the model of each role. Each is built once; an
// update rewrites only what changed. While the page loads they show grey blocks in their shape.

import { KeyedList, h, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount } from '../format.ts';
import { BUDGET_BADGE, NO_GOAL, ROLE_LABEL, ROLE_TEXT, hasGoal, limitsLine, modelText, firstSearchText, searxngKeyText, searxngText, spentLine, spentPct, targetPct } from '../settings-model.ts';
import type { BudgetDay, GateCheck, RoleModels, RunView, SearchView } from '../types.ts';

export interface SectionView<T> {
  readonly el: HTMLElement;
  /** `data: null` while loading. */
  update(data: T | null): void;
}

function sk(text: string): HTMLElement {
  return h('span', { class: 'skel' }, text);
}

export function createRunSection(): SectionView<RunView> {
  const project = h('dd', { class: 'mono' }, sk('project-name'));
  const goal = h('dd', { class: 'goal' }, sk('What the run builds, in a sentence or two about this long, loading.'));
  const done = h('dd', { class: 'mono' }, sk('pnpm e2e'));
  const body = h('tbody');
  const rows = new KeyedList<GateCheck, HTMLTableRowElement>(body, {
    key: (c) => c.name,
    create: () => h('tr', null, h('th', { scope: 'row' }), h('td', { class: 'mono' }), h('td', { class: 'num' })),
    update: (tr, c) => {
      const [name, command, timeout] = Array.from(tr.children);
      if (name) setText(name, c.name);
      if (command) setText(command, c.command);
      if (timeout) setText(timeout, `${fmtCount(c.timeout_secs)} s`);
    },
  });
  const table = h(
    'table',
    { class: 't' },
    h('caption', { class: 'sr-only' }, 'Merge gate checks'),
    h('thead', null, h('tr', null, h('th', { scope: 'col' }, 'Check'), h('th', { scope: 'col' }, 'Command'), h('th', { scope: 'col', class: 'num' }, 'Timeout'))),
    body,
  );
  const tableWrap = h('div', { class: 'tbl-x' }, table);
  const noChecks = h('p', { class: 'empty' }, 'No checks: the gate merges what the done-test passes.');
  const facts = h('div', { class: 'run-facts' }, h('dl', { class: 'kv' }, h('dt', null, 'Project'), project, h('dt', null, 'Goal'), goal, h('dt', null, 'Done-test'), done), h('h3', null, 'Merge gate checks'), tableWrap, noChecks);
  const later = h('p', { class: 'empty', hidden: true }, NO_GOAL);
  const el = h('section', { class: 'panel set-run', 'aria-labelledby': 'run-h' }, h('div', { class: 'ph' }, h('h2', { id: 'run-h' }, 'Run')), facts, later);
  return {
    el,
    update(run) {
      el.classList.toggle('busy', run === null);
      setAttr(el, 'aria-busy', run === null ? 'true' : null);
      setHidden(tableWrap, run === null || run.checks.length === 0);
      setHidden(noChecks, run === null || run.checks.length > 0);
      setHidden(facts, run !== null && !hasGoal(run));
      setHidden(later, run === null || hasGoal(run));
      if (run === null) return;
      setText(project, run.project);
      setText(goal, run.goal);
      setText(done, run.done_test ?? 'None: the masters decide when the run is done.');
      done.classList.toggle('mono', run.done_test !== null);
      rows.update(run.checks);
    },
  };
}

interface BudgetEls {
  readonly badge: HTMLElement;
  readonly fill: HTMLElement;
  readonly target: HTMLElement;
  readonly bar: HTMLElement;
  readonly spent: HTMLElement;
  readonly limits: HTMLElement;
}

export function createBudgetSection(): SectionView<readonly BudgetDay[]> {
  const parts = new WeakMap<HTMLElement, BudgetEls>();
  const list = h('ul', { class: 'budgets' });
  const items = new KeyedList<BudgetDay, HTMLLIElement>(list, {
    key: (b) => b.provider,
    create: (b) => {
      const badge = h('span', { class: 'badge' });
      const fill = h('span', { class: 'bg-fill' });
      const target = h('span', { class: 'bg-target', 'aria-hidden': 'true' });
      const bar = h('div', { class: 'bg-bar', role: 'img' }, fill, target);
      const spent = h('strong', { class: 'bg-spent' });
      const limits = h('span', { class: 'note' });
      const li = h(
        'li',
        { class: 'budget' },
        h('div', { class: 'bg-top' }, h('strong', { class: 'mono' }, b.provider), badge),
        bar,
        h('div', { class: 'bg-nums' }, spent, limits),
      );
      parts.set(li, { badge, fill, target, bar, spent, limits });
      return li;
    },
    update: (li, b) => {
      const e = parts.get(li);
      if (!e) return;
      const badge = BUDGET_BADGE[b.state];
      setText(e.badge, badge.text);
      setAttr(e.badge, 'class', badge.cls);
      setWidthPct(e.fill, spentPct(b));
      setAttr(e.fill, 'class', `bg-fill bg-${b.state}`);
      e.target.style.insetInlineStart = `${targetPct(b)}%`;
      setAttr(e.bar, 'aria-label', `${b.provider}: ${spentLine(b)}, ${limitsLine(b)}`);
      setText(e.spent, spentLine(b));
      setText(e.limits, limitsLine(b));
    },
  });
  const skeleton = h(
    'div',
    { class: 'budget', 'aria-hidden': 'true' },
    sk('deepseek Under target'),
    h('div', { class: 'bg-bar' }),
    sk('$4.12 of $5.00 today · Target $5.00 · cap $20.00'),
  );
  const empty = h('p', { class: 'empty' }, 'No budget set: paid calls are not counted against a limit. [budget.<provider>] in andaime.toml sets a day’s target and cap.');
  const el = h(
    'section',
    { class: 'panel set-budget', 'aria-labelledby': 'budget-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'budget-h' }, 'Budget'), h('span', { class: 'note' }, 'Per paid provider, per UTC day')),
    list,
    skeleton,
    empty,
    h('p', { class: 'note' }, 'Past the target the panel warns; at the cap that provider’s calls stop until the next day.'),
  );
  return {
    el,
    update(budget) {
      el.classList.toggle('busy', budget === null);
      setAttr(el, 'aria-busy', budget === null ? 'true' : null);
      setHidden(skeleton, budget !== null);
      setHidden(list, budget === null || budget.length === 0);
      setHidden(empty, budget === null || budget.length > 0);
      items.update(budget ?? []);
    },
  };
}

interface RoleEls {
  readonly main: HTMLElement;
  readonly fallback: HTMLElement;
  readonly rescue: HTMLElement;
}

export function createRolesSection(): SectionView<readonly RoleModels[]> {
  const parts = new WeakMap<HTMLTableRowElement, RoleEls>();
  const body = h('tbody');
  const rows = new KeyedList<RoleModels, HTMLTableRowElement>(body, {
    key: (r) => r.role,
    create: (r) => {
      const main = h('td', { class: 'mono' });
      const fallback = h('td', { class: 'mono' });
      const rescue = h('td', { class: 'mono' });
      const tr = h(
        'tr',
        null,
        h('th', { scope: 'row' }, h('span', { class: 'role-n' }, ROLE_LABEL[r.role]), h('span', { class: 'note' }, ROLE_TEXT[r.role])),
        main,
        fallback,
        rescue,
      );
      parts.set(tr, { main, fallback, rescue });
      return tr;
    },
    update: (tr, r) => {
      const e = parts.get(tr);
      if (!e) return;
      setText(e.main, modelText(r.main));
      setText(e.fallback, r.fallback === null ? '—' : modelText(r.fallback));
      setText(e.rescue, r.rescue === null ? '—' : modelText(r.rescue));
    },
  });
  const table = h(
    'table',
    { class: 't roles' },
    h('caption', { class: 'sr-only' }, 'The model of each role'),
    h(
      'thead',
      null,
      h(
        'tr',
        null,
        h('th', { scope: 'col' }, 'Role'),
        h('th', { scope: 'col' }, 'Model'),
        h('th', { scope: 'col' }, 'When it fails'),
        h('th', { scope: 'col' }, 'Rescue'),
      ),
    ),
    body,
  );
  const skeleton = h('div', { class: 'roles-sk', 'aria-hidden': 'true' }, [1, 2, 3, 4].map(() => sk('Workers · driftwood · qwen-3.8-max')));
  const el = h(
    'section',
    { class: 'panel set-roles', 'aria-labelledby': 'roles-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'roles-h' }, 'Models'), h('span', { class: 'note' }, 'Which provider and model each role calls')),
    h('div', { class: 'tbl-x' }, table),
    skeleton,
  );
  return {
    el,
    update(roles) {
      el.classList.toggle('busy', roles === null);
      setAttr(el, 'aria-busy', roles === null ? 'true' : null);
      setHidden(skeleton, roles !== null);
      setHidden(table, roles === null);
      rows.update(roles ?? []);
    },
  };
}

export function createSearchSection(): SectionView<SearchView> {
  const first = h('dd', { class: 'mono' }, sk('search.example, API_KEY (set)'));
  const searxng = h('dd', { class: 'mono' }, sk('searx.example'));
  const key = h('dd', { class: 'mono' }, sk('SEARXNG_API_KEY (set)'));
  const brave = h('dd', { class: 'mono' }, sk('Not configured'));
  const el = h(
    'section',
    { class: 'panel set-search', 'aria-labelledby': 'search-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'search-h' }, 'Web search'), h('span', { class: 'note' }, 'Backends beyond the free services')),
    h('dl', { class: 'kv' }, h('dt', null, 'Asked first'), first, h('dt', null, 'SearXNG'), searxng, h('dt', null, 'API key'), key, h('dt', null, 'Brave Search'), brave),
    h(
      'p',
      { class: 'note' },
      'Your own service is asked first. The free services, SearXNG and Brave fill in when it gives too little. Keys come from the controller’s environment, never from andaime.toml.',
    ),
  );
  return {
    el,
    update(search) {
      el.classList.toggle('busy', search === null);
      setAttr(el, 'aria-busy', search === null ? 'true' : null);
      if (search === null) return;
      setText(first, firstSearchText(search));
      setText(searxng, searxngText(search));
      setText(key, searxngKeyText(search));
      setText(brave, search.brave_configured ? 'Configured' : 'Not configured');
    },
  };
}
