// A skill opened: what it says, its parts, its versions side by side, and the last tasks that had
// it. The shown part is in the address (`?skill=databases&part=locks`), so a reload keeps it.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { DEMO_NOW, plural } from '../format.ts';
import { markdown, titled } from '../markdown.ts';
import { onDay, when } from '../moment.ts';
import type { PageContext } from '../page.ts';
import { pageUrl } from '../routes.ts';
import { comesText, outcome, openedText, skillName } from '../skills-model.ts';
import type { Figure } from '../skills-model.ts';
import { TASK_STATE_LABEL, TONE } from '../task-model.ts';
import type { SkillDetail, SkillInfo, SkillVersion, SkillWork } from '../types.ts';
import { createLeadHeader } from './page-header.ts';
import { createFigures } from './skill-figures.ts';
import { createWent } from './skill-went.ts';

export interface SkillDetailView {
  readonly heading: HTMLElement;
  /** What the page is made of, in order; the way back is the first. */
  readonly parts: readonly HTMLElement[];
  /** `undefined` while loading, `null` when there is no such skill. */
  update(detail: SkillDetail | null | undefined): void;
}

const FILE = /^(?:references\/)?([a-z0-9][a-z0-9_-]*)\.md$/i;

function detailFigures(s: SkillInfo): readonly Figure[] {
  const o = outcome(s.went);
  const few = o.share === null;
  const how = s.comes === 'files' ? s.patterns.join(', ') : s.comes === 'asked' ? 'Agents open it themselves' : 'Agents can open it themselves too';
  return [
    { label: 'How agents get it', value: comesText(s), unit: '', note: how },
    { label: 'Tasks that had it', value: String(s.went.tasks), unit: '', note: openedText(s.went) ?? (s.went.tasks === 0 ? 'No task has needed it yet' : 'It came with all of them') },
    { label: 'Sent back at least once', value: few ? 'Too few to tell yet' : `${o.share}%`, unit: '', note: few ? `${plural(s.went.landed, 'task')} finished so far` : `${o.of}. Not a grade for the skill.` },
  ];
}

