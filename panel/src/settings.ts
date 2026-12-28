// The Settings and security page: the run (goal, done-test, the merge gate's checks), the budget
// per paid provider, the model of each role, the owner's session, and the enrollment tokens that
// let a worker join. The data is the controller's (`GET /api/settings`, then live `settings`
// pushes). Only the tokens are changed here, through the endpoints the CLI's `andaime token` also
// uses; the rest is set in andaime.toml and shown.

import { dialogAct } from './actions.ts';
import { openDialog } from './dialog.ts';
import { h, setHidden, setText } from './dom.ts';
import { checkForm, formField, textArea, textInput } from './form.ts';
import type { Page, PageContext } from './page.ts';
import {
  DEMO_NOW,
  TOKEN_BADGE,
  expiryText,
  labelError,
  parseNumber,
  tokenName,
  tokenSentence,
  tokenState,
  ttlError,
  usesError,
  usesText,
} from './settings-model.ts';
import type { AppState } from './store.ts';
import type { CreatedEnrollToken, EnrollTokenRow, SettingsPage } from './types.ts';
import { createErrorBanner } from './views/banners.ts';
import { createListbox } from './views/listbox.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createBudgetSection, createRolesSection, createRunSection, createSearchSection } from './views/settings-sections.ts';

/** Row height of the enrollment tokens: two lines. */
export const TOKEN_ROW_H = 56;

const LEAD = 'What the run builds and spends, which models it calls, and who may join it. Tokens are made here; the rest is only shown: it is set in andaime.toml, or with the project.';

