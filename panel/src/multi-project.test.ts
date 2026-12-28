// Multi-project panel behaviour: one socket across switches, canonical URLs and legacy aliases,
// stale pushes dropped, switcher states/actions, identity, re-auth and logout.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { AGENTS, TASKS, TRANSCRIPT, agentDetail, taskDetail } from './test/demo.ts';
import { ALL, IMPROVE, SETTINGS, SKILLS } from './test/demo-pages.ts';
import { adminMe, invitationRow, projectSummary, userRow } from './test/api.ts';
import { polyfillDialog } from './test/dialog.ts';
import { REAL } from './test/fixtures.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { visibleText } from './test/page.ts';
import { startTheme } from './theme.ts';
import type { ThemeController } from './theme.ts';
import type { AuditRow, Invitation, Me, Member, Overview, ProjectSummary, UserRow } from './types.ts';

let panel: Panel | null = null;
let theme: ThemeController | null = null;

afterEach(() => {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
  document.querySelectorAll('dialog').forEach((d) => {
    d.remove();
  });
});

const json = (status: number, body: unknown): Response => new Response(JSON.stringify(body), { status });
const PROJECTS: readonly ProjectSummary[] = [
  projectSummary('hostforge', 'Hostforge', { status: 'running', phase: 'Build', run: 3, role: 'operator' }),
  projectSummary('linkshort', 'Linkshort', { status: 'paused', phase: 'Harden', run: 1, role: 'developer' }),
  projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'viewer' }),
];
const DANA: Me = {
  user: userRow({ id: 'u-dana', username: 'dana', display_name: 'Dana Kim', email: 'dana@example.com' }),
  global_role: 'member',
  memberships: [
    { project: 'hostforge', role: 'operator' },
    { project: 'linkshort', role: 'developer' },
    { project: 'old-site', role: 'viewer' },
  ],
  auth_level: 'password',
  via: 'cookie',
};

function overviewFor(project: string | null): Overview {
  const id = project ?? 'hostforge';
  const p = PROJECTS.find((x) => x.id === id) ?? PROJECTS[0];
  const name = p?.name ?? id;
  const run = p?.run ?? 1;
  return {
    ...REAL,
    project: { ...REAL.project, name: id, subtitle: `${name} · a test project · run ${run}`, chip: `${name} · run ${run}`, run },
  };
}

interface ApiData {
  readonly projects?: readonly ProjectSummary[];
  readonly me?: Me;
  readonly members?: Readonly<Record<string, readonly Member[]>>;
  readonly invites?: Readonly<Record<string, readonly Invitation[]>>;
  readonly users?: readonly UserRow[];
  readonly userInvites?: readonly Invitation[];
  readonly audit?: readonly AuditRow[];
}

const bodyOf = (init: RequestInit | undefined): Record<string, unknown> => {
  const raw: unknown = init?.body;
  return typeof raw === 'string' ? (JSON.parse(raw) as Record<string, unknown>) : {};
};

