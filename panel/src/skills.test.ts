import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Page } from './page.ts';
import { AGAIN_MS, createSkills } from './skills.ts';
import { SKILLS, skillDetail } from './test/demo-pages.ts';
import { $, $$, appState, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { SkillDetail, SkillsPage } from './types.ts';

const pages: Page[] = [];
afterEach(() => {
  for (const p of pages.splice(0)) p.destroy();
  vi.useRealTimers();
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx = testContext('/skills', over);
  const page = createSkills(ctx);
  pages.push(page);
  document.body.replaceChildren(page.el);
  const list = (skills: SkillsPage = SKILLS): void => {
    page.update(appState({ skills }));
  };
  const open = (detail: SkillDetail | null, name = detail?.skill.name ?? ''): void => {
    page.update(appState({ skill: { name, detail } }));
  };
  const button = (label: string): HTMLButtonElement =>
    must($$(page.el, 'button').find((b) => b.textContent.startsWith(label) && !isHidden(b)) as HTMLButtonElement | undefined, label);
  const names = (sel: string): string[] => $$(page.el, `${sel} h3`).map((e) => e.textContent);
  const card = (name: string): HTMLElement => must($$(page.el, '.sk-card').find((c) => c.querySelector('h3')?.textContent === name), name);
  return { ctx, page, list, open, button, names, card };
}

const USED = '.sk-grid:not(.sk-quiet)';

describe('Skills page', () => {
  it('asks for the skills when it opens and now and then, but not in a hidden tab', () => {
    vi.useFakeTimers();
    const t = setup();
    expect(t.ctx.loadSkills.mock.calls).toEqual([[null]]);
    expect(t.page.el.getAttribute('aria-busy')).toBe('true');
    vi.advanceTimersByTime(AGAIN_MS);
    expect(t.ctx.loadSkills).toHaveBeenCalledTimes(2);
    const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
    vi.advanceTimersByTime(AGAIN_MS);
    hidden.mockRestore();
    t.page.destroy();
    vi.advanceTimersByTime(AGAIN_MS * 3);
    expect(t.ctx.loadSkills).toHaveBeenCalledTimes(2);
  });

  it('shows the used ones first with how their work went, and the others quietly', () => {
    const t = setup();
    t.list();
    expect(t.page.el.hasAttribute('aria-busy')).toBe(false);
    expect(t.names(USED).slice(0, 3)).toEqual(['Backend', 'Databases', 'Frontend']);
    expect(t.names('.sk-quiet')).toContain('Visual design');
    expect(visibleText(t.card('Backend'))).toBe(
      'Backend Services, APIs, jobs and what a program does. Comes with program work · from Andaime 148 tasks 45% sent back at least once of 104 finished tasks',
    );
    expect($(t.card('Backend'), '.bar > span').style.width).toBe('45%');
    expect(visibleText(t.card('Security'))).toMatch(/22 tasks · each time opened by the agent itself Too few to tell yet · 15 finished$/);
    expect(isHidden($(t.card('Security'), '.bar'))).toBe(true);
    expect(visibleText(t.card('Invoices'))).toMatch(/^Invoices This project /);
    expect(visibleText(t.card('Money'))).not.toMatch(/task/);
    expect($(t.card('Visual design'), 'a').getAttribute('href')).toBe('/skills?skill=visual-design');
    expect(visibleText($(t.page.el, '.stats'))).toContain('In use 13 of 29');
  });

  it('filters and searches, and keeps both in the address', () => {
    const t = setup();
    t.list();
    t.button('Never used').click();
    expect(t.ctx.setParam).toHaveBeenCalledWith('show', 'unused');
    expect(isHidden($(t.page.el, USED))).toBe(true);
    expect(t.button('Never used').getAttribute('aria-pressed')).toBe('true');
    const input = $(t.page.el, 'input') as HTMLInputElement;
    input.value = 'backend';
    input.dispatchEvent(new Event('input'));
    expect(t.ctx.setParam).toHaveBeenCalledWith('q', 'backend');
    expect(visibleText($(t.page.el, '.empty'))).toBe('No skill fits “backend”.');
    expect($(t.page.el, '[role=status]').textContent).toBe('No skill fits.');
    t.button('All').click();
    expect(t.names(USED)).toEqual(['Backend']);
    expect(t.ctx.setParam).toHaveBeenCalledWith('show', null);
    expect($(t.page.el, '[role=status]').textContent).toBe('1 skill shown.');

    const again = setup({ search: '?show=used&q=rounded' });
    again.list();
    expect([again.names(USED), again.names('.sk-quiet')]).toEqual([['Invoices'], []]);
    expect(($(again.page.el, 'input') as HTMLInputElement).value).toBe('rounded');
  });

  it('says over how many projects it counted, and what there is without any', () => {
    const t = setup();
    t.list({ ...SKILLS, projects: 3 });
    expect(visibleText($(t.page.el, '.sk-sec .ph'))).toBe('In use Counted over 3 projects');
    t.list({ ...SKILLS, skills: [] });
    expect(visibleText($(t.page.el, '.empty'))).toBe('There are no skills.');
  });

  it('says what failed, keeps what it has, and asks again', () => {
    const t = setup();
    t.page.update(appState({ skillsError: 'database is locked' }));
    expect(visibleText($(t.page.el, '.alert'))).toBe('Could not load the skills. database is locked Retry');
    t.button('Retry').click();
    expect(t.ctx.loadSkills).toHaveBeenCalledTimes(2);
    t.list();
    expect(isHidden($(t.page.el, '.alert'))).toBe(true);
    t.page.update(appState({ skills: SKILLS, skillsError: 'gone' }));
    expect(t.names(USED)).toHaveLength(13);
  });

  it('keeps the cards when it counts again', () => {
    const t = setup();
    t.list();
    const link = $(t.card('Backend'), 'a');
    link.focus();
    t.list({ ...SKILLS, skills: SKILLS.skills.map((s) => (s.name === 'backend' ? { ...s, went: { ...s.went, tasks: 500 } } : s)) });
    expect(document.activeElement).toBe(link);
    expect(visibleText(t.card('Backend'))).toContain('500 tasks');
  });
});

describe('a skill opened', () => {
  const databases = skillDetail('databases');
  const opened = (search = '?skill=databases', over: Parameters<typeof testContext>[1] = {}) => {
    const t = setup({ search, demo: true, ...over });
    return t;
  };

  it('shows its name at once, then its text, versions and last tasks', () => {
    const t = opened();
    expect(t.ctx.loadSkills.mock.calls).toEqual([['databases']]);
    expect(t.page.heading.textContent).toBe('Databases');
    expect(t.page.el.getAttribute('aria-busy')).toBe('true');
    t.open(databases);
    expect(visibleText($(t.page.el, '.lead'))).toBe(databases.skill.about);
    expect($$(t.page.el, '.stats .card').map(visibleText)).toEqual([
      'How agents get it Comes with matching files *.sql, **/migrations/**, db/**',
      'Tasks that had it 76 9 times opened by the agent itself',
      'Sent back at least once 41% of 66 finished tasks. Not a grade for the skill.',
    ]);
    expect($$(t.page.el, '.md h3').map((e) => e.textContent)).toEqual(['Before you write', 'Changing a table', 'Asking', 'Done means', 'More']);
    expect($$(t.page.el, '.sk-vers li').map(visibleText)).toEqual([
      `Now 38 tasks ${databases.skill.version} 32% sent back at least once of 31 finished tasks`,
      `Until 17 Dec 33 tasks ${databases.versions[1]?.version} 47% sent back at least once of 30 finished tasks`,
      `Until 15 Dec 5 tasks ${databases.versions[2]?.version} Too few to tell yet · 5 finished`,
    ]);
    expect(visibleText($(t.page.el, '.sk-side .panel .note:last-child'))).toMatch(/do not prove that one is better/);
    expect(visibleText(must($$(t.page.el, '.sk-work li')[1]))).toBe('T-150 Billing contract v3 Done 13:05 · opened it itself · sent back before');
    expect($(t.page.el, '.sk-work a').getAttribute('href')).toBe('/tasks?demo&task=T-212');
    expect($(t.page.el, '.sk-back a').getAttribute('href')).toBe('/skills?demo');
  });

  it('opens a part in place, from the row above the text and from the text', () => {
    const t = opened();
    t.open(databases);
    t.button('Migrations').click();
    expect(t.ctx.setParam).toHaveBeenCalledWith('part', 'migrations');
    expect([$(t.page.el, '#sk-text-h').textContent, t.button('Migrations').getAttribute('aria-pressed')]).toEqual(['Migrations in steps', 'true']);
    t.button('The skill').click();
    expect(t.ctx.setParam).toHaveBeenCalledWith('part', null);
    const link = must($$(t.page.el, '.md a').find((a) => a.textContent === 'Locks'));
    expect(link.getAttribute('href')).toBe('/skills?demo&skill=databases&part=locks');
    link.click();
    expect($(t.page.el, '#sk-text-h').textContent).toBe('Locks');
    expect(document.activeElement).toBe($(t.page.el, '#sk-text-h'));
    // The text of a part may name another one.
    expect($$(t.page.el, '.md table tbody tr')).toHaveLength(5);

    const straight = opened('?skill=databases&part=locks');
    straight.open(databases);
    expect($(straight.page.el, '#sk-text-h').textContent).toBe('Locks');
    const wrong = opened('?skill=databases&part=keys');
    wrong.open(databases);
    expect($(wrong.page.el, '#sk-text-h').textContent).toBe('What it says');
  });

  it('draws its text anew only when it changed', () => {
    const t = opened();
    t.open(databases);
    const first = $(t.page.el, '.md').firstChild;
    t.open(structuredClone(databases));
    expect($(t.page.el, '.md').firstChild).toBe(first);
    t.open({ ...databases, skill: { ...databases.skill, version: 'ffffffff' }, text: '# Databases\n\nNew.' });
    expect($(t.page.el, '.md').textContent).toBe('New.');
  });

  it('calls a version "Now" only until there is a newer one', () => {
    const t = opened();
    t.open(databases);
    const [now, ...before] = databases.versions;
    if (!now) throw new Error('the sample has no version');
    const newer = { version: 'ffffffff', went: { ...now.went, tasks: 0, opened: 0, landed: 0, sent_back: 0, last_at: null } };
    t.open({ ...databases, skill: { ...databases.skill, version: 'ffffffff' }, versions: [newer, now, ...before] });
    const labels = Array.from(t.page.el.querySelectorAll('.sk-ver strong'), (l) => l.textContent);
    expect(labels[0]).toBe('Now');
    expect(labels[1]).toMatch(/^Until /);
    expect(labels.filter((l) => l === 'Now')).toHaveLength(1);
  });

  it('is calm about one that nobody used', () => {
    const t = opened('?skill=money');
    t.open(skillDetail('money'));
    expect(visibleText($(t.page.el, '.sk-vers'))).toContain('Now no task yet');
    expect(visibleText($(t.page.el, '.sk-side'))).toContain('There has been one version so far. Last tasks with it No task has had this skill yet.');
  });

  it('leads to a task of another project on that project’s page, and names the project', () => {
    const t = opened('?skill=databases', { demo: false, project: 'shop' });
    t.open({ ...databases, recent: databases.recent.map((w, i) => (i === 0 ? { ...w, project: 'shop' } : w)) });
    const [own, other] = $$(t.page.el, '.sk-work li');
    expect([own, other].map((l) => l?.querySelector('a')?.getAttribute('href'))).toEqual(['/p/shop/tasks?task=T-212', '/p/hostforge/tasks?task=T-150']);
    expect([visibleText(own), visibleText(other)].map((x) => x.includes('· hostforge'))).toEqual([false, true]);
  });

  it('says when there is none of that name, and leaves another’s answer alone', () => {
    const t = opened('?skill=cooking');
    t.open(databases);
    expect(t.page.el.getAttribute('aria-busy')).toBe('true');
    t.open(null, 'cooking');
    expect(t.page.heading.textContent).toBe('Cooking');
    expect(visibleText($(t.page.el, '.empty'))).toMatch(/^There is no skill of this name\./);
    expect(isHidden($(t.page.el, '.sk-text'))).toBe(true);
    expect(t.page.el.hasAttribute('aria-busy')).toBe(false);
  });
});
