// The project's Members page and the dialogs it shares with `/access`: invite, role change and
// remove/leave. Invite links are kept for the current session so Copy link also works from the
// pending list; only the hash of an invitation's token is stored on the controller.

import type { Api } from './api.ts';
import { field, openDialog } from './dialog.ts';
import { h, setHidden, setText } from './dom.ts';
import { checkForm, formField, textInput } from './form.ts';
import { inviteLink, roleDescription } from './members-model.ts';
import type { Page, PageContext } from './page.ts';
import { projectRoleLabel } from './permissions-model.ts';
import { createErrorBanner } from './views/banners.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createMembersPanel } from './views/members-panel.ts';
import type { MembersPanelModel } from './views/members-panel.ts';
import type { AppState } from './store.ts';
import type { Invitation, Member, ProjectRole } from './types.ts';

const links = new Map<string, string>();

export function rememberInviteLink(id: string, link: string): void {
  links.set(id, link);
}

export function inviteLinkFor(id: string): string | null {
  return links.get(id) ?? null;
}

/** Copies text, falling back to selecting it when the clipboard API is unavailable. */
export async function copyText(text: string, fallbackSelect?: () => void): Promise<void> {
  if (typeof navigator === 'undefined' || !('clipboard' in navigator)) {
    fallbackSelect?.();
    if (fallbackSelect === undefined) throw new Error('This browser does not let the page copy here.');
    return;
  }
  await navigator.clipboard.writeText(text);
}

export interface DialogCommon {
  readonly api: Api;
  readonly toast: (message: string) => void;
  readonly project: string;
  readonly projectName: string;
  readonly isAdmin: boolean;
  readonly onDone: () => void;
}

function roleOptions(current?: ProjectRole, includeOwner = false): readonly ProjectRole[] {
  const base: ProjectRole[] = ['viewer', 'auditor', 'developer', 'operator', ...(includeOwner ? (['owner'] as const) : [])];
  return current !== undefined && !base.includes(current) ? [current, ...base] : base;
}

function roleChoices(name: string, roles: readonly ProjectRole[], projectName: string, current?: ProjectRole): HTMLElement {
  const fieldset = h('fieldset', { class: 'chk' });
  fieldset.append(h('legend', null, 'Role'));
  for (const role of roles) {
    const id = `role-${name}-${role}`;
    const input = h('input', { type: 'radio', name, id, value: role });
    input.checked = current === role;
    const label = h(
      'label',
      { class: 'chk-opt', for: id },
      h('span', { class: 'chk-l' }, input, h('strong', null, projectRoleLabel(role))),
      h('span', { class: 'chk-d' }, roleDescription(role, projectName)),
    );
    fieldset.append(label);
  }
  if (current === undefined) {
    const first = fieldset.querySelector<HTMLInputElement>('input[type="radio"]');
    if (first) first.checked = true;
  }
  return fieldset;
}

function selectedRole(root: ParentNode, name: string): ProjectRole {
  const checked = root.querySelector<HTMLInputElement>(`input[name="${name}"]:checked`);
  return (checked?.value ?? 'viewer') as ProjectRole;
}

/** Invite to a project: email + role, then the link in a result dialog. */
export function openInviteDialog(common: DialogCommon): void {
  const email = formField('Email', textInput('', { type: 'email', autocomplete: 'email', required: true }), 'They’ll sign in or create an account with this email.');
  const roles = roleOptions(undefined, common.isAdmin);
  const roleBox = roleChoices('invite-role', roles, common.projectName);
  let created: Invitation | null = null;
  let token: string | null = null;
  const d = openDialog(document, {
    title: `Invite to ${common.projectName}`,
    fields: [email.el, roleBox],
    submit: {
      label: 'Create invitation',
      kind: 'ink',
      run: async () => {
        const value = (email.control as HTMLInputElement).value.trim();
        checkForm([[email, value === '' ? 'Enter the email to invite.' : !value.includes('@') ? 'Enter a valid email address.' : null]]);
        const role = selectedRole(roleBox, 'invite-role');
        const createdInvite = await common.api.createProjectInvitation(common.project, { email: value, project_role: role });
        created = createdInvite.invitation;
        token = createdInvite.token;
        const link = inviteLink(createdInvite.token);
        rememberInviteLink(created.id, link);
        common.toast(`Invited ${value}.`);
        common.onDone();
      },
    },
  });
  d.el.addEventListener('close', () => {
    if (created !== null && token !== null) showInviteResult(common, created, inviteLink(token));
  });
}

