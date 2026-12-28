// Members, invitations, People and access pages: tables, dialogs, permission-aware controls,
// responsive classes and the HTTP endpoints they call.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { adminMe, invitationRow, projectSummary, userRow } from './test/api.ts';
import { polyfillDialog } from './test/dialog.ts';
import { REAL } from './test/fixtures.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { startTheme } from './theme.ts';
import type { ThemeController } from './theme.ts';
import type { AuditRow, Invitation, Me, Member, ProjectSummary, UserRow } from './types.ts';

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

const bodyOf = (init: RequestInit | undefined): Record<string, unknown> => {
  const raw: unknown = init?.body;
  return typeof raw === 'string' ? (JSON.parse(raw) as Record<string, unknown>) : {};
};

const OWNER = userRow({ id: 'owner', username: 'owner', display_name: 'Owner', email: null, global_role: 'admin', is_system: true });
const DANA = userRow({ id: 'u-dana', username: 'dana', display_name: 'Dana Kim', email: 'dana@example.com' });
const SAM = userRow({ id: 'u-sam', username: 'sam', display_name: 'Sam Lee', email: 'sam@example.com' });

function member(over: Partial<Member> & Pick<Member, 'user_id' | 'role'>): Member {
  return {
    project: 'hostforge',
    username: null,
    display_name: null,
    email: null,
    invited_by: 'owner',
    created_at: 1_700_000_000_000,
    updated_at: 1_700_000_000_000,
    last_login_at: null,
    ...over,
  };
}

const MEMBERS: readonly Member[] = [
  member({ user_id: 'u-sam', username: 'sam', display_name: 'Sam Lee', email: 'sam@example.com', role: 'developer' }),
  member({ user_id: 'owner', username: 'owner', display_name: 'Owner', email: null, role: 'owner' }),
];
const PENDING: readonly Invitation[] = [invitationRow({ id: 'inv-1', project_id: 'hostforge', email: 'new@example.com', project_role: 'viewer' })];
const AUDIT: readonly AuditRow[] = [
  {
    id: 7,
    at: 1_700_000_100_000,
    actor_user_id: 'u-dana',
    actor_kind: 'user',
    actor_name: 'Dana Kim',
    actor_role: 'operator',
    actor_via: 'cookie',
    project_id: 'hostforge',
    action: 'run.pause',
    target: 'run 3',
    outcome: 'ok',
    detail: '',
    request_id: '',
    peer_ip: '',
  },
];

interface Calls {
  readonly log: string[];
}

