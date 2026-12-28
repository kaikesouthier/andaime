// All findings of a project: what it found, how sure it is and how that was confirmed, to search and
// to narrow down. The Overview's card leads here. What is asked for is in the address
// (`?state=confirmed&group=Mail`), so a link and a reload show the same.

import { UnauthorizedError } from './api.ts';
import { KeyedList, h, setAttr, setHidden, setText } from './dom.ts';
import { DEMO_NOW, fmtCount } from './format.ts';
import { copyText } from './members.ts';
import type { Page, PageContext } from './page.ts';
import { ASK_KEYS, STATES, askOf, countText, follow, knownCommit, newsText, rememberVisit } from './results-model.ts';
import type { Ask, Findings } from './results-model.ts';
import { memoryStorage } from './project-memory.ts';
import type { AppState } from './store.ts';
import { createErrorBanner } from './views/banners.ts';
import { createFaults, createFindingsList } from './views/findings-list.ts';
import { createLeadHeader } from './views/page-header.ts';

/** The findings of one answer, and the most that are asked for at once when the list is read again. */
const PAGE = 50;
const MOST = 200;
/** After the last key, before the search is sent. */
const TYPING_MS = 250;

/** Puts text on the clipboard and says so. */
export function copyWith(ctx: Pick<PageContext, 'toast'>): (text: string) => void {
  return (text) => {
    copyText(text).then(
      () => {
        ctx.toast('Copied.');
      },
      () => {
        ctx.toast('This browser does not let the page copy here. Select the text and copy it.');
      },
    );
  };
}

interface Option {
  readonly value: string;
  readonly label: string;
}

/** A label with a list to pick one from; `all` stands for none of them. */
function choice(label: string, all: string, onPick: (value: string) => void): { readonly el: HTMLElement; update(options: readonly Option[], on: string): void } {
  const select = h('select', { class: 'inp' });
  select.addEventListener('change', () => {
    onPick(select.value);
  });
  let drawn = '';
  return {
    el: h('label', { class: 'fd-pick' }, label, select),
    update(options, on) {
      // One that no finding has any more stays to be seen, and to be taken back.
      const known = on === '' || options.some((o) => o.value === on) ? options : [{ value: on, label: `${on} (0)` }, ...options];
      const sig = JSON.stringify(known);
      if (sig !== drawn) {
        drawn = sig;
        select.replaceChildren(h('option', { value: '' }, all), ...known.map((o) => h('option', { value: o.value }, o.label)));
      }
      if (select.value !== on) select.value = on;
    },
  };
}

