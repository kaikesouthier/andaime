// What the tests of the panel with several projects share: the projects, a controller that answers
// for them, and the panel itself, on one fake socket.

import { vi } from 'vitest';
import type { Mock } from 'vitest';
import type { FetchFn } from '../api.ts';
import { startPanel } from '../panel.ts';
import type { Panel } from '../panel.ts';
import { startTheme } from '../theme.ts';
import type { ThemeController } from '../theme.ts';
import type { AuditRow, Invitation, Me, Member, Overview, ProjectSummary, UserRow } from '../types.ts';
import { invitationRow, projectSummary, userRow } from './api.ts';
import { IMPROVE, SETTINGS, SKILLS } from './demo-pages.ts';
import { AGENTS, TASKS, TRANSCRIPT, agentDetail, taskDetail } from './demo.ts';
import { REAL } from './fixtures.ts';
import { loadPage } from './html.ts';
import { fakeLive } from './live-server.ts';
import type { FakeSocket } from './live-server.ts';
import { fakeScreen } from './media.ts';
import type { FakeScreen } from './media.ts';

export let panel: Panel | null = null;
export let theme: ThemeController | null = null;

/** Ends the panel of a test, after it. */
export function endPanel(): void {
  panel?.stop();
  theme?.dispose();
  panel = null;
  theme = null;
  document.querySelectorAll('dialog').forEach((d) => {
    d.remove();
  });
}

export const json = (status: number, body: unknown): Response => new Response(JSON.stringify(body), { status });
export const PROJECTS: readonly ProjectSummary[] = [
  projectSummary('hostforge', 'Hostforge', { status: 'running', phase: 'Build', run: 3, role: 'operator' }),
  projectSummary('linkshort', 'Linkshort', { status: 'paused', phase: 'Harden', run: 1, role: 'developer' }),
  projectSummary('old-site', 'Old site', { status: 'archived', phase: '', run: 1, archived: true, role: 'viewer' }),
];
export const DANA: Me = {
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

export function overviewFor(project: string | null): Overview {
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

export const bodyOf = (init: RequestInit | undefined): Record<string, unknown> => {
  const raw: unknown = init?.body;
  return typeof raw === 'string' ? (JSON.parse(raw) as Record<string, unknown>) : {};
};

export function multiApi(data: ApiData = {}, calls: string[] = []): (url: string, init?: RequestInit) => Response {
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

/** A started panel, and what a test does with it. */
export interface Started {
  readonly fetch: Mock<FetchFn>;
  readonly sockets: FakeSocket[];
  /** The socket opened last. */
  readonly socket: () => FakeSocket;
  readonly navigate: Mock<(url: string) => void>;
  readonly $: (sel: string) => HTMLElement;
  /** What the panel sent over its last socket. */
  readonly watched: () => Record<string, unknown>[];
  readonly watchFrames: () => Record<string, unknown>[];
  readonly screen: FakeScreen;
}

export function startMulti(path: string, respond: (url: string, init?: RequestInit) => Response, narrow = false, remember?: string): Started {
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

export function boot(path: string, respond: (url: string, init?: RequestInit) => Response, narrow = false): Started {
  const t = startMulti(path, respond, narrow);
  t.socket().h.open();
  return t;
}

/** The project whose data the page shows; none while it waits for some. */
export const shown = (): string | undefined =>
  document.querySelector('.page[aria-busy]') ? undefined : panel?.store.get().overview?.project.name;
