// The sign-in form: a local account's username and password, or the owner token (the break-glass
// and first-run path). Either is exchanged for a session cookie, then the panel opens on the page
// the owner came from.

import { login, loginWithPassword } from './api.ts';
import type { FetchFn } from './api.ts';
import { byId, setText } from './dom.ts';
import { safeNext } from './routes.ts';

export interface LoginEnv {
  readonly doc: Document;
  readonly fetch: FetchFn;
  /** Where the browser goes after signing in. */
  readonly go: (url: string) => void;
}

export function startLogin(env: LoginEnv): void {
  const { doc } = env;
  const form = byId('login', HTMLFormElement, doc);
  const username = byId('username', HTMLInputElement, doc);
  const password = byId('password', HTMLInputElement, doc);
  const token = byId('token', HTMLInputElement, doc);
  const accountBox = byId('account-box', HTMLElement, doc);
  const tokenBox = byId('token-box', HTMLElement, doc);
  const toggle = byId('mode-toggle', HTMLButtonElement, doc);
  const error = byId('err', HTMLElement, doc);
  const submit = byId('submit', HTMLButtonElement, doc);
  const label = submit.textContent;
  let mode: 'account' | 'token' = 'account';
  let busy = false;

  const active = (): HTMLInputElement => (mode === 'token' ? token : username);

  const clearError = (): void => {
    error.hidden = true;
    username.removeAttribute('aria-invalid');
    password.removeAttribute('aria-invalid');
    token.removeAttribute('aria-invalid');
  };

  const fail = (msg: string): void => {
    setText(error, msg);
    error.hidden = false;
    const el = active();
    el.setAttribute('aria-invalid', 'true');
    if (mode === 'token' || el !== username) el.focus();
    else username.focus();
    if (mode === 'token') token.select();
  };

  const setMode = (next: 'account' | 'token'): void => {
    mode = next;
    accountBox.hidden = mode !== 'account';
    tokenBox.hidden = mode !== 'token';
    setText(toggle, mode === 'account' ? 'Sign in with owner token' : 'Use username and password');
    clearError();
    active().focus();
  };

  toggle.addEventListener('click', () => {
    setMode(mode === 'account' ? 'token' : 'account');
  });

  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    if (busy) return;
    if (mode === 'token') {
      const value = token.value.trim();
      if (value === '') {
        fail('Paste the owner token first.');
        return;
      }
    } else if (username.value.trim() === '' || password.value === '') {
      fail('Enter your username and password.');
      return;
    }
    busy = true;
    clearError();
    submit.setAttribute('aria-disabled', 'true');
    setText(submit, 'Signing in…');
    const request =
      mode === 'token' ? login(env.fetch, token.value.trim()) : loginWithPassword(env.fetch, username.value.trim(), password.value);
    void request.then((res) => {
      if (res.ok) {
        env.go(safeNext(new URLSearchParams(doc.location.search).get('next')));
        return;
      }
      busy = false;
      submit.removeAttribute('aria-disabled');
      setText(submit, label);
      fail(res.error);
    });
  });
}
