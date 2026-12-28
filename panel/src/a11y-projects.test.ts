// axe-core on the new multi-project surfaces: project switcher, account menu, Members and Access
// pages (with a role dialog), login token mode and the invite card, in both themes and narrow.

import axe from 'axe-core';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { startLogin } from './login-form.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { adminMe, invitationRow, projectSummary, userRow } from './test/api.ts';
import { polyfillDialog } from './test/dialog.ts';
import { REAL } from './test/fixtures.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { fakeScreen } from './test/media.ts';
import { applyTheme, startTheme } from './theme.ts';
import type { Theme, ThemeController } from './theme.ts';
import type { Invitation, Member, ProjectSummary } from './types.ts';

const LOOKS: readonly Theme[] = ['light', 'dark'];

async function violations(): Promise<string[]> {
  const result = await axe.run(document, { resultTypes: ['violations'], rules: { 'color-contrast': { enabled: false } } });
  return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
}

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
const OWNER = userRow({ id: 'owner', username: 'owner', display_name: 'Owner', email: null, global_role: 'admin', is_system: true });
const DANA = userRow({ id: 'u-dana', username: 'dana', display_name: 'Dana Kim', email: 'dana@example.com' });
const PROJECTS: readonly ProjectSummary[] = [
  projectSummary('hostforge', 'Hostforge', { role: 'owner' }),
  projectSummary('linkshort', 'Linkshort', { role: 'developer' }),
  projectSummary('old-site', 'Old site', { status: 'archived', role: 'viewer', archived: true }),
];
const MEMBER: Member = {
  project: 'hostforge',
  user_id: 'u-sam',
  username: 'sam',
  display_name: 'Sam Lee',
  email: 'sam@example.com',
  role: 'developer',
  invited_by: 'owner',
  created_at: 1,
  updated_at: 1,
  last_login_at: null,
};
const INVITE: Invitation = invitationRow({ id: 'inv-1', email: 'sam@example.com' });

function respond(url: string, init?: RequestInit): Response {
  const u = new URL(url, 'http://panel.test');
  const path = u.pathname;
  const method = init?.method ?? 'GET';
  if (path === '/api/projects') return json(200, PROJECTS);
  if (path === '/api/auth/me') return json(200, adminMe({ user: OWNER }));
  if (path === '/api/overview') return json(200, REAL);
  if (path === '/api/agents' || path === '/api/tasks') return json(404, { error: 'none' });
  if (path === '/api/users') return json(200, [OWNER, DANA]);
  if (path === '/api/users/invitations') return json(200, []);
  if (path === '/api/audit') return json(200, []);
  const mm = /^\/api\/projects\/([^/]+)\/members$/.exec(path);
  if (mm !== null) return json(200, { project: mm[1] ?? '', members: method === 'GET' ? [MEMBER] : [] });
  const im = /^\/api\/projects\/([^/]+)\/invitations$/.exec(path);
  if (im !== null) return json(200, method === 'GET' ? [INVITE] : { invitation: INVITE, token: 't' });
  const am = /^\/api\/projects\/([^/]+)\/audit$/.exec(path);
  if (am !== null) return json(200, []);
  return json(404, { error: 'no' });
}

async function boot(path: string, look: Theme, narrow = false): Promise<void> {
  fakeScreen(narrow);
  loadPage('index');
  window.history.replaceState(null, '', path);
  localStorage.clear();
  sessionStorage.clear();
  vi.spyOn(window, 'scrollTo').mockImplementation(() => undefined);
  const fetch = vi.fn<FetchFn>((url, init) => Promise.resolve(respond(url, init)));
  const live = fakeLive((url) => Promise.resolve(respond(url, { method: 'GET' })));
  theme = startTheme(window);
  applyTheme(document.documentElement, look);
  panel = startPanel({ win: window, theme, fetch, navigate: vi.fn(), socket: live.factory });
  live.sockets[0]?.h.open();
  await vi.waitFor(() => {
    expect(document.querySelector('.proj-v')?.textContent).toContain('Hostforge');
  });
}

describe('accessibility of multi-project surfaces (axe-core)', () => {
  for (const look of LOOKS) {
    it(`project switcher open, ${look}`, async () => {
      await boot('/p/hostforge/', look);
      document.querySelector<HTMLButtonElement>('.proj')?.click();
      expect(document.querySelector('#project-switcher')?.hasAttribute('hidden')).toBe(false);
      expect(await violations()).toEqual([]);
    });

    it(`account menu open, ${look}`, async () => {
      await boot('/p/hostforge/', look);
      document.querySelector<HTMLButtonElement>('.acct')?.click();
      expect(document.querySelector('#account-menu')?.hasAttribute('hidden')).toBe(false);
      expect(await violations()).toEqual([]);
    });

    it(`Members page with the role change dialog, ${look}`, async () => {
      polyfillDialog();
      await boot('/p/hostforge/members', look);
      await vi.waitFor(() => {
        expect(document.querySelector('select[aria-label="Role for Sam Lee"]')).not.toBeNull();
      });
      expect(await violations()).toEqual([]);
      const select = document.querySelector<HTMLSelectElement>('select[aria-label="Role for Sam Lee"]');
      if (select) {
        select.value = 'operator';
        select.dispatchEvent(new Event('change'));
      }
      await vi.waitFor(() => {
        expect(document.querySelector('dialog[open]')).not.toBeNull();
      });
      expect(await violations()).toEqual([]);
    });

    it(`People and access page, ${look}`, async () => {
      await boot('/access', look);
      await vi.waitFor(() => {
        expect(document.querySelectorAll('.people-tbl tbody tr').length).toBeGreaterThan(0);
      });
      await vi.waitFor(() => {
        expect(document.querySelector('.access-project .mem-tbl tbody')?.textContent).toContain('Sam Lee');
      });
      expect(await violations()).toEqual([]);
    });

    it(`project switcher in the phone drawer, ${look}`, async () => {
      await boot('/p/hostforge/', look, true);
      document.querySelector<HTMLButtonElement>('.top-proj')?.click();
      expect(document.querySelector('.menu-btn')?.getAttribute('aria-expanded')).toBe('true');
      expect(document.querySelector('#project-switcher')?.hasAttribute('hidden')).toBe(false);
      expect(await violations()).toEqual([]);
    });

    it(`sign-in page in owner-token mode, ${look}`, async () => {
      loadPage('login');
      applyTheme(document.documentElement, look);
      startLogin({ doc: document, fetch: vi.fn(), go: vi.fn() });
      document.querySelector<HTMLButtonElement>('#mode-toggle')?.click();
      expect(await violations()).toEqual([]);
    });

    it(`invite card, ${look}`, async () => {
      loadPage('index');
      window.history.replaceState(null, '', '/invite#token=tok_abc');
      const fetch = vi.fn<FetchFn>((url) => Promise.resolve(json(url === '/api/auth/me' ? 401 : 404, { error: 'no' })));
      const live = fakeLive(() => Promise.resolve(json(404, { error: 'no' })));
      theme = startTheme(window);
      applyTheme(document.documentElement, look);
      panel = startPanel({ win: window, theme, fetch, navigate: vi.fn(), socket: live.factory });
      await vi.waitFor(() => {
        expect(document.querySelector('.invite-card input')).not.toBeNull();
      });
      expect(await violations()).toEqual([]);
    });
  }
});
