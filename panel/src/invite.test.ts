// The focused invitation card: signed-out account creation, signed-in acceptance, invalid tokens,
// and the sign-out round trip that keeps the invitation token in sessionStorage.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { inviteTokenFrom } from './invite.ts';
import { startPanel } from './panel.ts';
import type { Panel } from './panel.ts';
import { adminMe, invitationRow } from './test/api.ts';
import { loadPage } from './test/html.ts';
import { fakeLive } from './test/live-server.ts';
import { startTheme } from './theme.ts';
import type { ThemeController } from './theme.ts';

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

function start(path: string, respond: (url: string, init?: RequestInit) => Response) {
  loadPage('index');
  window.history.replaceState(null, '', path);
  localStorage.clear();
  sessionStorage.clear();
  const fetch = vi.fn<FetchFn>((url, init) => Promise.resolve(respond(url, init)));
  const navigate = vi.fn<(url: string) => void>();
  const live = fakeLive((url) => Promise.resolve(respond(url, { method: 'GET' })));
  theme = startTheme(window);
  panel = startPanel({ win: window, theme, fetch, navigate, socket: live.factory });
  return { fetch, navigate, sockets: live.sockets };
}

describe('invite page', () => {
  it('extracts the token from the path, fragment, query or session', () => {
    expect(inviteTokenFrom({ pathname: '/invite/abc_123', search: '', hash: '' }, null)).toBe('abc_123');
    expect(inviteTokenFrom({ pathname: '/invite', search: '', hash: '#token=hash_tok' }, null)).toBe('hash_tok');
    expect(inviteTokenFrom({ pathname: '/invite', search: '?token=q_tok', hash: '' }, null)).toBe('q_tok');
    expect(inviteTokenFrom({ pathname: '/invite', search: '', hash: '' }, { getItem: () => 'sess_tok' } as unknown as Storage)).toBe('sess_tok');
    expect(inviteTokenFrom({ pathname: '/invite', search: '', hash: '' }, null)).toBeNull();
  });

  it('shows an invalid state with no token and no socket', async () => {
    start('/invite', (url) => json(url === '/api/auth/me' ? 401 : 404, { error: 'no' }));
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card h1')?.textContent).toBe('You’ve been invited to Andaime');
    });
    expect(document.querySelector('.invite-card .err')?.textContent).toContain('no longer valid');
    expect(document.querySelector('.invite-card a.btn')?.getAttribute('href')).toBe('/login');
    expect(window.document.querySelector('.masthead')).toBeNull();
  });

  it('creates an account when signed out, signs in and lands in the project', async () => {
    const calls: string[] = [];
    const request = (url: string, init?: RequestInit): Response => {
      calls.push(`${init?.method ?? 'GET'} ${url}`);
      if (url === '/api/auth/me') return json(401, { error: 'sign in first' });
      if (url === '/api/invitations/accept') {
        return json(200, { ok: true, invitation: invitationRow({ project_id: 'hostforge' }), user: null });
      }
      if (url === '/api/login') return json(200, { ok: true });
      return json(404, { error: 'no' });
    };
    const t = start('/invite#token=tok_abc', request);
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card input[autocomplete="username"]')).not.toBeNull();
    });
    const inputs = Array.from(document.querySelectorAll<HTMLInputElement>('.invite-card input'));
    const set = (el: HTMLInputElement | undefined, value: string): void => {
      if (el) el.value = value;
    };
    set(inputs.find((i) => i.autocomplete === 'username'), 'sam');
    set(inputs.find((i) => i.autocomplete === 'name'), 'Sam Lee');
    const pw = inputs.filter((i) => i.type === 'password');
    set(pw[0], 'correct horse battery staple');
    set(pw[1], 'correct horse battery staple');
    document.querySelector('.invite-card')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => {
      expect(t.navigate).toHaveBeenCalledWith('/p/hostforge/');
    });
    expect(calls).toContain('POST /api/invitations/accept');
    expect(calls).toContain('POST /api/login');
    const accept = t.fetch.mock.calls.find(([url]) => url === '/api/invitations/accept');
    const acceptBody: unknown = accept?.[1].body;
    expect(typeof acceptBody === 'string' ? (JSON.parse(acceptBody) as unknown) : {}).toMatchObject({ token: 'tok_abc', username: 'sam', display_name: 'Sam Lee' });
  });

  it('accepts for a signed-in user and keeps the session on wrong-account errors', async () => {
    const calls: string[] = [];
    const t = start('/invite/host_tok', (url, init) => {
      calls.push(`${init?.method ?? 'GET'} ${url}`);
      if (url === '/api/auth/me') return json(200, adminMe());
      if (url === '/api/invitations/accept') return json(200, { ok: true, invitation: invitationRow({ project_id: 'linkshort' }), user: adminMe().user });
      if (url === '/api/logout') return json(200, { ok: true });
      return json(404, { error: 'no' });
    });
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card .btn-ink')?.textContent).toBe('Accept invitation');
    });
    expect(document.querySelector('.invite-card')?.textContent).toContain('Not now');
    document.querySelector<HTMLButtonElement>('.invite-card .btn-ink')?.click();
    await vi.waitFor(() => {
      expect(t.navigate).toHaveBeenCalledWith('/p/linkshort/');
    });
    const accept = t.fetch.mock.calls.find(([url]) => url === '/api/invitations/accept');
    const acceptBody: unknown = accept?.[1].body;
    expect(typeof acceptBody === 'string' ? (JSON.parse(acceptBody) as unknown) : {}).toEqual({ token: 'host_tok' });

    // A wrong signed-in account gets the same calm invalid message; Sign out keeps the token.
    panel?.stop();
    theme?.dispose();
    window.history.replaceState(null, '', '/invite/host_tok');
    sessionStorage.clear();
    const t2 = start('/invite/host_tok', (url) => {
      if (url === '/api/auth/me') return json(200, adminMe());
      if (url === '/api/invitations/accept') return json(400, { error: 'that invitation cannot be accepted' });
      if (url === '/api/logout') return json(200, { ok: true });
      return json(404, { error: 'no' });
    });
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card .btn-ink')?.textContent).toBe('Accept invitation');
    });
    document.querySelector<HTMLButtonElement>('.invite-card .btn-ink')?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card .err')?.textContent).toContain('no longer valid');
    });
    const signOut = Array.from(document.querySelectorAll<HTMLButtonElement>('.invite-card button')).find((b) => b.textContent === 'Sign out');
    signOut?.click();
    await vi.waitFor(() => {
      expect(t2.navigate).toHaveBeenCalledWith('/login?next=%2Finvite');
    });
    expect(sessionStorage.getItem('andaime-invite-token')).toBe('host_tok');
  });

  it('does not open a live socket on the invite card', async () => {
    const t = start('/invite#token=t', (url) => json(url === '/api/auth/me' ? 200 : 404, adminMe()));
    await vi.waitFor(() => {
      expect(document.querySelector('.invite-card .btn-ink')).not.toBeNull();
    });
    expect(t.sockets).toHaveLength(0);
  });
});