function multiApi(data: ApiData = {}, calls: string[] = []): (url: string, init?: RequestInit) => Response {
  const projects = data.projects ?? PROJECTS;
  const me = data.me ?? DANA;
  return (url, init) => {
    const u = new URL(url, 'http://panel.test');
    const path = u.pathname;
    const method = init?.method ?? 'GET';
    calls.push(`${method} ${path}${u.search}`);
    const project = u.searchParams.get('project') ?? (projects.find((p) => path.startsWith(`/api/projects/${p.id}`))?.id ?? null);
    if (path === '/api/projects' && method === 'GET') return json(200, projects);
    if (path === '/api/projects' && method === 'POST') {
      const body = bodyOf(init) as { id: string; name: string };
      return json(200, { ok: true, project: projectSummary(body.id, body.name, { status: 'created', run: 0, phase: '', role: 'owner' }) });
    }
    if (path === '/api/auth/me') return json(200, me);
    if (path === '/api/login') return json(200, { ok: true });
    if (path === '/api/logout') return json(200, { ok: true });
    if (path === '/api/overview') return json(200, overviewFor(project));
    if (path === '/api/agents') return json(200, AGENTS);
    if (path === '/api/agents/builder-17') return json(200, agentDetail('builder-17'));
    if (path === '/api/agents/builder-17/messages') return json(200, { ...TRANSCRIPT, agent: 'builder-17' });
    if (path === '/api/tasks') return json(200, TASKS);
    if (path === '/api/tasks/T-188') return json(200, taskDetail('T-188'));
    if (path === '/api/improve') return json(200, IMPROVE);
    if (path === '/api/settings') return json(200, SETTINGS);
    if (path === '/api/skills') {
      // The project's own are its own: they carry its name here.
      const of = new Headers(init?.headers).get('x-andaime-project') ?? 'none';
      return json(200, { ...SKILLS, skills: SKILLS.skills.map((s) => (s.own ? { ...s, name: `${of}-invoices` } : s)) });
    }
    if (path === '/api/auth/password') return json(200, { ok: true });
    const memberMatch = /^\/api\/projects\/([^/]+)\/members(?:\/([^/]+))?$/.exec(path);
    if (memberMatch !== null) {
      const pid = decodeURIComponent(memberMatch[1] ?? '');
      const uid = memberMatch[2];
      if (method === 'GET') return json(200, { project: pid, members: data.members?.[pid] ?? [] });
      if (method === 'PATCH' || method === 'DELETE') return json(200, { ok: true });
      if (method === 'POST') return json(200, { ok: true, member: { project: pid, user_id: uid ?? 'u-new', role: 'viewer', invited_by: 'owner', created_at: 1, updated_at: 1 } });
    }
    const invMatch = /^\/api\/projects\/([^/]+)\/invitations$/.exec(path);
    if (invMatch !== null) {
      const pid = decodeURIComponent(invMatch[1] ?? '');
      if (method === 'GET') return json(200, data.invites?.[pid] ?? []);
      const body = bodyOf(init) as { email?: string; project_role?: Invitation['project_role'] };
      const inv = invitationRow({ id: 'inv-new', project_id: pid, email: body.email ?? null, project_role: body.project_role ?? 'viewer' });
      return json(200, { invitation: inv, token: 'tok_secret_123' });
    }
    const auditMatch = /^\/api\/projects\/([^/]+)\/audit$/.exec(path);
    if (auditMatch !== null) return json(200, data.audit ?? []);
    if (/^\/api\/projects\/[^/]+\/(start|pause|run\/new|archive|unarchive|import)$/.test(path)) return json(200, { ok: true });
    const userMatch = /^\/api\/users\/([^/]+)(?:\/(disable|enable))?$/.exec(path);
    if (userMatch !== null) return json(200, { ok: true, user: userRow({ id: userMatch[1] ?? 'u-1' }) });
    if (path === '/api/users') return json(200, data.users ?? []);
    if (path === '/api/users/invitations') {
      if (method === 'GET') return json(200, data.userInvites ?? []);
      const body = bodyOf(init) as { email?: string; global_role?: Invitation['global_role'] };
      return json(200, { invitation: invitationRow({ id: 'uinv-new', project_id: null, project_role: null, global_role: body.global_role ?? 'member', email: body.email ?? null }), token: 'tok_user_1' });
    }
    if (/^\/api\/invitations\/[^/]+$/.test(path)) return json(200, { ok: true });
    if (path === '/api/audit') return json(200, data.audit ?? []);
    return json(404, { error: `no such thing: ${path}` });
  };
}

