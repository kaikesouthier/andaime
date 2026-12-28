// The shared Members + Pending invitations panels: used by `/p/<project>/members` and by the
// Project access section of `/access`. Responsive: a real table on wide containers that becomes
// stacked cards when the page container is narrower than 560px.

import { h, setAttr, setHidden, setText } from '../dom.ts';
import {
  assignableProjectRoles,
  invitationExpiry,
  invitationTarget,
  isPendingInvitation,
  memberEmail,
  memberRule,
  roleDescription,
} from '../members-model.ts';
import { globalRoleLabel, monogram, roleBadge } from '../permissions-model.ts';
import type { Invitation, Member } from '../types.ts';

export interface MembersPanelModel {
  readonly project: string;
  readonly projectName: string;
  readonly members: readonly Member[] | null;
  readonly membersError: string | null;
  readonly invites: readonly Invitation[] | null;
  readonly invitesError: string | null;
  readonly now: number;
  readonly canManage: boolean;
  readonly canInvite: boolean;
  readonly isAdmin: boolean;
  readonly currentUserId: string | null;
  readonly inviteButton?: HTMLElement | null;
  readonly hasInviteLink: (i: Invitation) => boolean;
}

export interface MembersPanelActions {
  readonly onRetryMembers: () => void;
  readonly onRetryInvites: () => void;
  readonly onChangeRole: (m: Member) => void;
  readonly onRemove: (m: Member) => void;
  readonly onRevokeInvite: (i: Invitation) => void;
  readonly onCopyInvite: (i: Invitation) => void;
}

export interface MembersPanel {
  readonly el: HTMLElement;
  update(model: MembersPanelModel): void;
}

function lastSeen(m: Member, now: number): string {
  if (m.last_login_at === null || m.last_login_at === undefined) return '—';
  const ms = now - m.last_login_at;
  if (ms < 60_000) return 'now';
  if (ms < 3_600_000) return `${String(Math.max(1, Math.floor(ms / 60_000)))} min ago`;
  if (ms < 86_400_000) return `${String(Math.floor(ms / 3_600_000))} h ago`;
  return new Date(m.last_login_at).toLocaleDateString();
}