function apiFor(over: {
  readonly me?: Me;
  readonly projects?: readonly ProjectSummary[];
  readonly members?: Readonly<Record<string, readonly Member[]>>;
  readonly invites?: Readonly<Record<string, readonly Invitation[]>>;
  readonly users?: readonly UserRow[];
  readonly userInvites?: readonly Invitation[];
  readonly audit?: readonly AuditRow[];
} = {}): (url: string, init?: RequestInit) => Response {
  const me = over.me ?? adminMe();
  const projects = over.projects ?? [projectSummary('hostforge', 'Hostforge', { role: 'owner' }), projectSummary('linkshort', 'Linkshort', { role: 'viewer' })];
  const members = over.members ?? { hostforge: MEMBERS };
  const invites = over.invites ?? { hostforge: PENDING };
  const users = over.users ?? [OWNER, DANA, SAM];
  const userInvites = over.userInvites ?? [];
  return (url, init) => {
    const u = new URL(url, 'http://panel.test');
    const path = u.pathname;
    const method = init?.method ?? 'GET';
    if (path === '/api/projects') return json(200, projects);
    if (path === '/api/auth/me') return json(200, me);
    if (path === '/api/overview') return json(200, REAL);
    if (path === '/api/login' || path === '/api/logout') return json(200, { ok: true });
    const mm = /^\/api\/projects\/([^/]+)\/members(?:\/([^/]+))?$/.exec(path);
    if (mm !== null) {
      const pid = decodeURIComponent(mm[1] ?? '');
      if (method === 'GET') return json(200, { project: pid, members: members[pid] ?? [] });
      if (method === 'PATCH') return json(200, { ok: true });
      if (method === 'DELETE') return json(200, { ok: true });
      return json(200, { ok: true });
    }
    const im = /^\/api\/projects\/([^/]+)\/invitations$/.exec(path);
    if (im !== null) {
      const pid = decodeURIComponent(im[1] ?? '');
      if (method === 'GET') return json(200, invites[pid] ?? []);
      const body = bodyOf(init) as { email?: string; project_role?: Invitation['project_role'] };
      return json(200, {
        invitation: invitationRow({ id: 'inv-new', project_id: pid, email: body.email ?? null, project_role: body.project_role ?? 'viewer' }),
        token: 'tok_secret_123',
      });
    }
    const rm = /^\/api\/invitations\/([^/]+)$/.exec(path);
    if (rm !== null && method === 'DELETE') return json(200, { ok: true });
    if (path === '/api/users' && method === 'GET') return json(200, users);
    if (path === '/api/users/invitations') {
      if (method === 'GET') return json(200, userInvites);
      return json(200, {
        invitation: invitationRow({ id: 'uinv-new', project_id: null, project_role: null, global_role: 'member', email: 'global@example.com' }),
        token: 'tok_user_123',
      });
    }
    const um = /^\/api\/users\/([^/]+)(?:\/(disable|enable))?$/.exec(path);
    if (um !== null) return json(200, { ok: true, user: userRow({ id: um[1] ?? 'u-1' }) });
    if (path === '/api/audit') return json(200, over.audit ?? AUDIT);
    if (/^\/api\/projects\/[^/]+\/audit$/.test(path)) return json(200, over.audit ?? AUDIT);
    return json(404, { error: `no such thing: ${path}` });
  };
}

function start(path: string, respond: (url: string, init?: RequestInit) => Response, calls?: Calls) {
  fakeScreen(false);
  loadPage('index');
  window.history.replaceState(null, '', path);
  localStorage.clear();
  sessionStorage.clear();
  vi.spyOn(window, 'scrollTo').mockImplementation(() => undefined);
  const fetch = vi.fn<FetchFn>((url, init) => {
    calls?.log.push(`${init.method ?? 'GET'} ${url}`);
    return Promise.resolve(respond(url, init));
  });
  const live = fakeLive((url) => Promise.resolve(respond(url, { method: 'GET' })));
  const sockets = live.sockets;
  const navigate = vi.fn<(url: string) => void>();
  theme = startTheme(window);
  panel = startPanel({ win: window, theme, fetch, navigate, socket: live.factory });
  sockets[0]?.h.open();
  const socket = () => {
    const s = sockets.at(-1);
    if (!s) throw new Error('no socket');
    return s;
  };
  return { fetch, sockets, socket, navigate, calls: calls?.log ?? [] };
}

const dialog = (): HTMLDialogElement => {
  const d = document.querySelector<HTMLDialogElement>('dialog[open]');
  if (!d) throw new Error('no open dialog');
  return d;
};

