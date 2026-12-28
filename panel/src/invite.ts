// `/invite` (with `#token=...`, `/invite/<token>` or `?token=...`): the focused invitation card.
// It sits on its own like the sign-in page, with no sidebar or project data, and offers account
// creation for a signed-out invitee or one-click acceptance for a signed-in one.

import { loginWithPassword, requestJson } from './api.ts';
import type { FetchFn } from './api.ts';
import { brandMark } from './brand.ts';
import { h, setText } from './dom.ts';
import { checkForm, formField, textInput } from './form.ts';
import { isErrorBody, parseInvitation } from './schema.ts';
import { safeNext } from './routes.ts';
import type { Invitation } from './types.ts';

const STORE_KEY = 'andaime-invite-token';

export interface InviteEnv {
  readonly root: HTMLElement;
  readonly win: Window;
  readonly fetch: FetchFn;
  readonly navigate: (url: string) => void;
  readonly tokenOverride?: string | null;
}

export interface InvitePage {
  stop(): void;
}

/** The token from `/invite/<token>`, `#token=...`, or `?token=...`. */
export function inviteTokenFrom(loc: Pick<Location, 'pathname' | 'search' | 'hash'>, session: Storage | null): string | null {
  if (loc.pathname.startsWith('/invite/')) {
    const raw = loc.pathname.slice('/invite/'.length).replace(/\/+$/, '');
    if (raw !== '') {
      try {
        return decodeURIComponent(raw);
      } catch {
        return raw;
      }
    }
  }
  const hash = new URLSearchParams(loc.hash.replace(/^#/, ''));
  const fromHash = hash.get('token');
  if (fromHash !== null && fromHash !== '') return fromHash;
  const query = new URLSearchParams(loc.search).get('token');
  if (query !== null && query !== '') return query;
  try {
    return session?.getItem(STORE_KEY) ?? null;
  } catch {
    return null;
  }
}

export function isInvitePath(pathname: string): boolean {
  return pathname === '/invite' || pathname === '/invite/' || pathname.startsWith('/invite/');
}

export function startInvite(env: InviteEnv): InvitePage {
  const { root, win } = env;
  let storage: Storage | null = null;
  try {
    storage = win.sessionStorage;
  } catch {
    storage = null;
  }
  const fromPath = isInvitePath(win.location.pathname) && win.location.pathname.startsWith('/invite/');
  const token = env.tokenOverride ?? inviteTokenFrom(win.location, storage);
  if (token !== null && token !== '' && !fromPath) {
    try {
      storage?.setItem(STORE_KEY, token);
    } catch {
      // sessionStorage may be disabled.
    }
  }
  const clearToken = (): void => {
    try {
      storage?.removeItem(STORE_KEY);
    } catch {
      // Nothing to clear.
    }
  };

  const card = h('form', { class: 'login-card invite-card', novalidate: true });
  const main = h('main', { class: 'login invite-page' }, card);
  // The shell's skip link is not part of the focused invite card.
  root.ownerDocument.querySelector('.skip-link')?.remove();
  root.replaceChildren(main);

  let stopped = false;

  const show = (nodes: readonly (Node | null | false)[]): void => {
    if (stopped) return;
    card.replaceChildren(
      h(
        'div',
        { class: 'login-brand' },
        brandMark(),
        h('span', null, 'andaime'),
      ),
      ...nodes.filter((n): n is Node => n !== null && n !== false),
    );
  };

  const invalid = (message = 'This invitation is no longer valid. Ask the person who invited you for a new link.'): void => {
    clearToken();
    show([
      h('h1', null, 'You’ve been invited to Andaime'),
      h('p', { class: 'err', role: 'alert' }, message),
      h('p', null, 'Ask the person who invited you for a new link.'),
      h('a', { class: 'btn btn-ink', href: '/login' }, 'Go to sign in'),
    ]);
  };

  const checking = (): void => {
    show([
      h('h1', null, 'You’ve been invited to Andaime'),
      h('p', null, 'Checking this invitation…'),
      h('span', { class: 'sk sk-line', 'aria-hidden': 'true' }, 'Checking this invitation…'),
    ]);
  };

  const done = (projectId: string | null, destination?: string): void => {
    clearToken();
    const url = destination ?? (projectId !== null && projectId !== '' ? `/p/${encodeURIComponent(projectId)}/` : '/');
    env.navigate(url);
  };

  const start = async (): Promise<void> => {
    if (token === null || token === '') {
      invalid();
      return;
    }
    checking();
    let signedIn: boolean;
    try {
      const me = await requestJson(env.fetch, 'GET', '/api/auth/me');
      signedIn = me.status >= 200 && me.status < 300;
    } catch {
      signedIn = false;
    }
    if (stopped) return;
    if (signedIn) renderSignedIn();
    else renderSignedOut();
  };

  const renderSignedIn = (): void => {
    const status = h('p', { class: 'err', role: 'alert', hidden: true });
    const accept = h('button', { class: 'btn btn-ink', type: 'button' }, 'Accept invitation');
    const notNow = h('a', { class: 'btn', href: '/' }, 'Not now');
    const signOut = h('button', { class: 'linkbtn', type: 'button' }, 'Sign out');
    const setErr = (msg: string): void => {
      setText(status, msg);
      status.hidden = false;
    };
    accept.addEventListener('click', () => {
      accept.setAttribute('aria-disabled', 'true');
      void requestJson(env.fetch, 'POST', '/api/invitations/accept', { body: { token }, change: true }).then(
        (res) => {
          if (res.status >= 200 && res.status < 300) {
            let projectId: string | null = null;
            if (typeof res.body === 'object' && res.body !== null && 'invitation' in res.body) {
              try {
                const inv: Invitation = parseInvitation(res.body.invitation);
                projectId = inv.project_id;
              } catch {
                projectId = null;
              }
            }
            done(projectId);
          } else {
            accept.removeAttribute('aria-disabled');
            setErr(isErrorBody(res.body) && res.status >= 500 ? res.body.error : 'This invitation is no longer valid. Ask the person who invited you for a new link.');
          }
        },
        () => {
          accept.removeAttribute('aria-disabled');
          setErr('Could not reach the controller.');
        },
      );
    });
    signOut.addEventListener('click', () => {
      try {
        storage?.setItem(STORE_KEY, token ?? '');
      } catch {
        // Ignore.
      }
      void requestJson(env.fetch, 'POST', '/api/logout', { change: true }).then(
        () => {
          env.navigate('/login?next=%2Finvite');
        },
        () => {
          env.navigate('/login?next=%2Finvite');
        },
      );
    });
    show([
      h('h1', null, 'You’ve been invited to Andaime'),
      h('p', null, 'Accept this invitation to join the project. The person who invited you chose your role.'),
      status,
      h('div', { class: 'inv-acts' }, accept, notNow),
      h('p', null, 'Signed in as someone else? ', signOut),
    ]);
    accept.focus();
  };

  const renderSignedOut = (): void => {
    const usernameField = formField('Username', textInput('', { autocomplete: 'username', required: true, spellcheck: 'false', autocapitalize: 'off' }), 'Lowercase letters, digits, dots, hyphens and underscores.');
    const nameField = formField('Display name', textInput('', { autocomplete: 'name', required: true }));
    const pwField = formField('Password', textInput('', { type: 'password', autocomplete: 'new-password', required: true }), 'At least 12 characters.');
    const confirmField = formField('Confirm password', textInput('', { type: 'password', autocomplete: 'new-password', required: true }));
    const error = h('p', { class: 'err', role: 'alert', hidden: true });
    const submit = h('button', { class: 'btn btn-ink', type: 'submit' }, 'Create account and accept');
    const signIn = h('a', { class: 'btn', href: `/login?next=${encodeURIComponent('/invite')}` }, 'Sign in instead');
    card.addEventListener('submit', (ev) => {
      ev.preventDefault();
      const username = (usernameField.control as HTMLInputElement).value.trim();
      const display = (nameField.control as HTMLInputElement).value.trim();
      const password = (pwField.control as HTMLInputElement).value;
      const confirm = (confirmField.control as HTMLInputElement).value;
      try {
        checkForm([
          [usernameField, username === '' ? 'Choose a username.' : !/^[a-z0-9._-]{3,64}$/.test(username.toLowerCase()) ? 'Use 3–64 lowercase letters, digits, dots, hyphens or underscores.' : null],
          [nameField, display === '' ? 'Enter your name.' : null],
          [pwField, password.length < 12 ? 'Use at least 12 characters.' : null],
          [confirmField, confirm !== password ? 'The two passwords do not match.' : null],
        ]);
      } catch (e) {
        setText(error, e instanceof Error ? e.message : String(e));
        error.hidden = false;
        return;
      }
      error.hidden = true;
      submit.setAttribute('aria-disabled', 'true');
      void requestJson(env.fetch, 'POST', '/api/invitations/accept', {
        body: { token, username: username.toLowerCase(), display_name: display, password },
        change: true,
      }).then(
        async (res) => {
          if (res.status < 200 || res.status >= 300) {
            submit.removeAttribute('aria-disabled');
            setText(error, res.status >= 500 && isErrorBody(res.body) ? res.body.error : 'This invitation is no longer valid. Ask the person who invited you for a new link.');
            error.hidden = false;
            return;
          }
          let projectId: string | null = null;
          if (typeof res.body === 'object' && res.body !== null && 'invitation' in res.body) {
            try {
              projectId = parseInvitation(res.body.invitation).project_id;
            } catch {
              projectId = null;
            }
          }
          // Sign the new account in so the invitation lands straight in the project.
          const signed = await loginWithPassword(env.fetch, username.toLowerCase(), password).catch(() => ({ ok: false as const, error: 'Sign-in failed.' }));
          if (signed.ok) {
            done(projectId);
          } else {
            clearToken();
            env.navigate(`/login${projectId === null ? '' : `?next=${encodeURIComponent(`/p/${encodeURIComponent(projectId)}/`)}`}`);
          }
        },
        () => {
          submit.removeAttribute('aria-disabled');
          setText(error, 'Could not reach the controller.');
          error.hidden = false;
        },
      );
    });
    show([
      h('h1', null, 'You’ve been invited to Andaime'),
      h('p', null, 'Create your account to accept the invitation. Use the email address the invitation was sent to.'),
      usernameField.el,
      nameField.el,
      pwField.el,
      confirmField.el,
      error,
      submit,
      h('p', null, signIn),
    ]);
    (usernameField.control as HTMLInputElement).focus();
  };

  void start();

  return {
    stop() {
      stopped = true;
    },
  };
}

/** The post-login destination for an invite round trip. */
export function inviteNext(pathname: string, search: string, hash: string): string {
  return safeNext(`${pathname}${search}${hash}`);
}
