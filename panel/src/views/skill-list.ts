// The Skills page: what skills are, three figures, and a card for each skill. Those in use come
// first and say how work with them went; those nobody needed yet stay quiet below them.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtCount, plural } from '../format.ts';
import type { PageContext } from '../page.ts';
import { FILTERS, SENT_BACK_MEANS, SKILLS_LEAD, comesText, figures, filterCount, filterOf, openedText, shortAbout, shownSkills, skillName } from '../skills-model.ts';
import type { SkillFilter } from '../skills-model.ts';
import type { SkillInfo, SkillsPage } from '../types.ts';
import { createLeadHeader } from './page-header.ts';
import { createFigures } from './skill-figures.ts';
import { createWent } from './skill-went.ts';

export interface SkillListView {
  readonly heading: HTMLElement;
  /** What the page is made of, in order; its header is the first. */
  readonly parts: readonly HTMLElement[];
  /** `null` while loading. */
  update(page: SkillsPage | null): void;
}

interface Card {
  readonly about: HTMLElement;
  readonly get: HTMLElement;
  readonly tasks: HTMLElement;
  readonly opened: HTMLElement;
  readonly went: ReturnType<typeof createWent>;
}

export function createSkillList(ctx: PageContext): SkillListView {
  let page: SkillsPage | null = null;
  let filter = filterOf(ctx.params.get('show'));
  let search = ctx.params.get('q') ?? '';

  const header = createLeadHeader('Skills', ctx.demo);
  const stats = createFigures('Skills in short');

  // ---- The filter and the search ----------------------------------------------------------------

  const pills = FILTERS.map(([id, label]) => {
    const n = h('span', { class: 'mono pill-n skel' }, '12');
    const b = h('button', { class: 'pill', type: 'button' }, label, ' ', n);
    b.addEventListener('click', () => {
      show(id, search);
    });
    return { id, b, n };
  });
  const input = h('input', { class: 'inp search-inp', type: 'search', placeholder: 'name or what it is for', autocomplete: 'off', spellcheck: 'false' });
  input.value = search;
  input.addEventListener('input', () => {
    show(filter, input.value);
  });
  const filters = h(
    'div',
    { class: 'filters' },
    h('div', { class: 'pills', role: 'group', 'aria-label': 'Show skills' }, pills.map((p) => p.b)),
    h('label', { class: 'search' }, 'Search', input),
  );
  const said = h('p', { class: 'sr-only', role: 'status' });

  function show(f: SkillFilter, q: string): void {
    filter = f;
    search = q;
    ctx.setParam('show', f === 'all' ? null : f);
    ctx.setParam('q', q.trim() === '' ? null : q);
    render();
    const n = usedList.size + quietList.size;
    if (page) setText(said, n === 0 ? 'No skill fits.' : `${plural(n, 'skill')} shown.`);
  }

  // ---- The cards --------------------------------------------------------------------------------

  const cards = new WeakMap<HTMLElement, Card>();
  /** The name is the link, and its click area is the whole card. */
  const title = (s: SkillInfo): HTMLElement =>
    h('div', { class: 'sk-top' }, h('h3', null, h('a', { href: ctx.href('/skills', { skill: s.name }) }, skillName(s.name))), s.own ? h('span', { class: 'badge b-idle' }, 'This project') : null);

  const usedEl = h('ul', { class: 'sk-grid' });
  const usedList = new KeyedList<SkillInfo, HTMLLIElement>(usedEl, {
    key: (s) => `${s.name} ${String(s.own)}`,
    create: (s) => {
      const c: Card = { about: h('p', { class: 'sk-about' }), get: h('p', { class: 'sk-get' }), tasks: h('strong'), opened: h('span'), went: createWent() };
      const el = h('li', { class: 'sk-card' }, title(s), c.about, c.get, h('div', { class: 'sk-foot' }, h('p', { class: 'sk-n' }, c.tasks, ' ', c.opened), c.went.el));
      cards.set(el, c);
      return el;
    },
    update: (el, s) => {
      const c = cards.get(el);
      if (!c) return;
      setText(c.about, shortAbout(s.about));
      // The project's own carry a badge.
      setText(c.get, `${comesText(s)}${s.own ? '' : ' · from Andaime'}`);
      setText(c.tasks, plural(s.went.tasks, 'task'));
      const opened = openedText(s.went);
      setText(c.opened, opened === null ? '' : `· ${opened}`);
      c.went.update(s.went);
    },
  });

  const quietEl = h('ul', { class: 'sk-grid sk-quiet' });
  const quietList = new KeyedList<SkillInfo, HTMLLIElement>(quietEl, {
    key: (s) => `${s.name} ${String(s.own)}`,
    create: (s) => h('li', { class: 'sk-card' }, title(s), h('p', { class: 'sk-about' }), h('p', { class: 'sk-get' })),
    update: (el, s) => {
      const [about, get] = el.querySelectorAll('p');
      if (about) setText(about, shortAbout(s.about));
      if (get) setText(get, comesText(s));
    },
  });

  const over = h('span', { class: 'note' });
  const used = h(
    'section',
    { class: 'sk-sec', 'aria-labelledby': 'sk-used-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'sk-used-h', class: 'sec-h' }, 'In use'), over),
    h('p', { class: 'note sk-means' }, SENT_BACK_MEANS),
    usedEl,
  );
  const quiet = h(
    'section',
    { class: 'sk-sec', 'aria-labelledby': 'sk-quiet-h' },
    h('h2', { id: 'sk-quiet-h', class: 'sec-h' }, 'Not needed yet'),
    h('p', { class: 'note sk-means' }, 'No task has called for these so far. They are here for when one does.'),
    quietEl,
  );
  const empty = h('p', { class: 'empty' });
  const skeleton = h(
    'ul',
    { class: 'sk-grid busy', 'aria-hidden': 'true' },
    [1, 2, 3, 4, 5, 6].map(() =>
      h(
        'li',
        { class: 'sk-card' },
        h('p', { class: 'skel' }, 'Visual design'),
        h('p', { class: 'skel' }, 'What it is for, in one sentence as long as most of them are.'),
        h('p', { class: 'skel' }, 'Comes with page work'),
      ),
    ),
  );

  function render(): void {
    const p = page;
    header.setLead(p ? SKILLS_LEAD : '', p === null);
    stats.update(p ? figures(p) : null);
    filters.classList.toggle('busy', p === null);
    for (const { id, b, n } of pills) {
      setAttr(b, 'aria-pressed', id === filter ? 'true' : 'false');
      if (p) setText(n, fmtCount(filterCount(p, id)));
    }
    setHidden(skeleton, p !== null);
    const list = p ? shownSkills(p, filter, search) : { used: [], unused: [] };
    usedList.update(list.used);
    quietList.update(list.unused);
    setHidden(used, list.used.length === 0);
    setHidden(quiet, list.unused.length === 0);
    setText(over, p ? `Counted over ${plural(p.projects, 'project')}` : '');
    setHidden(over, p === null || p.projects < 2);
    setHidden(empty, p === null || list.used.length + list.unused.length > 0);
    setText(empty, search.trim() !== '' ? `No skill fits “${search.trim()}”.` : filter === 'used' ? 'No task has had a skill yet.' : filter === 'unused' ? 'Every skill has been used.' : 'There are no skills.');
  }
  render();

  return {
    heading: header.heading,
    parts: [header.el, stats.el, filters, said, skeleton, used, quiet, empty],
    update(next) {
      page = next;
      render();
    },
  };
}