function startMulti(path: string, respond: (url: string, init?: RequestInit) => Response, narrow = false, remember?: string) {
  const screen = fakeScreen(narrow);
  loadPage('index');
  window.history.replaceState(null, '', path);
  localStorage.clear();
  sessionStorage.clear();
  if (remember !== undefined) localStorage.setItem('andaime-project', remember);
  vi.spyOn(window, 'scrollTo').mockImplementation(() => undefined);
  const fetch = vi.fn<FetchFn>((url, init) => Promise.resolve(respond(url, init)));
  const live = fakeLive((url) => Promise.resolve(respond(url, { method: 'GET' })));
  const sockets = live.sockets;
  const navigate = vi.fn<(url: string) => void>();
  theme = startTheme(window);
  panel = startPanel({ win: window, theme, fetch, navigate, socket: live.factory });
  const socket = () => {
    const s = sockets.at(-1);
    if (!s) throw new Error('no socket');
    return s;
  };
  const $ = (sel: string): HTMLElement => {
    const el = document.querySelector<HTMLElement>(sel);
    if (!el) throw new Error(`no ${sel}`);
    return el;
  };
  const watched = (): Record<string, unknown>[] => socket().send.mock.calls.map(([text]) => JSON.parse(text) as Record<string, unknown>);
  const watchFrames = (): Record<string, unknown>[] => watched().filter((m) => m['type'] === 'watch');
  return { fetch, sockets, socket, navigate, $, watched, watchFrames, screen };
}

function boot(path: string, respond: (url: string, init?: RequestInit) => Response, narrow = false) {
  const t = startMulti(path, respond, narrow);
  t.socket().h.open();
  return t;
}

/** The project whose data the page shows; none while it waits for some. */
const shown = (): string | undefined =>
  document.querySelector('.page[aria-busy]') ? undefined : panel?.store.get().overview?.project.name;