export function showInviteResult(common: DialogCommon, inv: Invitation, link: string, title = `Invitation to ${common.projectName}`): void {
  const input = h('input', { class: 'inp mono callbox', type: 'text', readonly: true, 'aria-label': 'Invite link' });
  input.value = link;
  const status = h('span', { class: 'sr-only', role: 'status' });
  const copy = h('button', { class: 'btn', type: 'button' }, 'Copy link');
  const markCopied = (): void => {
    setText(status, 'Copied');
    common.toast('Copied the invite link.');
  };
  copy.addEventListener('click', () => {
    void copyText(link, () => {
      input.focus();
      input.select();
      setText(status, 'The link is selected.');
    }).then(markCopied, (e: unknown) => {
      common.toast(e instanceof Error ? e.message : 'Could not copy the link.');
    });
  });
  input.addEventListener('focus', () => {
    input.select();
  });
  const target = inv.email ?? inv.target_username ?? 'the invited person';
  openDialog(document, {
    title,
    text: `Send this single-use link to ${target}. It expires and is shown only once.`,
    fields: [field('Invite link', input), h('div', { class: 'inv-copy' }, copy, status)],
    submit: { label: 'Done', kind: 'ink', run: () => Promise.resolve() },
  });
  input.focus();
  input.select();
}

/** Role change with the capability descriptions, for a project member. */
export function openRoleChangeDialog(
  common: DialogCommon,
  member: Member,
  onSaved?: (role: ProjectRole) => void,
): void {
  const name = member.display_name ?? member.username ?? member.user_id;
  const roles = roleOptions(member.role, common.isAdmin);
  const box = roleChoices('change-role', roles, common.projectName, member.role);
  openDialog(document, {
    title: `Role for ${name}`,
    text: 'Changes apply immediately, including to sessions they have open.',
    fields: [box],
    submit: {
      label: 'Save role',
      kind: 'ink',
      run: async () => {
        const role = selectedRole(box, 'change-role');
        const label = projectRoleLabel(role);
        const article = /^[aeiou]/i.test(label) ? 'an' : 'a';
        await common.api.updateProjectMember(common.project, member.user_id, role);
        common.toast(`${name} is now ${article} ${label} on ${common.projectName}.`);
        common.onDone();
        onSaved?.(role);
      },
    },
  });
}

/** Remove a member (or leave the project). */
export function openRemoveDialog(common: DialogCommon, member: Member, isSelf: boolean): void {
  const name = member.display_name ?? member.username ?? member.user_id;
  openDialog(document, {
    title: isSelf ? `Leave ${common.projectName}?` : `Remove ${name}?`,
    text: 'They lose access immediately. Their past actions stay in the project’s activity.',
    submit: {
      label: isSelf ? 'Leave project' : 'Remove from project',
      kind: 'bad',
      run: async () => {
        await common.api.removeProjectMember(common.project, member.user_id);
        common.toast(isSelf ? `You left ${common.projectName}.` : `${name} was removed from ${common.projectName}.`);
        common.onDone();
      },
    },
  });
}

/** Revoke an invitation (no confirmation required). */
export async function revokeInvite(common: Omit<DialogCommon, 'project' | 'projectName' | 'isAdmin'>, inv: Invitation): Promise<void> {
  try {
    await common.api.revokeInvitation(inv.id);
    common.toast('Invitation revoked.');
    common.onDone();
  } catch (e) {
    common.toast(`Could not revoke the invitation: ${e instanceof Error ? e.message : String(e)}`);
  }
}

