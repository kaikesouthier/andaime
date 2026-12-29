// What each role may do with a project, and what is done with it on its settings page.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { adminMe, projectSummary, userRow } from './test/api.ts';
import { SETTINGS } from './test/demo-pages.ts';
import { polyfillDialog } from './test/dialog.ts';
import { PROJECTS, bodyOf, boot, endPanel, json, multiApi, panel, shown, theme } from './test/multi-project.ts';
import type { AuditRow, Me, ProjectSummary } from './types.ts';

afterEach(endPanel);

describe('roles and project settings', () => {
  it('hides Members/Project settings and disables workflow actions for a Viewer with reasons', async () => {
    const viewer = userRow({ id: 'u-v', username: 'vera', display_name: 'Vera Viewer' });
    const me: Me = { user: viewer, global_role: 'member', memberships: [{ project: 'hostforge', role: 'viewer' }], auth_level: 'password', via: 'cookie' };
    const projects = [projectSummary('hostforge', 'Hostforge', { role: 'viewer' })];
    boot('/p/hostforge/', multiApi({ projects, me }));
    await vi.waitFor(() => {
      expect(document.querySelector('#ro-note')?.textContent).toContain('Viewer');
    });
    expect(document.querySelector('#ro-note')?.textContent).toContain('Actions are off');
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    const pause = Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent.includes('Pause run'));
    expect(pause?.getAttribute('aria-disabled')).toBe('true');
    expect(pause?.getAttribute('title')).toContain('Operator');
    expect(pause?.getAttribute('aria-describedby')).toBe('ro-note');
    pause?.click();
    expect(document.querySelector('.toasts')?.textContent).toContain('Operator');
    const nav = Array.from(document.querySelectorAll<HTMLElement>('[data-nav="project"] .nv'));
    expect(nav.find((a) => a.dataset['page'] === 'members')?.closest('li')?.hidden).toBe(true);
    expect(nav.find((a) => a.dataset['page'] === 'project-settings')?.closest('li')?.hidden).toBe(true);
  });

  it('renders Project settings with run data, archive confirmation and activity', async () => {
    polyfillDialog();
    const calls: string[] = [];
    const audit: readonly AuditRow[] = [
      {
        id: 1,
        at: 1_700_000_000_000,
        actor_user_id: 'u-dana',
        actor_kind: 'user',
        actor_name: 'Dana Kim',
        actor_role: 'operator',
        actor_via: 'cookie',
        project_id: 'hostforge',
        action: 'project.member.set',
        target: 'u-sam',
        outcome: 'ok',
        detail: 'role=developer',
        request_id: '',
        peer_ip: '',
      },
    ];
    boot('/p/hostforge/settings', multiApi({ me: adminMe(), audit }, calls));
    await vi.waitFor(() => {
      expect(document.querySelector('.page-project-settings h1')?.textContent).toBe('Project settings');
    });
    await vi.waitFor(() => {
      expect(document.querySelector('.proj-run')?.textContent).toContain(SETTINGS.run.goal.slice(0, 20));
    });
    expect(document.querySelector('.proj-run')?.textContent).toContain(SETTINGS.run.checks[0]?.command ?? '');
    expect(Array.from(document.querySelectorAll('.proj-run .btn'), (b) => b.textContent)).toEqual(['Team and internet', 'Edit brief']);
    expect(document.querySelector('.proj-status .dot8')?.className).toBe('dot8 st-running');
    await vi.waitFor(() => {
      expect(document.querySelector('#activity .act-list')?.textContent).toContain('project.member.set');
    });
    const archive = Array.from(document.querySelectorAll<HTMLButtonElement>('.proj-life .btn')).find((b) => b.textContent === 'Archive project');
    archive?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open] h2')?.textContent).toBe('Archive Hostforge?');
    });
    document.querySelector('dialog[open] form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.some((c) => c.startsWith('POST /api/projects/hostforge/archive'))).toBe(true);
    });
  });

  it('disables workflow actions with reasons for a Viewer on Agents and Tasks, and for a Developer on run controls', async () => {
    const viewer = userRow({ id: 'u-v', username: 'vera', display_name: 'Vera Viewer' });
    const viewerMe: Me = { user: viewer, global_role: 'member', memberships: [{ project: 'hostforge', role: 'viewer' }], auth_level: 'password', via: 'cookie' };
    const viewerData = { projects: [projectSummary('hostforge', 'Hostforge', { role: 'viewer' })], me: viewerMe };
    boot('/p/hostforge/agents?agent=builder-17', multiApi(viewerData));
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    const newAgent = Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent === 'New agent');
    expect(newAgent?.getAttribute('aria-disabled')).toBe('true');
    expect(newAgent?.getAttribute('title')).toContain('Operator');
    expect(newAgent?.getAttribute('aria-describedby')).toBe('ro-note');
    const pause = Array.from(document.querySelectorAll<HTMLButtonElement>('.adetail .ad-actions .btn')).find((b) => b.textContent === 'Resume');
    const message = Array.from(document.querySelectorAll<HTMLButtonElement>('.adetail .ad-actions .btn')).find((b) => b.textContent === 'Message');
    expect(pause?.getAttribute('aria-disabled')).toBe('true');
    expect(pause?.getAttribute('aria-describedby')).toBe('ro-note');
    expect(pause?.getAttribute('title')).toContain('Operator');
    expect(message?.getAttribute('aria-disabled')).toBe('true');
    expect(message?.getAttribute('title')).toContain('Developer');
    panel?.stop();
    theme?.dispose();

    boot('/p/hostforge/tasks?task=T-188', multiApi(viewerData));
    await vi.waitFor(() => {
      expect(document.querySelector('.tdetail h2')?.textContent).toBe('Checkout page');
    });
    const addTask = Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent === 'Add task');
    expect(addTask?.getAttribute('aria-disabled')).toBe('true');
    expect(addTask?.getAttribute('title')).toContain('Developer');
    const split = Array.from(document.querySelectorAll<HTMLButtonElement>('.tdetail .ad-actions .btn')).find((b) => b.textContent === 'Split');
    expect(split?.getAttribute('aria-disabled')).toBe('true');
    expect(split?.getAttribute('aria-describedby')).toBe('ro-note');
    panel?.stop();
    theme?.dispose();

    // Developer can message and add tasks, but cannot pause an agent or control the run.
    const dev = userRow({ id: 'u-d', username: 'dev', display_name: 'Dev Eloper' });
    const devMe: Me = { user: dev, global_role: 'member', memberships: [{ project: 'hostforge', role: 'developer' }], auth_level: 'password', via: 'cookie' };
    boot('/p/hostforge/agents?agent=builder-17', multiApi({ projects: [projectSummary('hostforge', 'Hostforge', { role: 'developer' })], me: devMe }));
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    const devPause = Array.from(document.querySelectorAll<HTMLButtonElement>('.adetail .ad-actions .btn')).find((b) => b.textContent === 'Resume');
    const devMessage = Array.from(document.querySelectorAll<HTMLButtonElement>('.adetail .ad-actions .btn')).find((b) => b.textContent === 'Message');
    expect(devPause?.getAttribute('aria-disabled')).toBe('true');
    expect(devMessage?.getAttribute('aria-disabled')).toBeNull();
  });

  it('deletes an archived project for good once its id is typed, and opens another', async () => {
    polyfillDialog();
    const old = projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'owner' });
    let list: ProjectSummary[] = [...PROJECTS.slice(0, 1), old];
    const bodies: unknown[] = [];
    let refuse = true;
    const t = boot('/p/old-site/settings', (url, init) => {
      if (url.endsWith('/api/projects/old-site/delete')) {
        bodies.push(bodyOf(init));
        if (refuse) return json(409, { error: 'andaime.toml names it' });
        list = PROJECTS.slice(0, 1);
        // The other panels hear of it before this one has its answer.
        t.socket().h.message(JSON.stringify({ type: 'projects', data: { projects: list } }));
        return json(200, { ok: true });
      }
      return multiApi({ projects: list, me: adminMe() })(url, init);
    });
    const button = (where: string, text: string): HTMLButtonElement | undefined =>
      Array.from(document.querySelectorAll<HTMLButtonElement>(`${where} button`)).find((b) => b.textContent === text);
    await vi.waitFor(() => {
      expect(button('.proj-life', 'Delete project')?.hidden).toBe(false);
    });
    expect(button('.proj-life', 'Delete project')?.getAttribute('aria-disabled')).toBeNull();
    button('.archive-banner', 'Delete')?.click();
    expect(t.$('dialog[open] h2').textContent).toBe('Delete Old site?');
    expect(t.$('dialog[open]').textContent).toContain('cannot be undone');
    t.$('dialog[open] .btn:not(.btn-bad)').click();
    expect(bodies).toEqual([]);

    button('.proj-life', 'Delete project')?.click();
    const typed = t.$('dialog[open] input') as HTMLInputElement;
    expect(document.querySelector(`label[for="${typed.id}"]`)?.textContent).toBe('Type old-site to confirm');
    const submit = (): void => {
      t.$('dialog[open] form').dispatchEvent(new Event('submit', { cancelable: true }));
    };
    for (const [value, valid] of [['', false], ['Old site', false], ['old-site', true]] as const) {
      typed.value = value;
      expect(typed.validity.valid, value).toBe(valid);
    }
    submit();
    await vi.waitFor(() => {
      expect(t.$('dialog[open] .dlg-err').textContent).toContain('andaime.toml names it');
    });
    refuse = false;
    submit();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/hostforge/');
    });
    expect(bodies).toEqual([{ confirm: 'old-site' }, { confirm: 'old-site' }]);
    expect(document.querySelector('dialog[open]')).toBeNull();
    expect(panel?.store.get().projects?.map((p) => p.id)).toEqual(['hostforge']);
    expect(document.body.textContent).toContain('Old site is deleted.');
    expect(document.body.textContent).not.toContain('Project not found');
    expect(document.body.textContent).not.toContain('No longer');
  });

  it('offers no delete for a project at work, nor to an Operator', async () => {
    const t = boot('/p/hostforge/settings', multiApi({ me: adminMe() }));
    await vi.waitFor(() => {
      expect(t.$('.proj-life').textContent).toContain('Lifecycle changes');
    });
    const remove = (): HTMLButtonElement | undefined => Array.from(document.querySelectorAll<HTMLButtonElement>('.proj-life .btn')).find((b) => b.textContent === 'Delete project');
    expect(remove()?.hidden).toBe(true);
    panel?.stop();
    theme?.dispose();

    const old = projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'operator' });
    const op: Me = { user: userRow({ id: 'u-op', username: 'op' }), global_role: 'member', memberships: [{ project: 'old-site', role: 'operator' }], auth_level: 'password', via: 'cookie' };
    const u = boot('/p/old-site/', multiApi({ projects: [old], me: op }));
    await vi.waitFor(() => {
      expect(u.$('.archive-banner').textContent).toContain('Archived');
    });
    expect(Array.from(document.querySelectorAll<HTMLButtonElement>('.archive-banner button'), (b) => b.hidden)).toEqual([true, true]);
  });
});
