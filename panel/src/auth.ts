// Session-expiry re-authentication and the account's password dialog. The re-auth dialog sits over
// the page the owner was looking at; on success the live socket restarts and the page stays.

import { login, loginWithPassword } from './api.ts';
import type { Api, FetchFn } from './api.ts';
import { openDialog } from './dialog.ts';
import { h, setHidden, setText } from './dom.ts';
import { checkForm, formField, textInput } from './form.ts';

export interface ReauthOptions {
  readonly fetch: FetchFn;
  readonly projectName: string | null;
  readonly toast: (message: string) => void;
  readonly onSuccess: () => void;
  readonly onSignOut: () => void;
}

/** Opens the "Session expired" dialog; signing in again resumes the panel in place. */
export function openReauthDialog(opts: ReauthOptions): void {
  const username = formField('Username', textInput('', { autocomplete: 'username', required: true, spellcheck: 'false', autocapitalize: 'off' }));
  const password = textInput('', { type: 'password', autocomplete: 'current-password', required: true });
  const passwordField = formField('Password', password);
  const token = textInput('', { type: 'password', autocomplete: 'off', spellcheck: 'false', autocapitalize: 'off', required: true });
  const tokenField = formField('Owner token', token, 'On the controller, andaime owner-token prints it.');
  const accountBox = h('div', { class: 'col' }, username.el, passwordField.el);
  const tokenBox = h('div', { class: 'col' }, tokenField.el);
  setHidden(tokenBox, true);
  const switchBtn = h('button', { class: 'linkbtn auth-switch', type: 'button' }, 'Use owner token instead');
  let mode: 'account' | 'token' = 'account';
  switchBtn.addEventListener('click', () => {
    mode = mode === 'account' ? 'token' : 'account';
    setHidden(accountBox, mode === 'token');
    setHidden(tokenBox, mode !== 'token');
    setText(switchBtn, mode === 'account' ? 'Use owner token instead' : 'Use username and password');
    (mode === 'account' ? (username.control as HTMLInputElement) : (tokenField.control as HTMLInputElement)).focus();
  });
  const where = opts.projectName ?? 'this page';
  openDialog(document, {
    title: 'Session expired',
    text: `Your session ended. Sign in again to keep watching ${where}. This page stays as it is.`,
    fields: [accountBox, tokenBox, switchBtn],
    cancelLabel: 'Sign out',
    onCancel: opts.onSignOut,
    submit: {
      label: 'Sign in',
      kind: 'ink',
      run: async () => {
        if (mode === 'token') {
          const value = (tokenField.control as HTMLInputElement).value.trim();
          checkForm([[tokenField, value === '' ? 'Paste the owner token first.' : null]]);
          const res = await login(opts.fetch, value);
          if (!res.ok) throw new Error(res.error);
        } else {
          const user = (username.control as HTMLInputElement).value.trim();
          const pass = (passwordField.control as HTMLInputElement).value;
          checkForm([
            [username, user === '' ? 'Enter your username.' : null],
            [passwordField, pass === '' ? 'Enter your password.' : null],
          ]);
          const res = await loginWithPassword(opts.fetch, user, pass);
          if (!res.ok) throw new Error(res.error);
        }
        opts.toast('Signed back in.');
        opts.onSuccess();
      },
    },
  });
}

/** Account & password: changes the signed-in user's own password. */
export function openPasswordDialog(api: Api, toast: (message: string) => void): void {
  const current = formField('Current password', textInput('', { type: 'password', autocomplete: 'current-password' }), 'Leave empty if you sign in with the owner token and have no password yet.');
  const next = formField('New password', textInput('', { type: 'password', autocomplete: 'new-password' }), 'At least 12 characters.');
  const confirm = formField('Confirm new password', textInput('', { type: 'password', autocomplete: 'new-password' }));
  openDialog(document, {
    title: 'Account & password',
    text: 'Changing your password signs out your other sessions; this browser stays signed in.',
    fields: [current.el, next.el, confirm.el],
    submit: {
      label: 'Change password',
      kind: 'ink',
      run: async () => {
        const cur = (current.control as HTMLInputElement).value;
        const pw = (next.control as HTMLInputElement).value;
        const again = (confirm.control as HTMLInputElement).value;
        checkForm([
          [next, pw.length < 12 ? 'Use at least 12 characters.' : null],
          [confirm, again !== pw ? 'The two passwords do not match.' : null],
        ]);
        await api.changePassword(cur === '' ? null : cur, pw);
        toast('Password changed.');
      },
    },
  });
}