export function createSettings(ctx: PageContext): Page {
  let page: SettingsPage | null = null;
  let error: string | null = null;
  let signedIn: string | null = null;
  let permissionSig = '';
  const utc = ctx.demo;
  /** The sample run's tokens are read at the moment it shows, so they read the same any day. */
  const now = (): number => (ctx.demo ? DEMO_NOW : ctx.now());

  const header = createLeadHeader('Settings and security', ctx.demo);
  const errorBanner = createErrorBanner('Could not load the settings.', ctx.retry);

  const run = createRunSection();
  const budget = createBudgetSection();
  const roles = createRolesSection();
  const search = createSearchSection();

  const signedInEl = h('p', { class: 'pd-text' }, h('span', { class: 'skel' }, 'Signed in as owner · token'));
  const signOut = h('button', { class: 'btn self-start', type: 'button' }, 'Sign out');
  signOut.addEventListener('click', ctx.signOut);
  const owner = h(
    'section',
    { class: 'panel set-owner', 'aria-labelledby': 'owner-h' },
    h('h2', { id: 'owner-h' }, 'Owner'),
    signedInEl,
    h('p', { class: 'note' }, 'The owner signs in with the owner token, the people they invite with a name and a password. A session lasts 30 days on this browser; signing out ends it now.'),
    signOut,
  );

  const newToken = h('button', { class: 'btn btn-ink', type: 'button' }, 'New token');
  newToken.addEventListener('click', () => {
    createToken();
  });
  const tokens = createListbox<EnrollTokenRow>({
    label: 'Enrollment tokens, newest first',
    idPrefix: 'tok',
    className: 'toks',
    rowHeight: TOKEN_ROW_H,
    heads: [],
    cells: [
      { cls: 'c-name', text: tokenName },
      { cls: 'c-state', text: (t) => TOKEN_BADGE[tokenState(t, now())].text, badge: (t) => TOKEN_BADGE[tokenState(t, now())].cls },
      { cls: 'c-uses mono', text: usesText },
      { cls: 'c-exp', text: (t) => expiryText(t, now()) },
    ],
    key: (t) => t.id,
    rowLabel: (t) => tokenSentence(t, now(), utc),
    onPick: showToken,
    skeleton: ['compose-lab', 'Active', '2 of 5 uses', 'Expires in 6 days'],
  });
  const tokensSec = h(
    'section',
    { class: 'panel set-tokens', 'aria-labelledby': 'tok-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'tok-h' }, 'Enrollment tokens'), newToken),
    h('p', { class: 'note' }, 'A worker joins the machine with a token. The token is shown once, when it is made; revoke one you no longer need.'),
    tokens.el,
  );

  const webBadge = h('span', { class: 'badge' }, 'Not configured');
  const webLine = h('p', { class: 'pd-text mono' }, 'No proxy configured.');
  const webSec = h(
    'section',
    { class: 'panel set-web', 'aria-labelledby': 'web-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'web-h' }, 'Web browsing proxy'), webBadge),
    webLine,
    h('p', { class: 'note' }, 'web_fetch and browse send their traffic through this proxy. Credentials stay in the named environment variable and are never shown here or stored in the config.'),
  );

  const el = h(
    'div',
    { class: 'page page-settings' },
    header.el,
    errorBanner.el,
    h('div', { class: 'row' }, run.el, budget.el),
    roles.el,
    search.el,
    h('div', { class: 'row' }, tokensSec, owner),
    webSec,
  );

  function render(): void {
    const p = page;
    errorBanner.update(error);
    header.setLead(LEAD, p === null);
    const canManage = ctx.can('controller.manage');
    run.update(p?.run ?? null);
    budget.update(p?.budget ?? null);
    roles.update(p?.roles ?? null);
    search.update(p?.search ?? null);
    owner.classList.toggle('busy', signedIn === null);
    const text = signedInEl.firstElementChild ?? signedInEl;
    if (signedIn !== null) setText(text, `Signed in as ${signedIn}.`);
    tokens.update(p?.tokens ?? null, 'No tokens yet. Make one to enroll a worker.');
    const web = p?.web_proxy ?? null;
    setText(webBadge, web?.configured ? 'Configured' : 'Not configured');
    webBadge.className = `badge${web?.configured ? ' b-thinking' : ''}`;
    if (web?.configured) {
      const host = web.host ?? 'proxy';
      const where = web.port !== null ? `${host}:${web.port}` : host;
      const src = web.env ? ` · from ${web.env}` : '';
      setText(webLine, `${where} · ${web.session_ttl_secs}s sticky sessions${src}`);
    } else {
      setText(webLine, web?.env ? `Not set: put the proxy URL in ${web.env} in the controller environment.` : 'No proxy configured.');
    }
    setHidden(newToken, p === null || !canManage);
  }

  /** `like`: a token whose label and uses to start from. */
  function createToken(like: EnrollTokenRow | null = null): void {
    if (page === null) return;
    if (!ctx.can('controller.manage')) {
      ctx.toast(ctx.deny('controller.manage'));
      return;
    }
    const label = formField('Label', textInput(like?.label ?? '', { maxlength: 64 }), 'Which worker it is for, such as rack-2; optional.');
    const uses = formField('Uses', textInput(String(like?.max_uses ?? 1), { inputmode: 'numeric' }), 'How many workers may enroll with it.');
    const hours = formField('Valid for, hours', textInput('24', { inputmode: 'decimal' }), 'From 0.05 (3 minutes) to 8760 (a year).');
    let made: CreatedEnrollToken | null = null;
    const d = openDialog(document, {
      title: 'New enrollment token',
      text: 'The token is shown once, next. Send it to the worker’s install script on its standard input, never as an argument.',
      fields: [label.el, uses.el, hours.el],
      submit: {
        label: 'Make token',
        kind: 'ink',
        run: async () => {
          checkForm([
            [label, labelError(label.control.value)],
            [uses, usesError(uses.control.value)],
            [hours, ttlError(hours.control.value)],
          ]);
          await dialogAct(ctx, async () => {
            made = await ctx.api.createEnrollToken({
              label: label.control.value.trim(),
              uses: parseNumber(uses.control.value),
              ttl_hours: parseNumber(hours.control.value),
            });
            return `Made token ${tokenName(made.row)}.`;
          });
        },
      },
    });
    // Once this dialog is gone and the focus is back on New token, so it goes back there again
    // when the token's dialog closes.
    d.el.addEventListener('close', () => {
      if (made) showSecret(made.token, made.row);
    });
  }

  function showSecret(token: string, row: EnrollTokenRow): void {
    const value = textArea(token, 3, true);
    value.readOnly = true;
    const field = formField('Token', value, 'Copy it now: it is not shown again.');
    openDialog(document, {
      title: `Token ${tokenName(row)}`,
      text: `${usesText(row)}; ${expiryText(row, now()).toLowerCase()}.`,
      fields: [field.el],
      more: [
        {
          label: 'Copy',
          run: async () => {
            // The clipboard needs HTTPS (or localhost); without it, the text is selected to copy.
            if (!('clipboard' in navigator)) {
              value.select();
              throw new Error('This browser does not let the page copy here: the token is selected, copy it with Ctrl+C.');
            }
            await navigator.clipboard.writeText(token);
            ctx.toast('Copied the token.');
          },
        },
      ],
      submit: { label: 'Done', kind: 'ink', run: () => Promise.resolve() },
    });
    value.select();
  }

  function showToken(t: EnrollTokenRow): void {
    const state = tokenState(t, now());
    const dl = h(
      'dl',
      { class: 'kv' },
      h('dt', null, 'State'),
      h('dd', null, TOKEN_BADGE[state].text),
      h('dt', null, 'Uses'),
      h('dd', null, usesText(t)),
      h('dt', null, 'Expiry'),
      h('dd', null, expiryText(t, now())),
      h('dt', null, 'Id'),
      h('dd', { class: 'mono' }, t.id),
    );
    if (!ctx.can('controller.manage')) {
      openDialog(document, {
        title: `Token ${tokenName(t)}`,
        text: 'Tokens are read-only for your role.',
        fields: [dl],
        submit: { label: 'Close', kind: 'ink', run: () => Promise.resolve() },
      });
      return;
    }
    if (state !== 'active') {
      let again = false;
      const d = openDialog(document, {
        title: `Token ${tokenName(t)}`,
        text: 'It can enroll no more workers; the workers that enrolled with it stay.',
        fields: [dl],
        submit: {
          label: 'New token like it',
          kind: 'ink',
          run: () => {
            again = true;
            return Promise.resolve();
          },
        },
      });
      // Once this dialog is gone, so the focus goes back to the list after the next one.
      d.el.addEventListener('close', () => {
        if (again) createToken(t);
      });
      return;
    }
    openDialog(document, {
      title: `Token ${tokenName(t)}`,
      text: 'Revoking it stops new enrollments with it; workers that enrolled with it stay.',
      fields: [dl],
      submit: {
        label: 'Revoke',
        kind: 'bad',
        run: () =>
          dialogAct(ctx, async () => {
            await ctx.api.revokeEnrollToken(t.id);
            return `Revoked ${tokenName(t)}.`;
          }),
      },
    });
  }

  // The loading state, until the first update brings data.
  render();

  return {
    el,
    heading: header.heading,
    update(state: AppState) {
      const who = state.overview?.controller.signed_in ?? null;
      const sig = ctx.can('controller.manage') ? 'manage' : 'read';
      if (state.settings === page && state.settingsError === error && who === signedIn && sig === permissionSig) return;
      page = state.settings;
      error = state.settingsError;
      signedIn = who;
      permissionSig = sig;
      render();
    },
    destroy() {
      tokens.destroy();
    },
  };
}
