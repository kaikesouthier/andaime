import { describe, expect, it, vi } from 'vitest';
import type { FetchFn } from './api.ts';
import { byId } from './dom.ts';
import { startLogin } from './login-form.ts';
import { loadPage } from './test/html.ts';

function setup(respond: () => Promise<Response>, search = '') {
  loadPage('login');
  window.history.replaceState(null, '', `/login${search}`);
  const fetch = vi.fn<FetchFn>(respond);
  const go = vi.fn<(url: string) => void>();
  startLogin({ doc: document, fetch, go });
  const username = byId('username', HTMLInputElement);
  const password = byId('password', HTMLInputElement);
  const token = byId('token', HTMLInputElement);
  const toggle = byId('mode-toggle', HTMLButtonElement);
  const err = byId('err', HTMLElement);
  const submit = byId('submit', HTMLButtonElement);
  const form = () => byId('login', HTMLFormElement);
  const tokenMode = () => {
    if (byId('token-box', HTMLElement).hidden) toggle.click();
  };
  const sendAccount = (user: string, pass: string) => {
    username.value = user;
    password.value = pass;
    form().dispatchEvent(new Event('submit', { cancelable: true }));
  };
  const sendToken = (value: string) => {
    tokenMode();
    token.value = value;
    form().dispatchEvent(new Event('submit', { cancelable: true }));
  };
  return { fetch, go, username, password, token, toggle, err, submit, tokenMode, sendAccount, sendToken };
}

const reply = (status: number, body: unknown) => () => Promise.resolve(new Response(JSON.stringify(body), { status }));

describe('sign-in page', () => {
  it('defaults to account sign-in and offers the owner token as a disclosure', () => {
    const { username, password, token, toggle, err } = setup(reply(200, {}));
    expect(document.title).toBe('Andaime · Sign in');
    expect(username.labels?.[0]?.textContent).toContain('Username');
    expect(password.labels?.[0]?.textContent).toContain('Password');
    expect(password.type).toBe('password');
    expect(token.labels?.[0]?.textContent).toContain('Owner token');
    expect(err.getAttribute('role')).toBe('alert');
    expect(err.hidden).toBe(true);
    expect(byId('token-box', HTMLElement).hidden).toBe(true);
    toggle.click();
    expect(byId('token-box', HTMLElement).hidden).toBe(false);
    expect(byId('account-box', HTMLElement).hidden).toBe(true);
    expect(toggle.textContent).toBe('Use username and password');
  });

  it('signs in with a username and password and returns to the page', async () => {
    const { fetch, go, submit, sendAccount } = setup(reply(200, { ok: true }), '?next=%2Fp%2Fhostforge%2Fagents');
    sendAccount(' dana ', 'correct horse battery staple');
    expect(submit.textContent).toBe('Signing in…');
    expect(submit.getAttribute('aria-disabled')).toBe('true');
    await vi.waitFor(() => {
      expect(go).toHaveBeenCalledWith('/p/hostforge/agents');
    });
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch.mock.calls[0]?.[1].body).toBe('{"username":"dana","password":"correct horse battery staple"}');
  });

  it('asks for a username and password before sending anything', () => {
    const { fetch, err, submit, sendAccount } = setup(reply(200, {}));
    sendAccount('', '');
    expect(fetch).not.toHaveBeenCalled();
    expect(err.hidden).toBe(false);
    expect(err.textContent).toBe('Enter your username and password.');
    expect(submit.getAttribute('aria-disabled')).toBeNull();
  });

  it('shows the controller’s answer to wrong credentials and lets them try again', async () => {
    const { go, err, submit, sendAccount } = setup(reply(401, { error: 'Wrong credentials.' }));
    sendAccount('dana', 'nope');
    await vi.waitFor(() => {
      expect(err.hidden).toBe(false);
    });
    expect(err.textContent).toBe('Wrong credentials.');
    expect(submit.textContent).toBe('Sign in');
    expect(submit.hasAttribute('aria-disabled')).toBe(false);
    expect(go).not.toHaveBeenCalled();
  });

  it('supports the owner token mode and keeps the existing token flow', async () => {
    const { fetch, go, submit, sendToken } = setup(reply(200, { ok: true }), '?next=%2Ffleet%3Fdemo');
    sendToken(' tok_123 ');
    expect(submit.textContent).toBe('Signing in…');
    await vi.waitFor(() => {
      expect(go).toHaveBeenCalledWith('/fleet?demo');
    });
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch.mock.calls[0]?.[1].body).toBe('{"token":"tok_123"}');

    const empty = setup(reply(200, {}));
    empty.sendToken('   ');
    expect(empty.fetch).not.toHaveBeenCalled();
    expect(empty.err.textContent).toBe('Paste the owner token first.');
  });

  it('ignores a `next` that leaves the panel', async () => {
    const { go, sendAccount } = setup(reply(200, { ok: true }), '?next=https%3A%2F%2Fevil.example');
    sendAccount('dana', 'correct horse battery staple');
    await vi.waitFor(() => {
      expect(go).toHaveBeenCalledWith('/');
    });
  });
});