export function createSkillDetail(ctx: PageContext, name: string): SkillDetailView {
  let shown: SkillDetail | null | undefined;
  let part = ctx.params.get('part');
  /** What the text was drawn from: it stays as it is, and keeps the reader's place, until this changes. */
  let drawn = '';

  const back = h('p', { class: 'sk-back' }, h('a', { href: ctx.href('/skills') }, '← All skills'));
  const header = createLeadHeader(skillName(name), ctx.demo);
  const from = h('span', { class: 'badge b-idle' });
  header.heading.after(from);
  const stats = createFigures('The skill in short');

  // ---- What it says -----------------------------------------------------------------------------

  const partBar = h('div', { class: 'pills', role: 'group', 'aria-label': 'Parts of the skill' });
  const partList = new KeyedList<string | null, HTMLButtonElement>(partBar, {
    key: (p) => p ?? '',
    create: (p) => {
      const b = h('button', { class: 'pill', type: 'button' }, p === null ? 'The skill' : skillName(p));
      b.addEventListener('click', () => {
        open(p, false);
      });
      return b;
    },
    update: (b, p) => {
      setAttr(b, 'aria-pressed', p === part ? 'true' : 'false');
    },
  });
  const textTitle = h('h2', { id: 'sk-text-h', tabindex: -1 });
  const text = h('div', { class: 'md' });
  const textSk = h('div', { class: 'diff-sk', 'aria-hidden': 'true' }, [1, 2, 3, 4, 5, 6].map(() => h('span')));
  const textSec = h('section', { class: 'panel sk-text', 'aria-labelledby': 'sk-text-h' }, partBar, textTitle, textSk, text);

  function open(p: string | null, focus: boolean): void {
    part = p;
    ctx.setParam('part', p);
    renderText();
    if (focus) textTitle.focus();
  }

  /** A part that the text names, as a link that opens it here. */
  function partLink(path: string): HTMLElement | null {
    const found = FILE.exec(path)?.[1];
    if (found === undefined || !shown?.parts.some((p) => p.name === found)) return null;
    const a = h('a', { href: ctx.href('/skills', { skill: name, part: found }) }, skillName(found));
    a.addEventListener('click', (ev) => {
      if (ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.altKey) return;
      ev.preventDefault();
      open(found, true);
    });
    return a;
  }

  function renderText(): void {
    const d = shown;
    setHidden(textSk, d !== undefined);
    setText(textTitle, d ? textTitle.textContent : 'What it says');
    if (!d) return;
    const chosen = d.parts.find((p) => p.name === part);
    if (!chosen) part = null;
    partList.update([null, ...d.parts.map((p) => p.name)]);
    setHidden(partBar, d.parts.length === 0);
    const sign = `${d.skill.version} ${part ?? ''}`;
    if (sign === drawn) return;
    drawn = sign;
    const { title, rest } = titled(chosen?.text ?? d.text);
    setText(textTitle, chosen ? (title ?? skillName(chosen.name)) : 'What it says');
    text.replaceChildren(markdown(rest, { down: 1, file: partLink }));
  }

  const now = (): Date => new Date(ctx.demo ? DEMO_NOW : ctx.now());

  // ---- Its versions -----------------------------------------------------------------------------

  const wents = new WeakMap<Element, { readonly label: HTMLElement; readonly tasks: HTMLElement; readonly went: ReturnType<typeof createWent> }>();
  const versionsEl = h('ol', { class: 'sk-vers' });
  const versionList = new KeyedList<SkillVersion, HTMLLIElement>(versionsEl, {
    key: (v) => v.version,
    create: (v) => {
      const e = { label: h('strong'), tasks: h('span'), went: createWent() };
      const el = h('li', null, h('p', { class: 'sk-ver' }, e.label, e.tasks, h('span', { class: 'mono sk-hash', title: 'The version’s id' }, v.version)), e.went.el);
      wents.set(el, e);
      return el;
    },
    update: (el, v) => {
      const e = wents.get(el);
      if (!e) return;
      const until = v.went.last_at === null ? 'Before' : `Until ${onDay(v.went.last_at, now(), ctx.demo)}`;
      setText(e.label, v.version === shown?.skill.version ? 'Now' : until);
      setText(e.tasks, v.went.tasks === 0 ? 'no task yet' : plural(v.went.tasks, 'task'));
      e.went.update(v.went);
    },
  });
  const versionsNote = h('p', { class: 'note' });
  const versionsSec = h('section', { class: 'panel', 'aria-labelledby': 'sk-vers-h' }, h('h2', { id: 'sk-vers-h' }, 'Versions'), versionsEl, versionsNote);

  // ---- The last tasks ---------------------------------------------------------------------------

  const workParts = new WeakMap<Element, { readonly state: HTMLElement; readonly meta: HTMLElement }>();
  const workEl = h('ul', { class: 'sk-work' });
  const workList = new KeyedList<SkillWork, HTMLLIElement>(workEl, {
    key: (w) => `${w.project} ${w.id}`,
    create: (w) => {
      const e = { state: h('span'), meta: h('p', { class: 'note' }) };
      // A task of another project is on that project's page.
      const to = ctx.demo ? ctx.href('/tasks', { task: w.id }) : pageUrl('/tasks', false, { task: w.id }, w.project);
      const el = h('li', null, h('p', { class: 'sk-task' }, h('a', { href: to }, h('span', { class: 'mono' }, w.id), ' ', w.title), e.state), e.meta);
      workParts.set(el, e);
      return el;
    },
    update: (el, w) => {
      const e = workParts.get(el);
      if (!e) return;
      setText(e.state, TASK_STATE_LABEL[w.state]);
      setAttr(e.state, 'class', `badge tb-${TONE[w.state]}`);
      const elsewhere = !ctx.demo && ctx.project !== null && w.project !== ctx.project ? w.project : null;
      const meta = [when(w.at, now(), ctx.demo), elsewhere, w.opened ? 'opened it itself' : null, w.sent_back && w.state !== 'sent_back' ? 'sent back before' : null];
      setText(e.meta, meta.filter((x) => x !== null).join(' · '));
    },
  });
  const workEmpty = h('p', { class: 'empty' }, 'No task has had this skill yet.');
  const workSec = h('section', { class: 'panel', 'aria-labelledby': 'sk-work-h' }, h('h2', { id: 'sk-work-h' }, 'Last tasks with it'), workEl, workEmpty);

  const row = h('div', { class: 'row' }, textSec, h('div', { class: 'sk-side' }, versionsSec, workSec));
  const missing = h('p', { class: 'empty' }, 'There is no skill of this name. It may have been renamed or taken out.');

  function render(): void {
    const d = shown;
    header.setLead(d ? d.skill.about : '', d === undefined);
    setHidden(from, !d);
    setHidden(missing, d !== null);
    setHidden(stats.el, d === null);
    setHidden(row, d === null);
    setHidden(versionsSec, !d);
    setHidden(workSec, !d);
    stats.update(d ? detailFigures(d.skill) : null);
    renderText();
    if (!d) return;
    setText(from, d.skill.own ? 'This project’s own' : 'Comes with Andaime');
    versionList.update(d.versions);
    setText(
      versionsNote,
      d.versions.length > 1
        ? 'Each version had other tasks, so the shares do not prove that one is better. Only the text of today’s version is kept.'
        : 'There has been one version so far.',
    );
    workList.update(d.recent);
    setHidden(workEl, d.recent.length === 0);
    setHidden(workEmpty, d.recent.length > 0);
  }
  render();

  return {
    heading: header.heading,
    parts: [back, header.el, missing, stats.el, row],
    update(detail) {
      shown = detail;
      render();
    },
  };
}