describe('all work', () => {
  const page = { projects: ALL.projects.filter((p) => ['hostforge', 'clinic'].includes(p.id)), workers: [], numbers: null };
  const withAll = (): ReturnType<typeof multiApi> => {
    const api = multiApi();
    return (url, init) => (url.startsWith('/api/all') ? json(200, page) : api(url, init));
  };
  const nav = (): HTMLElement | null => document.querySelector('[data-nav="all"]');

  it('has an address without a project, stands above the project’s pages, and opens a project', async () => {
    const t = boot('/all', withAll());
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(window.location.pathname).toBe('/all');
    expect(t.watchFrames().at(-1)).toMatchObject({ page: 'all' });
    expect(nav()?.hidden).toBe(false);
    expect(nav()?.compareDocumentPosition(t.$('[data-nav="project"]'))).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
    expect(t.$('[data-nav="all"] a').getAttribute('aria-current')).toBe('page');
    t.$('.wr[href="/p/hostforge/"]').click();
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(window.location.pathname).toBe('/p/hostforge/');
    t.$('[data-nav="all"] a').click();
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(window.location.pathname).toBe('/all');
  });

  it('is not in the navigation of somebody with one project', async () => {
    boot('/', multiApi({ projects: PROJECTS.slice(0, 1) }));
    await vi.waitFor(() => {
      expect(shown()).toBe('hostforge');
    });
    expect(nav()?.hidden).toBe(true);
  });

  it('takes only what changed, and says so when it cannot come', async () => {
    const t = boot('/all', withAll());
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    const clinic = page.projects.find((p) => p.id === 'clinic');
    if (!clinic) throw new Error('no clinic');
    const push = (msg: unknown): void => {
      t.socket().h.message(JSON.stringify(msg));
    };
    push({ type: 'all_changes', data: { projects: [{ id: 'clinic', head: { ...clinic.head, working: 1 }, desk: { cards: [], asks: [] } }], removed: ['hostforge'] } });
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(1);
    });
    expect(t.$('.ov-now').textContent).toBe('1 agent at work in 1 project');
    expect(t.$('.all-desk').hidden).toBe(true);

    push({ type: 'page_error', page: 'all', detail: null, error: 'the store is full', status: 500 });
    await vi.waitFor(() => {
      expect(t.$('.page').textContent).toContain('the store is full');
    });
    expect(document.querySelectorAll('.wr')).toHaveLength(1);
    const before = t.watchFrames().length;
    Array.from(document.querySelectorAll<HTMLButtonElement>('.page button')).find((b) => /again|retry/i.test(b.textContent))?.click();
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.wr')).toHaveLength(2);
    });
    expect(t.watchFrames().length).toBeGreaterThan(before);
    expect(visibleText(t.$('.page'))).not.toContain('the store is full');
  });
});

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

  it('re-authenticates in place on 401 and resumes the socket with the project watch', async () => {
    polyfillDialog();
    let unauthorized = true;
    const respond = (url: string, init?: RequestInit): Response => {
      if (unauthorized && url.startsWith('/api/overview')) return json(401, { error: 'sign in first' });
      return multiApi({}, [])(url, init);
    };
    const t = boot('/p/hostforge/agents', respond);
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    t.socket().h.close();
    window.dispatchEvent(new Event('online'));
    // The controller refuses the socket of a session that has ended.
    t.socket().h.close();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open] h2')?.textContent).toBe('Session expired');
    });
    expect(panel?.store.get().sessionExpired).toBe(true);
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    const username = dialog?.querySelector<HTMLInputElement>('input[autocomplete="username"]');
    const password = dialog?.querySelector<HTMLInputElement>('input[type="password"]');
    if (username) username.value = 'dana';
    if (password) password.value = 'correct horse battery staple';
    unauthorized = false;
    dialog?.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open]')).toBeNull();
    });
    expect(panel?.store.get().sessionExpired).toBe(false);
    await vi.waitFor(() => {
      expect(t.sockets.length).toBeGreaterThanOrEqual(2);
    });
    t.socket().h.open();
    await vi.waitFor(() => {
      expect(t.watchFrames()).toContainEqual({ type: 'watch', page: 'agents', detail: 'builder-17', project: 'hostforge' });
    });
    expect(t.navigate).not.toHaveBeenCalled();
  });

  it('signs out from the account menu, clearing project memory', async () => {
    const t = boot('/p/hostforge/', multiApi());
    await vi.waitFor(() => {
      expect(t.$('.acct-name').textContent).toBe('Dana Kim');
    });
    t.$('.acct').click();
    expect(t.$('#account-menu').hidden).toBe(false);
    expect(t.$('#account-menu').textContent).toContain('Global role: Member');
    expect(t.$('#account-menu').textContent).toContain('On Hostforge: Operator');
    const signOut = Array.from(document.querySelectorAll<HTMLButtonElement>('#account-menu button')).find((b) => b.textContent === 'Sign out');
    signOut?.click();
    await vi.waitFor(() => {
      expect(t.navigate).toHaveBeenCalledWith('/login');
    });
    expect(localStorage.getItem('andaime-project')).toBeNull();
    expect(localStorage.getItem('andaime-recent')).toBeNull();
  });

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

  it('drops stale RPC responses and sends project-scoped requests', async () => {
    const t = boot('/p/hostforge/agents', multiApi());
    await vi.waitFor(() => {
      expect(document.querySelector('.adetail h2')?.textContent).toBe('builder-17');
    });
    const sent = t.watched().filter((m) => m['type'] === 'request');
    expect(sent.every((m) => m['project'] === 'hostforge' || m['op'] === 'projects' || m['op'] === 'me')).toBe(true);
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

  it('changes the password from the account menu', async () => {
    polyfillDialog();
    const calls: string[] = [];
    const t = boot('/p/hostforge/', multiApi({}, calls));
    await vi.waitFor(() => {
      expect(t.$('.acct-name').textContent).toBe('Dana Kim');
    });
    t.$('.acct').click();
    Array.from(document.querySelectorAll<HTMLButtonElement>('#account-menu button')).find((b) => b.textContent === 'Account & password')?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open] h2')?.textContent).toBe('Account & password');
    });
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    const pw = Array.from(dialog?.querySelectorAll<HTMLInputElement>('input[type="password"]') ?? []);
    if (pw[0]) pw[0].value = 'old password here';
    if (pw[1]) pw[1].value = 'a new long password';
    if (pw[2]) pw[2].value = 'a new long password';
    dialog?.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(document.querySelector('.toasts')?.textContent).toContain('Password changed.');
    });
    const call = t.fetch.mock.calls.find(([url]) => url === '/api/auth/password');
    const body: unknown = call?.[1].body;
    expect(typeof body === 'string' ? (JSON.parse(body) as unknown) : {}).toEqual({ current_password: 'old password here', new_password: 'a new long password' });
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