describe('Members page', () => {
  it('lists members, pending invitations and changes a role through the dialog', async () => {
    polyfillDialog();
    const calls: Calls = { log: [] };
    start('/p/hostforge/members', apiFor(), calls);
    await vi.waitFor(() => {
      expect(document.querySelector('.page-members h1')?.textContent).toBe('Members');
      expect(document.querySelector('.proj-v')?.textContent).toBe('Hostforge · run 3');
    });
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.mem-tbl tbody tr')).toHaveLength(2);
    });
    const table = document.querySelector<HTMLElement>('.mem-tbl');
    expect(table?.getAttribute('aria-label')).toBe('Members of Hostforge');
    expect(Array.from(table?.querySelectorAll('thead th') ?? []).map((th) => th.textContent)).toEqual(['Name', 'Role', 'Last seen', 'Actions']);
    expect(table?.querySelector('tbody th[scope="row"]')?.textContent).toContain('Sam Lee');
    expect(table?.querySelector('.mem-name .av')?.getAttribute('aria-hidden')).toBe('true');
    expect(document.querySelector('.tbl-x.mem-x .mem-tbl')).not.toBeNull();
    expect(document.querySelector('.tbl-x.mem-x')?.querySelector('table.mem-tbl')).not.toBeNull();
    const select = document.querySelector<HTMLSelectElement>('select[aria-label="Role for Sam Lee"]');
    expect(select).not.toBeNull();
    expect(Array.from(select?.options ?? []).map((o) => o.value)).toEqual(['viewer', 'auditor', 'developer', 'operator', 'owner']);
    // Your own row has a static badge, not a role select.
    expect(document.querySelector('select[aria-label="Role for Owner"]')).toBeNull();

    if (select) {
      select.value = 'operator';
      select.dispatchEvent(new Event('change'));
    }
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Role for Sam Lee');
    });
    const radios = Array.from(dialog().querySelectorAll<HTMLInputElement>('input[type="radio"]'));
    expect(radios.map((r) => r.value)).toEqual(['viewer', 'auditor', 'developer', 'operator', 'owner']);
    expect(radios.find((r) => r.value === 'developer')?.checked).toBe(true);
    expect(dialog().textContent).toContain('Can message agents');
    expect(dialog().textContent).toContain('Changes apply immediately');
    const operator = radios.find((r) => r.value === 'operator');
    if (operator) operator.checked = true;
    dialog().querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.log).toContain('PATCH /api/projects/hostforge/members/u-sam');
    });
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open]')).toBeNull();
    });
    expect(document.body.textContent).toContain('Sam Lee is now an Operator on Hostforge.');

    // Pending invitations: copy the remembered link and revoke.
    await vi.waitFor(() => {
      expect(document.querySelector('.inv-list')?.textContent).toContain('new@example.com');
    });
    expect(document.querySelector('.inv-panel .note')?.textContent).toContain('single-use links');
    const revoke = document.querySelector<HTMLButtonElement>('button[aria-label="Revoke invitation for new@example.com"]');
    revoke?.click();
    await vi.waitFor(() => {
      expect(calls.log).toContain('DELETE /api/invitations/inv-1');
    });
  });

  it('invites a member, shows the link once and copies it', async () => {
    polyfillDialog();
    const calls: Calls = { log: [] };
    start('/p/hostforge/members', apiFor(), calls);
    await vi.waitFor(() => {
      expect(document.querySelector('.page-members h1')?.textContent).toBe('Members');
      expect(document.querySelector('.proj-v')?.textContent).toBe('Hostforge · run 3');
    });
    const inviteBtn = Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent === 'Invite member');
    expect(inviteBtn?.hidden).toBe(false);
    inviteBtn?.click();
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Invite to Hostforge');
    });
    const fields = Array.from(dialog().querySelectorAll<HTMLInputElement>('input'));
    const email = fields.find((i) => i.type === 'email');
    if (email) email.value = 'new@example.com';
    const dev = Array.from(dialog().querySelectorAll<HTMLInputElement>('input[type="radio"]')).find((r) => r.value === 'developer');
    if (dev) dev.checked = true;
    dialog().querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.log).toContain('POST /api/projects/hostforge/invitations');
    });
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Invitation to Hostforge');
    });
    const link = dialog().querySelector<HTMLInputElement>('input[aria-label="Invite link"]');
    expect(link?.value).toContain('/invite#token=tok_secret_123');
    expect(link?.readOnly).toBe(true);
    const copy = Array.from(dialog().querySelectorAll<HTMLButtonElement>('button')).find((b) => b.textContent === 'Copy link');
    copy?.click();
    await vi.waitFor(() => {
      expect(dialog().querySelector('[role="status"]')?.textContent).toBe('Copied');
    });
    const done = Array.from(dialog().querySelectorAll<HTMLButtonElement>('button')).find((b) => b.textContent === 'Done');
    done?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('dialog[open]')).toBeNull();
    });
    expect(document.body.textContent).toContain('Copied the invite link.');
  });

  it('removes a member after a destructive confirmation', async () => {
    polyfillDialog();
    const calls: Calls = { log: [] };
    start('/p/hostforge/members', apiFor(), calls);
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.mem-tbl tbody tr')).toHaveLength(2);
    });
    const remove = document.querySelector<HTMLButtonElement>('button[aria-label="Remove Sam Lee from project"]');
    remove?.click();
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Remove Sam Lee?');
    });
    expect(dialog().textContent).toContain('lose access immediately');
    dialog().querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.log).toContain('DELETE /api/projects/hostforge/members/u-sam');
    });
  });

  it('shows read-only badges and no invite controls for an Operator, and a no-access panel for a Viewer', async () => {
    const operator: Me = {
      user: DANA,
      global_role: 'member',
      memberships: [{ project: 'hostforge', role: 'operator' }],
      auth_level: 'password',
      via: 'cookie',
    };
    const projects = [projectSummary('hostforge', 'Hostforge', { role: 'operator' })];
    start('/p/hostforge/members', apiFor({ me: operator, projects, members: { hostforge: MEMBERS } }));
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.mem-tbl tbody tr')).toHaveLength(2);
    });
    expect(document.querySelector('select[aria-label="Role for Sam Lee"]')).toBeNull();
    const inviteBtn = Array.from(document.querySelectorAll<HTMLButtonElement>('.hdr-r .btn')).find((b) => b.textContent === 'Invite member');
    expect(inviteBtn?.hidden).toBe(true);
    expect(document.querySelector('button[aria-label="Remove Sam Lee from project"]')).toBeNull();
    panel?.stop();
    theme?.dispose();

    const viewer: Me = {
      user: DANA,
      global_role: 'member',
      memberships: [{ project: 'hostforge', role: 'viewer' }],
      auth_level: 'password',
      via: 'cookie',
    };
    start('/p/hostforge/members', apiFor({ me: viewer, projects: [projectSummary('hostforge', 'Hostforge', { role: 'viewer' })] }));
    await vi.waitFor(() => {
      expect(document.querySelector<HTMLElement>('.no-access')?.hidden).toBe(false);
    });
    expect(document.querySelector('.no-access h2')?.textContent).toContain('don’t have access');
    expect(document.querySelector('.no-access a')?.getAttribute('href')).toBe('/p/hostforge/');
    expect(document.querySelector<HTMLElement>('.page-members .members-wrap')?.hidden).toBe(true);
    expect(document.querySelector<HTMLElement>('.page-members header')?.hidden).toBe(true);
  });
});