/** Copies an invitation's remembered link; returns false when this session never saw it. */
export async function copyInvite(
  id: string,
  toast: (message: string) => void,
): Promise<boolean> {
  const link = inviteLinkFor(id);
  if (link === null) return false;
  try {
    await copyText(link);
    toast('Copied the invite link.');
  } catch (e) {
    toast(e instanceof Error ? e.message : 'Could not copy the invite link.');
  }
  return true;
}

export function createMembers(ctx: PageContext): Page {
  const header = createLeadHeader('Members', ctx.demo);
  const inviteBtn = h('button', { class: 'btn btn-ink', type: 'button' }, 'Invite member');
  header.right.append(inviteBtn);
  const errorBanner = createErrorBanner('Could not load this page.', ctx.retry);
  const noAccess = h(
    'section',
    { class: 'panel no-access' },
    h('h2', null, 'You don’t have access to this page'),
    h('p', { class: 'note' }, 'Only the project’s Operators, Owners and global Admins can see its members.'),
    h('a', { class: 'btn self-start', href: ctx.href('/') }, 'Back to Overview'),
  );

  const common = (): DialogCommon => ({
    api: ctx.api,
    toast: ctx.toast,
    project: ctx.project ?? '',
    projectName: ctx.projectName ?? ctx.project ?? 'this project',
    isAdmin: ctx.perms.me?.global_role === 'admin',
    onDone: () => {
      ctx.loadMembers();
      ctx.loadProjectInvites();
    },
  });

  inviteBtn.addEventListener('click', () => {
    if (ctx.project === null) return;
    openInviteDialog(common());
  });

  const panel = createMembersPanel({
    onRetryMembers: () => {
      ctx.loadMembers();
    },
    onRetryInvites: () => {
      ctx.loadProjectInvites();
    },
    onChangeRole: (m) => {
      openRoleChangeDialog(common(), m);
    },
    onRemove: (m) => {
      const self = ctx.perms.me?.user?.id === m.user_id;
      openRemoveDialog(common(), m, self);
    },
    onRevokeInvite: (inv) => {
      void revokeInvite(common(), inv);
    },
    onCopyInvite: (inv) => {
      void copyInvite(inv.id, ctx.toast);
    },
  });

  const el = h('div', { class: 'page page-members' }, header.el, errorBanner.el, panel.el, noAccess);

  const render = (state: AppState): void => {
    const allowed = ctx.can('members.view');
    noAccess.hidden = allowed;
    panel.el.hidden = !allowed;
    header.el.hidden = !allowed;
    errorBanner.update(null);
    if (!allowed) return;
    header.setLead(`The people who can see and act on ${ctx.projectName ?? 'this project'}.`, false);
    setHidden(inviteBtn, !ctx.can('members.invite'));
    const project = ctx.project ?? '';
    const members = state.projectMembers?.project === project ? state.projectMembers.members : null;
    const membersError = state.projectMembersError;
    const invites = state.projectInvites?.project === project ? state.projectInvites.invitations : null;
    const invitesError = state.projectInvitesError;
    const model: MembersPanelModel = {
      project,
      projectName: ctx.projectName ?? project,
      members,
      membersError,
      invites,
      invitesError,
      now: ctx.now(),
      canManage: ctx.can('members.manage'),
      canInvite: ctx.can('members.invite'),
      isAdmin: ctx.perms.me?.global_role === 'admin',
      currentUserId: ctx.perms.me?.user?.id ?? null,
      hasInviteLink: (i) => inviteLinkFor(i.id) !== null,
    };
    panel.update(model);
  };

  if (ctx.can('members.view')) {
    ctx.loadMembers();
    ctx.loadProjectInvites();
  }

  return {
    el,
    heading: header.heading,
    update(state) {
      render(state);
    },
    destroy() {
      // No timers.
    },
  };
}
