// The project switcher: what it lists, the keyboard in it, and the projects made and archived from it.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { statusLabel } from './project-switcher.ts';
import { adminMe, projectSummary } from './test/api.ts';
import { polyfillDialog } from './test/dialog.ts';
import { DANA, boot, endPanel, json, multiApi, panel, shown, theme } from './test/multi-project.ts';
import type { Me } from './types.ts';

afterEach(endPanel);

describe('the project switcher', () => {
  it('creates a project from the switcher dialog and switches to it', async () => {
    polyfillDialog();
    const calls: string[] = [];
    const t = boot('/p/hostforge/', multiApi({}, calls));
    await vi.waitFor(() => {
      expect(t.$('.proj-v').textContent).toBe('Hostforge · run 3');
    });
    t.$('.proj').click();
    const create = Array.from(document.querySelectorAll<HTMLButtonElement>('#project-switcher button')).find((b) => b.textContent.includes('New project'));
    create?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open] h2')?.textContent).toBe('New project');
    });
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    const inputs = Array.from(dialog?.querySelectorAll<HTMLInputElement>('input[type="text"]') ?? []);
    if (inputs[0]) inputs[0].value = 'Nova Site';
    inputs[0]?.dispatchEvent(new Event('input'));
    expect(inputs[1]?.value).toBe('nova-site');
    dialog?.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.some((c) => c === 'POST /api/projects')).toBe(true);
    });
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/nova-site/');
    });
  });

  it('filters projects in the switcher, supports keyboard nav and Escape, and lists recent projects', async () => {
    const many = Array.from({ length: 7 }, (_, i) => projectSummary(`proj-${String(i)}`, `Project ${String(i)}`, { role: 'developer', status: i === 2 ? 'paused' : 'running' }));
    const me: Me = { ...DANA, memberships: many.map((p) => ({ project: p.id, role: 'developer' as const })) };
    const t = boot('/p/proj-0/', multiApi({ projects: many, me }));
    await vi.waitFor(() => {
      expect(document.querySelector('#app')?.classList.contains('is-loading')).toBe(false);
    });
    t.$('.proj').click();
    const search = t.$('.ps-search-inp') as HTMLInputElement;
    expect(search.closest('.ps-search')?.hasAttribute('hidden')).toBe(false);
    search.value = 'Project 2';
    search.dispatchEvent(new Event('input'));
    const rows = () => Array.from(document.querySelectorAll<HTMLAnchorElement>('.ps-row[href]'));
    expect(rows().some((a) => a.getAttribute('href') === '/p/proj-2/')).toBe(true);
    expect(rows().some((a) => a.getAttribute('href') === '/p/proj-5/')).toBe(false);
    expect(t.$('.ps [role="status"]').textContent).toContain('project');
    // No matches shows a clear action.
    search.value = 'zzzz';
    search.dispatchEvent(new Event('input'));
    expect(t.$('#project-switcher').textContent).toContain('No projects match');
    expect(t.$('.ps-clear').hidden).toBe(false);
    t.$('.ps-clear').click();
    expect(search.value).toBe('');
    expect(rows().length).toBeGreaterThanOrEqual(7);
    // Arrow keys move between rows, Home/End jump, Escape closes and returns focus.
    rows()[0]?.focus();
    document.querySelector('.ps')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    expect(document.activeElement).toBe(rows()[1]);
    document.querySelector('.ps')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
    expect(document.activeElement).toBe(rows().at(-1));
    document.querySelector('.ps')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }));
    expect(document.activeElement).toBe(rows()[0]);
    document.querySelector('.ps')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(t.$('.proj').getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe(t.$('.proj'));
  });

  it('shows projects that are starting or stopping, and takes a projects push during a transition', async () => {
    const projects = [
      projectSummary('hostforge', 'Hostforge', { status: 'starting', run: 3 }),
      projectSummary('linkshort', 'Linkshort', { status: 'stopping', phase: 'Harden', run: 1, role: 'developer' }),
    ];
    const t = boot('/p/hostforge/', multiApi({ projects, me: adminMe() }));
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(statusLabel('starting')).toBe('Starting');
    expect(statusLabel('stopping')).toBe('Stopping');
    expect(t.$('.proj-status').textContent).toBe('Starting');
    expect(t.$('.proj-status .dot8').className).toBe('dot8 st-starting');
    t.$('.proj').click();
    const row = (id: string): HTMLAnchorElement | null => document.querySelector<HTMLAnchorElement>(`.ps-row[href="/p/${id}/"]`);
    expect(row('hostforge')?.textContent).toContain('Starting · starting the run');
    expect(row('linkshort')?.textContent).toContain('Stopping · stopping the run');
    expect(row('linkshort')?.querySelector('.dot8')?.className).toBe('dot8 st-stopping');
    const pushed = [
      projectSummary('hostforge', 'Hostforge', { status: 'running', phase: 'Build', run: 3 }),
      projectSummary('linkshort', 'Linkshort', { status: 'stopping', phase: 'Harden', run: 1, role: 'developer' }),
    ];
    t.socket().h.message(JSON.stringify({ type: 'projects', data: pushed }));
    await vi.waitFor(() => {
      expect(row('hostforge')?.textContent).toContain('Running · run 3 · Build');
    });
    expect(panel?.store.get().projectsError).toBeNull();
    expect(panel?.store.get().error).toBeNull();
    expect(t.$('.proj-status').textContent).toBe('Running');
  });

  it('says in the switcher what every project does, how far it got and what waits for the owner', async () => {
    const projects = [
      projectSummary('hostforge', 'Hostforge', { agents_working: 9, outcomes_proven: 1, outcomes_total: 18, outcomes_looks: 2, waits_for_owner: 2 }),
      projectSummary('linkshort', 'Linkshort', { status: 'paused', agents_working: 0, outcomes_proven: 1, outcomes_total: 1, waits_for_owner: 1 }),
      projectSummary('plain', 'Plain'),
      projectSummary('old', 'Old', { status: 'archived', archived: true, outcomes_total: 4, waits_for_owner: 3 }),
    ];
    const t = boot('/p/hostforge/', multiApi({ projects, me: adminMe() }));
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    t.$('.proj').click();
    const row = (id: string) => document.querySelector<HTMLAnchorElement>(`.ps-row[href="/p/${id}/"]`);
    expect(row('hostforge')?.textContent).toContain('9 agents at work · 1 of 18 goals reached, 2 wait for your look');
    expect(row('hostforge')?.querySelector('.ps-need')?.textContent).toBe('2 things wait for you');
    expect(row('linkshort')?.textContent).toContain('1 of 1 goal reached');
    expect(row('linkshort')?.textContent).not.toContain('at work');
    expect(row('linkshort')?.getAttribute('aria-label')).toContain('1 thing waits for you');
    expect(row('plain')?.querySelectorAll('.ps-l2')).toHaveLength(1);
    expect(row('old')?.querySelectorAll('.ps-l2')).toHaveLength(1);
    // Opening it asks for the numbers anew, and the row with the focus keeps it when they come.
    await vi.waitFor(() => {
      expect(t.watched().some((m) => m['type'] === 'request' && m['op'] === 'projects')).toBe(true);
    });
    row('linkshort')?.focus();
    // The list stays where it was scrolled to as well: focusing a row out of sight would pull it there.
    const list = t.$('.ps-body');
    list.scrollTop = 240;
    expect(list.querySelector('details')?.open).toBe(false);
    list.querySelector('details')?.setAttribute('open', '');
    const before = row('linkshort');
    const focus = vi.spyOn(HTMLElement.prototype, 'focus');
    t.$('.ps-search-inp').dispatchEvent(new Event('input'));
    expect(row('linkshort')).not.toBe(before);
    expect(document.activeElement).toBe(row('linkshort'));
    expect(focus.mock.calls).toEqual([[{ preventScroll: true }]]);
    focus.mockRestore();
    expect(list.scrollTop).toBe(240);
    expect(list.querySelector('details')?.open).toBe(true);
  });

  it('shows the empty-projects state and switcher error state with Retry', async () => {
    const emptyAdmin = adminMe();
    const empty = boot('/', multiApi({ projects: [], me: emptyAdmin }));
    await vi.waitFor(() => {
      expect(document.querySelector('.page-empty-projects h1')?.textContent).toBe('No projects yet.');
    });
    expect(document.querySelector('.page-empty-projects')?.textContent).toContain('Create a project or import a repository');
    expect(document.querySelector('.page-empty-projects')?.textContent).toContain('Import project');
    expect(empty.$('.proj-v').textContent).toBe('No projects yet');
    panel?.stop();
    theme?.dispose();

    const failing = (url: string, init?: RequestInit): Response => {
      if (url.startsWith('/api/projects')) return json(500, { error: 'project registry unavailable' });
      return multiApi({ me: emptyAdmin })(url, init);
    };
    const t = boot('/p/hostforge/', failing);
    await vi.waitFor(() => {
      expect(panel?.store.get().projectsError).toBe('project registry unavailable');
    });
    await vi.waitFor(() => {
      expect(t.$('.proj-v').textContent).toBe('Projects unavailable');
    });
    t.$('.proj').click();
    expect(t.$('#project-switcher').textContent).toContain('Could not load projects');
    expect(Array.from(t.$('#project-switcher').querySelectorAll('button')).some((b) => b.textContent === 'Retry')).toBe(true);
  });

  it('offers archive and unarchive in the switcher footer to permitted roles', async () => {
    polyfillDialog();
    const calls: string[] = [];
    const t = boot('/p/hostforge/', multiApi({ me: adminMe() }, calls));
    await vi.waitFor(() => {
      expect(t.$('.proj-v').textContent).toBe('Hostforge · run 3');
    });
    t.$('.proj').click();
    const archive = Array.from(document.querySelectorAll<HTMLButtonElement>('#project-switcher button')).find((b) => b.textContent.includes('Archive project'));
    expect(archive).toBeDefined();
    expect(archive?.hidden).toBe(false);
    archive?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open] h2')?.textContent).toBe('Archive Hostforge?');
    });
    document.querySelector('dialog[open] form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.some((c) => c.startsWith('POST /api/projects/hostforge/archive'))).toBe(true);
    });
    panel?.stop();
    theme?.dispose();

    const archived = [projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'owner' })];
    const u = boot('/p/old-site/', multiApi({ projects: archived, me: adminMe() }, calls));
    await vi.waitFor(() => {
      expect(u.$('.archive-banner')).not.toBeNull();
    });
    u.$('.proj').click();
    const unarchive = Array.from(document.querySelectorAll<HTMLButtonElement>('#project-switcher button')).find((b) => b.textContent.includes('Unarchive project'));
    expect(unarchive).toBeDefined();
    expect(unarchive?.hidden).toBe(false);
    unarchive?.click();
    await vi.waitFor(() => {
      expect(calls.some((c) => c.startsWith('POST /api/projects/old-site/unarchive'))).toBe(true);
    });
  });
});