export function createFindings(ctx: PageContext): Page {
  let ask = askOf(ctx.params);
  let shown: Findings | null = null;
  /** Which answer is waited for: one to an older question is not shown. */
  let turn = 0;
  let stamp: string | undefined;
  let heard = false;
  let typing: ReturnType<typeof setTimeout> | undefined;
  const storage = memoryStorage(window);
  const project = ctx.project ?? '';
  const known = ctx.demo ? null : knownCommit(storage, project, ctx.now());
  const now = (): Date => new Date(ctx.demo ? DEMO_NOW : ctx.now());

  const header = createLeadHeader('Found and confirmed', ctx.demo);
  const back = h('a', { class: 'btn', href: ctx.href('/') }, 'Back to the Overview');
  header.right.append(back);
  const errorBanner = createErrorBanner('Could not load the findings.', () => {
    void load(false);
  });

  const states = new KeyedList<{ readonly id: string; readonly label: string; readonly n: number }, HTMLButtonElement>(h('div', { class: 'pills', role: 'group', 'aria-label': 'Show findings by their state' }), {
    key: (s) => s.id,
    create: (s) => {
      const b = h('button', { class: 'pill', type: 'button' }, s.label, ' ', h('span', { class: 'mono pill-n' }));
      b.addEventListener('click', () => {
        change({ state: s.id });
      });
      return b;
    },
    update: (b, s) => {
      setAttr(b, 'aria-pressed', s.id === ask.state ? 'true' : 'false');
      if (b.lastElementChild) setText(b.lastElementChild, fmtCount(s.n));
    },
  });
  const groups = choice('Group', 'All groups', (group) => {
    change({ group });
  });
  const results = choice('Result', 'All results', (result) => {
    change({ result });
  });
  const sort = choice('Order', 'Newest first', (to) => {
    change({ sort: to });
  });
  const input = h('input', { class: 'inp', type: 'search', placeholder: 'words in a finding', autocomplete: 'off', spellcheck: 'false', value: ask.q });
  input.addEventListener('input', () => {
    clearTimeout(typing);
    typing = setTimeout(() => {
      change({ q: input.value.trim() });
    }, TYPING_MS);
  });
  const filters = h('div', { class: 'fd-filters' }, h('label', { class: 'fd-pick fd-search' }, 'Search', input), groups.el, results.el, sort.el);

  const query = h('code', { class: 'mono' });
  const clear = h('button', { class: 'btn', type: 'button' }, 'Show all findings');
  clear.addEventListener('click', () => {
    change({ question: '' });
    header.heading.focus({ preventScroll: true });
  });
  const question = h('div', { class: 'fd-question', hidden: true }, h('span', null, 'Only findings whose number came from this question:'), query, clear);

  const count = h('p', { class: 'fd-count', role: 'status' });
  const list = createFindingsList({
    utc: ctx.demo,
    heading: 'h2',
    questionHref: (q) => ctx.href('/findings', { question: q }),
    onQuestion: (q) => {
      change({ state: '', group: '', result: '', q: '', question: q });
      header.heading.focus();
    },
    question: () => ask.question,
    copy: copyWith(ctx),
  });
  const more = h('button', { class: 'btn self-start', type: 'button', hidden: true }, 'Show more');
  more.addEventListener('click', () => {
    void load(true);
  });
  const faults = createFaults();
  const empty = h('p', { class: 'empty', hidden: true });
  const panel = h('section', { class: 'panel', 'aria-label': 'Findings' }, count, empty, list.el, more, faults.el);
  const el = h('div', { class: 'page' }, header.el, errorBanner.el, states.parent, filters, question, panel);

  function change(to: Partial<Ask>): void {
    clearTimeout(typing);
    ask = { ...ask, ...to };
    for (const key of ASK_KEYS) ctx.setParam(key, ask[key] === '' ? null : ask[key]);
    if (input.value.trim() !== ask.q) input.value = ask.q;
    void load(false);
    render();
  }

  /** Asks for the findings; `further`: the next ones too. Says whether an answer came. */
  async function load(further: boolean): Promise<boolean> {
    const mine = ++turn;
    const have = shown?.list ?? [];
    const offset = further ? have.length : 0;
    setAttr(panel, 'aria-busy', 'true');
    try {
      const limit = further ? PAGE : Math.min(MOST, Math.max(PAGE, have.length));
      const got = await ctx.api.findings({ ...ask, offset, limit, since: known ?? '' });
      if (mine !== turn) return true;
      const ids = new Set(have.map((f) => f.id));
      shown = further ? { ...got, list: [...have, ...got.list.filter((f) => !ids.has(f.id))] } : got;
      errorBanner.update(null);
      if (!ctx.demo) rememberVisit(storage, project, known, got.commit, ctx.now());
      return true;
    } catch (e) {
      if (mine !== turn || e instanceof UnauthorizedError) return true;
      errorBanner.update(e instanceof Error ? e.message : String(e));
      return false;
    } finally {
      if (mine === turn) {
        setAttr(panel, 'aria-busy', null);
        render();
      }
    }
  }

  const live = follow<boolean>({
    load: () => load(false).then((ok) => ok || Promise.reject(new Error('no answer'))),
    show: (got) => {
      if (got !== null) return;
      // They were taken away.
      turn++;
      shown = null;
      errorBanner.update(null);
      render();
    },
    // The page says it itself.
    failed: () => undefined,
    now: ctx.now,
  });

  function render(): void {
    const f = shown;
    const none = f === null && heard && stamp === undefined;
    header.setLead(none ? 'This project keeps no findings in docs/findings on main.' : 'What the project found, and what of it was confirmed and how.', f === null && !none);
    for (const part of [states.parent as HTMLElement, filters, panel]) setHidden(part, f === null);
    setHidden(question, f === null || ask.question === '');
    setText(query, ask.question);
    if (!f) return;
    states.update([{ id: '', label: 'All', n: f.total }, ...STATES.map((s) => ({ ...s, n: f.states[s.id] }))]);
    const named = (all: Findings['groups']): readonly Option[] => all.map((c) => ({ value: c.name, label: `${c.name} (${fmtCount(c.count)})` }));
    groups.update(named(f.groups), ask.group);
    results.update(named(f.results), ask.result);
    sort.update([{ value: 'seen', label: 'Most seen first' }], ask.sort);
    setHidden(groups.el, f.groups.length === 0);
    setHidden(results.el, f.results.length === 0);
    const news = newsText(f);
    setText(count, `${countText(f)}${news === '' ? '' : ` · ${news}`}`);
    list.update(f.list, now());
    setHidden(empty, f.matching > 0);
    setText(empty, f.total === 0 ? 'There is no finding that can be read yet.' : 'No finding fits that. Take a filter back or search for less.');
    const left = f.matching - f.list.length;
    setHidden(more, left <= 0 || f.list.length === 0);
    setText(more, `Show ${fmtCount(Math.min(PAGE, left))} more`);
    faults.update(f);
  }

  return {
    el,
    heading: header.heading,
    update(state: AppState) {
      const o = state.overview;
      if (o) {
        heard = true;
        stamp = o.results?.findings;
        live.update(stamp);
      } else if (state.error !== null) errorBanner.update(state.error);
      render();
    },
    destroy() {
      clearTimeout(typing);
      turn++;
    },
  };
}
