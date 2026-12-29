// The session: signing in again in place, signing out, and the password.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { polyfillDialog } from './test/dialog.ts';
import { boot, endPanel, json, multiApi, panel } from './test/multi-project.ts';

afterEach(endPanel);

describe('the session', () => {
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
});
