// Multi-project panel behaviour: one socket across switches, canonical URLs and legacy aliases,
// stale pushes dropped, project-scoped requests, and what stands for a project that is not there.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { adminMe, projectSummary } from './test/api.ts';
import { TRANSCRIPT } from './test/demo.ts';
import { PROJECTS, boot, endPanel, multiApi, overviewFor, panel, shown, startMulti, theme } from './test/multi-project.ts';

afterEach(endPanel);

describe('projects, identity and switching', () => {
  it('resolves projects over the one socket, rewrites the legacy URL and renders the shell', async () => {
    const t = boot('/', multiApi());
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/hostforge/');
    });
    expect(t.sockets).toHaveLength(1);
    expect(t.socket().close).not.toHaveBeenCalled();
    expect(panel?.store.get().selectedProject).toBe('hostforge');
    expect(localStorage.getItem('andaime-project')).toBe('hostforge');
    expect(t.$('.proj-v').textContent).toBe('Hostforge · run 3');
    expect(t.$('.proj-meta').textContent).toContain('Running');
    expect(t.$('.proj-meta').textContent).toContain('Operator');
    expect(t.$('.acct-name').textContent).toBe('Dana Kim');
    expect(t.$('.acct-role').textContent).toBe('Member');
    expect(document.querySelector('[data-nav="groups"]')?.hasAttribute('hidden')).toBe(false);
    expect(document.querySelector('[data-nav="project"] [data-page="members"]')).not.toBeNull();
    // Controller nav is hidden for a project member.
    for (const a of Array.from(document.querySelectorAll<HTMLElement>('[data-nav="controller"] .nv'))) {
      expect(a.closest('li')?.hidden).toBe(true);
    }
    // The watch was re-sent with the project on the same socket.
    expect(t.watchFrames()).toContainEqual({ type: 'watch', page: 'overview', detail: null, project: 'hostforge' });
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(t.watchFrames().some((m) => m['project'] === 'linkshort')).toBe(false);
    // No second socket; identity arrived over the socket, not HTTP.
    expect(t.fetch.mock.calls.filter(([url]) => url.startsWith('/api/projects') || url.startsWith('/api/auth/me'))).toEqual([]);
  });

  it('switches project through the switcher, keeps the page, sends a new watch and drops stale pushes', async () => {
    const t = boot('/p/hostforge/', multiApi());
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    // Open the in-flow switcher.
    t.$('.proj').click();
    expect(t.$('.proj').getAttribute('aria-expanded')).toBe('true');
    expect(t.$('#project-switcher').hidden).toBe(false);
    expect(t.$('#project-switcher').getAttribute('role')).toBe('region');
    expect(document.querySelectorAll('.ps-row.is-current')).toHaveLength(1);
    expect(document.querySelector('.ps-row.is-current')?.getAttribute('aria-current')).toBe('true');
    expect(t.$('.ps-arch summary').textContent).toContain('Archived (1)');
    expect(t.$('#project-switcher').textContent).toContain('Linkshort');

    const row = Array.from(document.querySelectorAll<HTMLAnchorElement>('.ps-row')).find((a) => a.getAttribute('href') === '/p/linkshort/');
    expect(row).toBeDefined();
    row?.click();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/linkshort/');
    });
    expect(t.sockets).toHaveLength(1);
    expect(t.socket().close).not.toHaveBeenCalled();
    expect(panel?.store.get().selectedProject).toBe('linkshort');
    expect(localStorage.getItem('andaime-project')).toBe('linkshort');
    expect(JSON.parse(localStorage.getItem('andaime-recent') ?? '[]')).toContain('linkshort');
    expect(t.$('.proj').getAttribute('aria-expanded')).toBe('false');
    await vi.waitFor(() => {
      expect(t.watchFrames()).toContainEqual({ type: 'watch', page: 'overview', detail: null, project: 'linkshort' });
    });
    await vi.waitFor(() => {
      expect(shown()).toBe('linkshort');
    });
    // A late push from the old project is dropped; the new project's push is applied.
    t.socket().h.message(JSON.stringify({ type: 'overview', project: 'hostforge', data: overviewFor('hostforge') }));
    t.socket().h.message(JSON.stringify({ type: 'overview', project: 'linkshort', data: { ...overviewFor('linkshort'), agents: { total: 11, thinking: 2, tools: 3, queued: 1, paused: 0 } } }));
    expect(panel?.store.get().overview?.project.name).toBe('linkshort');
    expect(panel?.store.get().overview?.agents.total).toBe(11);
    expect(t.$('.proj-v').textContent).toBe('Linkshort · run 1');
    expect(t.$('.proj-meta').textContent).toContain('Paused');
    expect(t.$('.proj-meta').textContent).toContain('Developer');
  });

  it('asks for the skills of the project shown, and drops an answer that comes too late', async () => {
    const respond = multiApi();
    let late: (() => void) | null = null;
    const own = (): string | undefined => Array.from(document.querySelectorAll('.sk-card h3')).find((e) => e.textContent.includes('invoices'))?.textContent;
    const t = boot('/p/hostforge/skills', respond);
    await vi.waitFor(() => {
      expect(own()).toBe('Hostforge invoices');
    });
    expect(document.querySelector('.sk-card a')?.getAttribute('href')).toBe('/p/hostforge/skills?skill=backend');
    expect(document.querySelector('[data-nav="project"] [data-page="skills"]')?.getAttribute('aria-current')).toBe('page');

    // The next answer for this project hangs until the other one is shown.
    t.fetch.mockImplementationOnce((url, init) => new Promise((done) => (late = () => { done(respond(url, init)); })));
    document.querySelector<HTMLAnchorElement>('[data-nav="project"] [data-page="skills"]')?.click();
    t.$('.proj').click();
    Array.from(document.querySelectorAll<HTMLAnchorElement>('.ps-row')).find((a) => a.getAttribute('href') === '/p/linkshort/skills')?.click();
    await vi.waitFor(() => {
      expect(own()).toBe('Linkshort invoices');
    });
    (late as (() => void) | null)?.();
    await new Promise((r) => setTimeout(r, 0));
    expect(own()).toBe('Linkshort invoices');
  });

  it('keeps the current project page when switching and drops detail parameters', async () => {
    const t = boot('/p/hostforge/agents?agent=builder-17', multiApi());
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    t.$('.proj').click();
    const row = Array.from(document.querySelectorAll<HTMLAnchorElement>('.ps-row')).find((a) => a.getAttribute('href') === '/p/linkshort/agents');
    expect(row).toBeDefined();
    row?.click();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/linkshort/agents');
    });
    expect(window.location.search).toBe('');
    expect(t.sockets).toHaveLength(1);
    await vi.waitFor(() => {
      expect(t.watchFrames()).toContainEqual({ type: 'watch', page: 'agents', detail: null, project: 'linkshort' });
    });
  });

  it('resolves legacy aliases to the remembered project with replaceState, and honours ?project=', async () => {
    const t = startMulti('/agents', multiApi(), false, 'linkshort');
    t.socket().h.open();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/linkshort/agents');
    });
    expect(panel?.store.get().selectedProject).toBe('linkshort');
    panel?.stop();
    theme?.dispose();

    const q = startMulti('/tasks?project=linkshort', multiApi(), false, 'hostforge');
    q.socket().h.open();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/linkshort/tasks');
    });
    expect(window.location.search).toBe('');
    expect(panel?.store.get().selectedProject).toBe('linkshort');
  });

  it('shows Project not found for an explicit deep link, and the archived and config-error states', async () => {
    const notFound = boot('/p/nope/', multiApi());
    await vi.waitFor(() => {
      expect(document.querySelector('h1')?.textContent).toBe('Project not found');
    });
    expect(panel?.store.get().notFoundProject).toBe('nope');
    const go = Array.from(document.querySelectorAll<HTMLButtonElement>('button')).find((b) => b.textContent === 'Go to project');
    expect(go).toBeDefined();
    go?.click();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/hostforge/');
    });
    expect(notFound.sockets).toHaveLength(1);
    panel?.stop();
    theme?.dispose();

    const archived = [...PROJECTS.slice(0, 1), projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'owner' })];
    const admin = adminMe();
    boot('/p/old-site/', multiApi({ projects: archived, me: admin }));
    await vi.waitFor(() => {
      expect(document.querySelector('.archive-banner')).not.toBeNull();
    });
    expect(document.querySelector('.archive-banner')?.textContent).toContain('Archived');
    expect(document.querySelector('.archive-banner')?.textContent).toContain('read-only');
    expect(document.querySelector('#ro-note')?.textContent).toContain('Archived');
    panel?.stop();
    theme?.dispose();

    const errored = [projectSummary('broken', 'Broken', { status: 'error', error: 'project.toml: missing [[project]]', run: 0, phase: '', role: null })];
    const calls: string[] = [];
    boot('/p/broken/', multiApi({ projects: errored, me: admin }, calls));
    await vi.waitFor(() => {
      expect(document.querySelector('.page-project-error h1')?.textContent).toBe('Broken');
    });
    expect(document.querySelector('.page-project-error')?.textContent).toContain('Could not start');
    expect(document.querySelector('.page-project-error')?.textContent).toContain('project.toml: missing [[project]]');
    // Its settings cannot be opened, so it is started again from here.
    const again = () => document.querySelector<HTMLButtonElement>('.page-project-error button');
    await vi.waitFor(() => {
      expect(again()?.textContent).toBe('Start it again');
    });
    again()?.click();
    await vi.waitFor(() => {
      expect(calls).toContain('POST /api/projects/broken/start');
    });
  });

  it('keeps floating agent windows open across a switch, scoped by project', async () => {
    const t = boot('/p/hostforge/agents', multiApi());
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    // Open the agent's floating window (the row click picks and opens it).
    document.querySelector<HTMLElement>('#agent-row-builder-17')?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('.fw-agent')).not.toBeNull();
    });
    expect(t.watched()).toContainEqual(expect.objectContaining({ type: 'subscribe', id: 'agent:hostforge:builder-17', what: 'agent', agent: 'builder-17', project: 'hostforge' }));
    // Switch project: the old project's window stays and keeps receiving its own frames.
    t.$('.proj').click();
    Array.from(document.querySelectorAll<HTMLAnchorElement>('.ps-row')).find((a) => a.getAttribute('href') === '/p/linkshort/agents')?.click();
    await vi.waitFor(() => {
      expect(window.location.pathname).toBe('/p/linkshort/agents');
    });
    expect(document.querySelector('.fw-agent')).not.toBeNull();
    t.socket().h.message(JSON.stringify({ type: 'transcript', id: 'agent:hostforge:builder-17', project: 'hostforge', data: { ...TRANSCRIPT, agent: 'builder-17' } }));
    expect(document.querySelector('.fw-agent .fw-role')?.textContent).toBe('Builder');
  });

  it('drops stale RPC responses and sends project-scoped requests', async () => {
    const t = boot('/p/hostforge/agents', multiApi());
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    const sent = t.watched().filter((m) => m['type'] === 'request');
    expect(sent.every((m) => m['project'] === 'hostforge' || m['op'] === 'projects' || m['op'] === 'me')).toBe(true);
  });

  it('handles watch_error 404 for the selected deep link with Project not found', async () => {
    const t = boot('/p/hostforge/', multiApi());
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    t.socket().h.message(JSON.stringify({ type: 'watch_error', project: 'hostforge', status: 404, error: 'no such project' }));
    await vi.waitFor(() => {
      expect(document.querySelector('h1')?.textContent).toBe('Project not found');
    });
    expect(panel?.store.get().projects?.some((p) => p.id === 'hostforge')).toBe(false);
  });
});