describe('People and access page', () => {
  it('shows people, global roles, invitations, project access and activity for an Admin', async () => {
    polyfillDialog();
    const calls: Calls = { log: [] };
    const projects = [projectSummary('hostforge', 'Hostforge', { role: 'owner' }), projectSummary('linkshort', 'Linkshort', { role: 'viewer' })];
    const members = {
      hostforge: MEMBERS,
      linkshort: [member({ project: 'linkshort', user_id: 'u-dana', username: 'dana', display_name: 'Dana Kim', email: 'dana@example.com', role: 'viewer' })],
    };
    const invites = {
      hostforge: PENDING,
      linkshort: [invitationRow({ id: 'inv-2', project_id: 'linkshort', email: 'link@example.com', project_role: 'developer' })],
    };
    const userInvites = [invitationRow({ id: 'uinv-1', project_id: null, project_role: null, global_role: 'auditor', email: 'global@example.com' })];
    start('/access', apiFor({ projects, members, invites, userInvites, users: [OWNER, DANA, SAM] }), calls);
    await vi.waitFor(() => {
      expect(document.querySelector('.page-access h1')?.textContent).toBe('People and access');
    });
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.people-tbl tbody tr')).toHaveLength(3);
    });
    expect(document.querySelector('.people-tbl')?.getAttribute('aria-label')).toBe('People');
    const rows = Array.from(document.querySelectorAll('.people-tbl tbody tr'));
    expect(rows[0]?.textContent).toContain('Owner');
    expect(rows[0]?.textContent).toContain('(You)');
    expect(rows[2]?.textContent).toContain('Sam Lee');
    expect(rows[2]?.textContent).toContain('Hostforge (developer)');
    expect(rows[2]?.querySelector('.av')?.getAttribute('aria-hidden')).toBe('true');
    // Invitations across projects, filterable.
    await vi.waitFor(() => {
      expect(document.querySelector('.access-invites .inv-list')?.textContent).toContain('link@example.com');
    });
    const invFilter = document.querySelector<HTMLSelectElement>('.access-invites select');
    expect(Array.from(invFilter?.options ?? []).map((o) => o.value)).toEqual(['', 'hostforge', 'linkshort']);
    expect(document.querySelector('.access-invites .inv-list')?.textContent).toContain('global@example.com');
    // Project access panel reuses the members table for the chosen project.
    await vi.waitFor(() => {
      expect(document.querySelector('.access-project .mem-tbl tbody')?.textContent).toContain('Sam Lee');
    });
    const projectPicker = document.querySelector<HTMLSelectElement>('.access-project select');
    if (projectPicker) {
      projectPicker.value = 'linkshort';
      projectPicker.dispatchEvent(new Event('change'));
    }
    await vi.waitFor(() => {
      expect(document.querySelector('.access-project .mem-tbl tbody')?.textContent).toContain('Dana Kim');
    });
    // Activity feed.
    await vi.waitFor(() => {
      expect(document.querySelector('.access-audit .act-list')?.textContent).toContain('run.pause');
    });
    expect(document.querySelector('.access-audit .act-list')?.textContent).toContain('Dana Kim (operator)');
    expect(document.querySelector('.access-audit .act-list .out-ok')?.textContent).toBe('Ok');

    // Global role change dialog and PATCH.
    const change = document.querySelector<HTMLButtonElement>('button[aria-label="Change global role for Sam Lee"]');
    change?.click();
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Global role for Sam Lee');
    });
    const auditor = Array.from(dialog().querySelectorAll<HTMLInputElement>('input[type="radio"]')).find((r) => r.value === 'auditor');
    if (auditor) auditor.checked = true;
    dialog().querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.log).toContain('PATCH /api/users/u-sam');
    });
    await vi.waitFor(() => {
      expect(document.querySelector('.toasts')?.textContent).toContain('Sam Lee is now Auditor.');
    });

    // Disable user after confirmation.
    await vi.waitFor(() => {
      expect(document.querySelector('button[aria-label="Disable Sam Lee"]')).not.toBeNull();
    });
    document.querySelector<HTMLButtonElement>('button[aria-label="Disable Sam Lee"]')?.click();
    await vi.waitFor(() => {
      expect(dialog().querySelector('h2')?.textContent).toBe('Disable Sam Lee?');
    });
    dialog().querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(calls.log).toContain('POST /api/users/u-sam/disable');
    });
  });

  it('hides access from non-Admins and shows a no-access panel on a direct URL', async () => {
    const operator: Me = {
      user: DANA,
      global_role: 'member',
      memberships: [{ project: 'hostforge', role: 'operator' }],
      auth_level: 'password',
      via: 'cookie',
    };
    start('/access', apiFor({ me: operator, projects: [projectSummary('hostforge', 'Hostforge', { role: 'operator' })] }));
    await vi.waitFor(() => {
      expect(document.querySelector<HTMLElement>('.no-access')?.hidden).toBe(false);
    });
    expect(document.querySelector('.no-access h2')?.textContent).toContain('don’t have access');
    const controllerLinks = Array.from(document.querySelectorAll<HTMLElement>('[data-nav="controller"] .nv'));
    expect(controllerLinks.every((a) => a.closest('li')?.hidden === true)).toBe(true);
    expect(document.querySelector<HTMLElement>('.people-panel')?.hidden).toBe(true);
  });
});