export function createMembersPanel(actions: MembersPanelActions): MembersPanel {
  const memberTitle = h('h2');
  const memberHead = h('div', { class: 'ph wrap' }, memberTitle);
  const memberAlert = h('div', { class: 'alert', role: 'alert' });
  setHidden(memberAlert, true);
  const memberAlertText = h('span');
  const memberRetry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  memberRetry.addEventListener('click', actions.onRetryMembers);
  memberAlert.append(h('strong', null, 'Could not load the members.'), memberAlertText, memberRetry);

  const tbody = h('tbody');
  const table = h(
    'table',
    { class: 't mem-tbl', 'aria-label': 'Members' },
    h(
      'thead',
      null,
      h(
        'tr',
        null,
        h('th', { scope: 'col' }, 'Name'),
        h('th', { scope: 'col' }, 'Role'),
        h('th', { scope: 'col' }, 'Last seen'),
        h('th', { scope: 'col' }, 'Actions'),
      ),
    ),
    tbody,
  );
  const tblWrap = h('div', { class: 'tbl-x mem-x' }, table);
  const memberSk = h(
    'div',
    { class: 'mem-sk', 'aria-hidden': 'true' },
    [1, 2, 3].map(() =>
      h('div', { class: 'mem-sk-row' }, h('span', { class: 'av av-sk' }), h('span', { class: 'skel' }, 'Name · email@example.com'), h('span', { class: 'skel' }, 'Developer')),
    ),
  );
  const memberEmpty = h('p', { class: 'empty' }, 'No members yet.');
  const membersSec = h('section', { class: 'panel mem-panel', 'aria-labelledby': 'members-h' }, memberHead, memberAlert, tblWrap, memberSk, memberEmpty);

  const inviteBody = h('div', { class: 'inv-body' });
  const inviteAlert = h('div', { class: 'alert', role: 'alert' });
  setHidden(inviteAlert, true);
  const inviteAlertText = h('span');
  const inviteRetry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  inviteRetry.addEventListener('click', actions.onRetryInvites);
  inviteAlert.append(h('strong', null, 'Could not load the invitations.'), inviteAlertText, inviteRetry);
  const invitesSec = h(
    'section',
    { class: 'panel inv-panel', 'aria-labelledby': 'invites-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'invites-h' }, 'Pending invitations')),
    inviteAlert,
    inviteBody,
    h('p', { class: 'note' }, 'Invitations are single-use links that expire.'),
  );

  const el = h('div', { class: 'members-wrap' }, h('div', { class: 'row' }, membersSec, invitesSec));
  const memberTitleText = 'Members';

  return {
    el,
    update(model) {
      setText(memberTitle, memberTitleText);
      setAttr(memberTitle, 'id', 'members-h');
      table.setAttribute('aria-label', `Members of ${model.projectName}`);
      // The invite button (when supplied) sits in the Members panel header.
      if (model.inviteButton !== undefined && model.inviteButton !== null && model.inviteButton.parentElement !== memberHead) {
        memberHead.append(model.inviteButton);
      }
      if (model.inviteButton !== undefined && model.inviteButton !== null) setHidden(model.inviteButton, !model.canInvite);
      setHidden(memberAlert, model.membersError === null);
      if (model.membersError !== null) setText(memberAlertText, model.membersError);
      const loading = model.members === null && model.membersError === null;
      setHidden(memberSk, !loading);
      setHidden(tblWrap, loading || model.members === null || model.members.length === 0 || model.membersError !== null);
      const memberCount = model.members?.length ?? -1;
      setHidden(memberEmpty, loading || memberCount !== 0);

      tbody.replaceChildren();
      if (model.members !== null) {
        const ownerCount = model.members.filter((m) => m.role === 'owner').length;
        for (const m of model.members) {
          const name = m.display_name ?? m.username ?? m.user_id;
          const rule = memberRule({
            canManage: model.canManage,
            isAdmin: model.isAdmin,
            currentUserId: model.currentUserId,
            member: m,
            ownerCount,
          });
          const av = h('span', { class: 'av', 'aria-hidden': 'true' }, monogram(name));
          const email = memberEmail(m);
          const nameCell = h(
            'th',
            { scope: 'row', class: 'mem-name-cell' },
            h('span', { class: 'mem-name' }, av, h('span', { class: 'mem-txt' }, h('strong', null, name), h('span', { class: 'note' }, email !== '' ? email : m.username ?? m.user_id))),
          );
          let roleControl: HTMLElement;
          if (rule.allowed) {
            const roles = assignableProjectRoles(model.isAdmin);
            const options = roles.includes(m.role) ? roles : [m.role, ...roles];
            const select = h(
              'select',
              { class: 'inp mem-role-sel', 'aria-label': `Role for ${name}` },
              options.map((r) => h('option', { value: r }, roleLabel(r))),
            );
            select.value = m.role;
            select.title = roleDescription(m.role, model.projectName);
            select.addEventListener('change', () => {
              select.value = m.role;
              actions.onChangeRole(m);
            });
            roleControl = select;
          } else {
            roleControl = roleBadge(m.role);
            if (rule.reason !== null && model.canManage) {
              roleControl.title = rule.reason;
            }
          }
          const roleCell = h('td', { 'data-label': 'Role', class: 'mem-role-cell' }, roleControl);
          const seenCell = h('td', { 'data-label': 'Last seen', class: 'mem-seen-cell' }, lastSeen(m, model.now));
          const canShowRemove = model.canManage && (rule.allowed || (rule.reason !== null && model.isAdmin && m.role !== 'owner' && m.user_id !== model.currentUserId));
          const isSelf = model.currentUserId !== null && m.user_id === model.currentUserId;
          let remove: HTMLButtonElement | null = null;
          if (model.canManage && (rule.allowed || m.role === 'owner' || isSelf)) {
            remove = h('button', { class: 'btn mem-remove', type: 'button' }, isSelf ? 'Leave project' : 'Remove');
            remove.setAttribute('aria-label', isSelf ? 'Leave project' : `Remove ${name} from project`);
            if (!rule.allowed) {
              setAttr(remove, 'aria-disabled', 'true');
              if (rule.reason !== null) setAttr(remove, 'title', rule.reason);
              remove.addEventListener('click', () => {
                // Disabled with a reason: keep focusable and announce through the title.
              });
            } else {
              remove.addEventListener('click', () => {
                actions.onRemove(m);
              });
            }
          } else if (canShowRemove) {
            remove = null;
          }
          const actionCell = h('td', { 'data-label': 'Actions', class: 'mem-act-cell' }, remove);
          tbody.append(h('tr', { 'data-member': m.user_id }, nameCell, roleCell, seenCell, actionCell));
        }
      }

      // Pending invitations.
      setHidden(inviteAlert, model.invitesError === null);
      if (model.invitesError !== null) setText(inviteAlertText, model.invitesError);
      inviteBody.replaceChildren();
      if (model.invites === null && model.invitesError === null) {
        inviteBody.append(
          h(
            'div',
            { class: 'mem-sk', 'aria-hidden': 'true' },
            [1, 2].map(() => h('div', { class: 'mem-sk-row' }, h('span', { class: 'skel' }, 'person@example.com · Developer · expires in 6 days'))),
          ),
        );
      } else if (model.invites !== null) {
        const pending = model.invites.filter((i) => isPendingInvitation(i, model.now));
        if (pending.length === 0) {
          inviteBody.append(h('p', { class: 'empty' }, 'No pending invitations.'));
        } else {
          const list = h('ul', { class: 'inv-list', 'aria-label': 'Pending invitations' });
          for (const inv of pending) {
            const target = invitationTarget(inv);
            const role = inv.project_role ?? inv.global_role ?? 'viewer';
            const badge = roleBadge(role, { system: inv.global_role === 'admin' });
            const info = h(
              'div',
              { class: 'inv-info' },
              h('strong', { class: 'inv-target' }, target),
              h('span', { class: 'inv-meta' }, badge, ` · ${invitationExpiry(inv.expires_at, model.now)}`),
            );
            const acts = h('div', { class: 'inv-acts' });
            if (model.hasInviteLink(inv)) {
              const copy = h('button', { class: 'btn', type: 'button' }, 'Copy link');
              copy.setAttribute('aria-label', `Copy invite link for ${target}`);
              copy.addEventListener('click', () => {
                actions.onCopyInvite(inv);
              });
              acts.append(copy);
            }
            const revoke = h('button', { class: 'btn', type: 'button' }, 'Revoke');
            revoke.setAttribute('aria-label', `Revoke invitation for ${target}`);
            revoke.addEventListener('click', () => {
              actions.onRevokeInvite(inv);
            });
            acts.append(revoke);
            list.append(h('li', { class: 'inv', 'data-invite': inv.id }, info, acts));
          }
          inviteBody.append(list);
        }
      }
    },
  };
}

function roleLabel(role: string): string {
  return role === 'owner' ? 'Owner' : role === 'operator' ? 'Operator' : role === 'developer' ? 'Developer' : role === 'viewer' ? 'Viewer' : role === 'auditor' ? 'Auditor' : role === 'admin' ? 'Admin' : role === 'member' ? 'Member' : globalRoleLabel(role as never);
}
