// The controller-wide People and access page (`/access`, global Admin/Owner only): people with
// their global roles and project memberships, pending invitations across projects, the shared
// Members panel for any project, and the controller audit/activity feed.

import { field, openDialog, select } from './dialog.ts';
import { h, setHidden, setText } from './dom.ts';
import {
  copyInvite as copyInvitationLink,
  inviteLinkFor,
  openInviteDialog,
  openRemoveDialog,
  openRoleChangeDialog,
  revokeInvite,
  showInviteResult,
} from './members.ts';
import type { DialogCommon } from './members.ts';
import { GLOBAL_ROLES, globalRoleDescription, invitationExpiry, invitationTarget, isPendingInvitation } from './members-model.ts';
import type { Page, PageContext } from './page.ts';
import { globalRoleLabel, monogram, roleBadge } from './permissions-model.ts';
import type { AppState } from './store.ts';
import type { GlobalRole, Invitation, Member, UserRow } from './types.ts';
import { createActivityList } from './views/activity-list.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createMembersPanel } from './views/members-panel.ts';

function globalChoices(name: string, current: GlobalRole, canGrantAdmin: boolean): HTMLElement {
  const fieldset = h('fieldset', { class: 'chk' });
  fieldset.append(h('legend', null, 'Global role'));
  const roles = GLOBAL_ROLES.filter((r) => r !== 'admin' || canGrantAdmin || r === current);
  for (const role of roles) {
    const id = `grole-${name}-${role}`;
    const input = h('input', { type: 'radio', name, id, value: role });
    input.checked = current === role;
    fieldset.append(
      h(
        'label',
        { class: 'chk-opt', for: id },
        h('span', { class: 'chk-l' }, input, h('strong', null, globalRoleLabel(role))),
        h('span', { class: 'chk-d' }, globalRoleDescription(role)),
      ),
    );
  }
  return fieldset;
}

function lastSeen(u: UserRow, now: number): string {
  if (u.last_login_at === null) return '—';
  const ms = now - u.last_login_at;
  if (ms < 60_000) return 'now';
  if (ms < 3_600_000) return `${String(Math.max(1, Math.floor(ms / 60_000)))} min ago`;
  if (ms < 86_400_000) return `${String(Math.floor(ms / 3_600_000))} h ago`;
  return new Date(u.last_login_at).toLocaleDateString();
}

export function createAccess(ctx: PageContext): Page {
  const header = createLeadHeader('People and access', ctx.demo);
  const noAccess = h(
    'section',
    { class: 'panel no-access' },
    h('h2', null, 'You don’t have access to this page'),
    h('p', { class: 'note' }, 'People and access is for controller Admins.'),
    h('a', { class: 'btn self-start', href: ctx.href('/') }, 'Back to Overview'),
  );

  // People panel.
  const peopleBody = h('tbody');
  const peopleTable = h(
    'table',
    { class: 't people-tbl', 'aria-label': 'People' },
    h(
      'thead',
      null,
      h(
        'tr',
        null,
        h('th', { scope: 'col' }, 'Name'),
        h('th', { scope: 'col' }, 'Global role'),
        h('th', { scope: 'col' }, 'Projects'),
        h('th', { scope: 'col' }, 'Last seen'),
        h('th', { scope: 'col' }, 'Actions'),
      ),
    ),
    peopleBody,
  );
  const peopleAlert = h('div', { class: 'alert', role: 'alert' });
  setHidden(peopleAlert, true);
  const peopleAlertText = h('span');
  const peopleRetry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  peopleRetry.addEventListener('click', () => {
    ctx.loadUsers();
    ctx.loadAccess();
  });
  peopleAlert.append(h('strong', null, 'Could not load the people.'), peopleAlertText, peopleRetry);
  const peopleSk = h('div', { class: 'mem-sk', 'aria-hidden': 'true' }, [1, 2, 3].map(() => h('div', { class: 'mem-sk-row' }, h('span', { class: 'av av-sk' }), h('span', { class: 'skel' }, 'Dana Kim · dana@example.com · Admin'))));
  const peopleEmpty = h('p', { class: 'empty' }, 'No other users yet. Invite people from a project’s Members page.');
  const peopleTblX = h('div', { class: 'tbl-x' }, peopleTable);
  const peopleSec = h(
    'section',
    { class: 'panel people-panel', 'aria-labelledby': 'people-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'people-h' }, 'People')),
    peopleAlert,
    peopleTblX,
    peopleSk,
    peopleEmpty,
  );

  // Invitations panel.
  const inviteFilter = select([['', 'All projects']]);
  const inviteFilterField = field('Project', inviteFilter);
  inviteFilterField.classList.add('inv-filter');
  const invitesBody = h('div', { class: 'inv-body' });
  const invitesAlert = h('div', { class: 'alert', role: 'alert' });
  setHidden(invitesAlert, true);
  const invitesAlertText = h('span');
  const invitesRetry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  invitesRetry.addEventListener('click', () => {
    ctx.loadAccess();
    ctx.loadUserInvites();
  });
  invitesAlert.append(h('strong', null, 'Could not load the invitations.'), invitesAlertText, invitesRetry);
  const invitesSec = h(
    'section',
    { class: 'panel inv-panel access-invites', 'aria-labelledby': 'ainv-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'ainv-h' }, 'Invitations'), inviteFilterField),
    invitesAlert,
    invitesBody,
  );

  // Project access panel.
  const accessProject = select([['', 'Choose a project']]);
  const accessProjectField = field('Project', accessProject);
  const accessInviteBtn = h('button', { class: 'btn btn-ink', type: 'button' }, 'Invite member');
  const membersPanel = createMembersPanel({
    onRetryMembers: () => {
      ctx.loadAccess();
    },
    onRetryInvites: () => {
      ctx.loadAccess();
    },
    onChangeRole: (m) => {
      const project = accessProject.value;
      if (project === '') return;
      openRoleChangeDialog(dialogCommon(project), m);
    },
    onRemove: (m) => {
      const project = accessProject.value;
      if (project === '') return;
      openRemoveDialog(dialogCommon(project), m, false);
    },
    onRevokeInvite: (inv) => {
      void revokeInvite({ api: ctx.api, toast: ctx.toast, onDone: afterChange }, inv);
    },
    onCopyInvite: (inv) => {
      void copyInvitationLink(inv.id, ctx.toast);
    },
  });
  accessInviteBtn.addEventListener('click', () => {
    const project = accessProject.value;
    if (project === '') return;
    openInviteDialog(dialogCommon(project));
  });
  const accessSec = h(
    'section',
    { class: 'panel access-project', 'aria-labelledby': 'aproj-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'aproj-h' }, 'Project access'), accessProjectField, accessInviteBtn),
    membersPanel.el,
  );

  // Activity panel.
  const auditFilter = select([['', 'All projects']]);
  const auditFilterField = field('Project', auditFilter);
  const activity = createActivityList('Controller activity', 'No activity yet.');
  const auditSec = h(
    'section',
    { class: 'panel access-audit', 'aria-labelledby': 'aaud-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'aaud-h' }, 'Activity'), auditFilterField),
    activity.el,
  );

  const el = h('div', { class: 'page page-access' }, header.el, noAccess, peopleSec, invitesSec, accessSec, auditSec);

  function afterChange(): void {
    ctx.loadAccess();
    ctx.loadUsers();
    ctx.loadUserInvites();
  }

  function dialogCommon(project: string): DialogCommon {
    return {
      api: ctx.api,
      toast: ctx.toast,
      project,
      projectName: summaryName(project),
      isAdmin: ctx.perms.me?.global_role === 'admin',
      onDone: afterChange,
    };
  }

  function summaryName(project: string): string {
    return lastState?.projects?.find((p) => p.id === project)?.name ?? project;
  }

  let lastState: AppState | null = null;
  let viewProject = '';
  let inviteFilterValue = '';
  let auditFilterValue = '';

  const populatePickers = (state: AppState): void => {
    const projects = state.projects ?? [];
    const options: (readonly [string, string])[] = [...projects.map((p) => [p.id, p.name] as const)];
    const setOptions = (sel: HTMLSelectElement, keep: string, all: string | null): void => {
      const want = keep !== '' && projects.some((p) => p.id === keep) ? keep : (all === null ? (projects[0]?.id ?? '') : '');
      const current = Array.from(sel.options).map((o) => o.value);
      const next = all === null ? options.map(([id]) => id) : ['', ...options.map(([id]) => id)];
      if (current.join('\n') !== next.join('\n')) {
        sel.replaceChildren(
          ...(all === null ? [] : [h('option', { value: '' }, all)]),
          ...options.map(([id, name]) => h('option', { value: id }, name)),
        );
      }
      sel.value = want;
    };
    setOptions(accessProject, viewProject === '' ? (state.selectedProject ?? '') : viewProject, null);
    viewProject = accessProject.value;
    setOptions(inviteFilter, inviteFilterValue, 'All projects');
    inviteFilterValue = inviteFilter.value;
    setOptions(auditFilter, auditFilterValue, 'All projects');
    auditFilterValue = auditFilter.value;
  };

  const renderPeople = (state: AppState): void => {
    setHidden(peopleAlert, state.usersError === null);
    if (state.usersError !== null) setText(peopleAlertText, state.usersError);
    const loading = state.users === null && state.usersError === null;
    setHidden(peopleSk, !loading);
    const userCount = state.users?.length ?? 0;
    const showTable = state.users !== null && userCount > 0 && state.usersError === null;
    peopleTblX.hidden = !showTable;
    setHidden(peopleEmpty, loading || state.usersError !== null || userCount !== 0);
    if (state.users === null) return;
    const me = state.me?.user?.id ?? null;
    const canGrantAdmin = ctx.can('globalAdminGrant');
    const canRoles = ctx.can('globalRoles');
    peopleBody.replaceChildren();
    for (const u of state.users) {
      const self = me !== null && u.id === me;
      const name = u.display_name;
      const av = h('span', { class: 'av', 'aria-hidden': 'true' }, monogram(name));
      const nameCell = h(
        'th',
        { scope: 'row', class: 'mem-name-cell' },
        h(
          'span',
          { class: 'mem-name' },
          av,
          h(
            'span',
            { class: 'mem-txt' },
            h('strong', null, name, self ? h('span', { class: 'you' }, ' (You)') : null),
            h('span', { class: 'note' }, u.email !== null && u.email !== '' ? u.email : `@${u.username}`),
          ),
        ),
      );
      const roleCell = h('td', { 'data-label': 'Global role' }, roleBadge(u.global_role, { system: u.is_system }));
      // Projects they belong to, from the project-membership slices.
      const memberships: string[] = [];
      if (state.accessMembers !== null) {
        for (const [project, list] of Object.entries(state.accessMembers)) {
          const m = list.find((x) => x.user_id === u.id);
          if (m) memberships.push(`${state.projects?.find((p) => p.id === project)?.name ?? project} (${m.role})`);
        }
      }
      const shown = memberships.slice(0, 2);
      const more = memberships.length - shown.length;
      const projectsCell = h('td', { 'data-label': 'Projects', class: 'people-projects' }, shown.length === 0 ? '—' : `${shown.join(', ')}${more > 0 ? ` +${String(more)} more` : ''}`);
      if (memberships.length > 0) projectsCell.title = memberships.join(', ');
      const seenCell = h('td', { 'data-label': 'Last seen' }, lastSeen(u, ctx.now()));
      const acts = h('div', { class: 'people-acts' });
      if (u.status === 'disabled') acts.append(h('span', { class: 'badge role-viewer' }, 'Disabled'));
      if (!u.is_system && !self && canRoles) {
        const roleBtn = h('button', { class: 'btn', type: 'button' }, 'Change role');
        roleBtn.setAttribute('aria-label', `Change global role for ${name}`);
        const targetRole = u.global_role;
        if (targetRole === 'admin' && !canGrantAdmin) {
          roleBtn.setAttribute('aria-disabled', 'true');
          roleBtn.title = 'Only the Owner can revoke Admin.';
        } else {
          roleBtn.addEventListener('click', () => {
            openGlobalRoleDialog(u, canGrantAdmin);
          });
        }
        acts.append(roleBtn);
        if (u.status === 'active') {
          const disableBtn = h('button', { class: 'btn btn-bad', type: 'button' }, 'Disable');
          disableBtn.setAttribute('aria-label', `Disable ${name}`);
          disableBtn.addEventListener('click', () => {
            openDialog(document, {
              title: `Disable ${name}?`,
              text: 'They are signed out everywhere and cannot sign in until enabled again.',
              submit: {
                label: 'Disable user',
                kind: 'bad',
                run: async () => {
                  await ctx.api.disableUser(u.id);
                  ctx.toast(`${name} is disabled.`);
                  afterChange();
                },
              },
            });
          });
          acts.append(disableBtn);
        } else {
          const enableBtn = h('button', { class: 'btn', type: 'button' }, 'Enable');
          enableBtn.setAttribute('aria-label', `Enable ${name}`);
          enableBtn.addEventListener('click', () => {
            void ctx.api.enableUser(u.id).then(
              () => {
                ctx.toast(`${name} is enabled.`);
                afterChange();
              },
              (e: unknown) => {
                ctx.toast(`Could not enable ${name}: ${e instanceof Error ? e.message : String(e)}`);
              },
            );
          });
          acts.append(enableBtn);
        }
      }
      const actionCell = h('td', { 'data-label': 'Actions', class: 'mem-act-cell' }, acts);
      peopleBody.append(h('tr', { 'data-user': u.id }, nameCell, roleCell, projectsCell, seenCell, actionCell));
    }
  };

  const openGlobalRoleDialog = (u: UserRow, canGrantAdmin: boolean): void => {
    const name = u.display_name;
    const box = globalChoices('global-role', u.global_role, canGrantAdmin);
    openDialog(document, {
      title: `Global role for ${name}`,
      text: 'Global roles apply to the whole controller. Changes apply immediately, including to open sessions.',
      fields: [box],
      submit: {
        label: 'Save role',
        kind: 'ink',
        run: async () => {
          const checked = box.querySelector<HTMLInputElement>('input[name="global-role"]:checked');
          const role = (checked?.value ?? u.global_role) as GlobalRole;
          await ctx.api.updateUser(u.id, { global_role: role });
          ctx.toast(`${name} is now ${globalRoleLabel(role, u.is_system)}.`);
          afterChange();
        },
      },
    });
  };

  const renderInvites = (state: AppState): void => {
    setHidden(invitesAlert, state.accessInvitesError === null && state.userInvitesError === null);
    const err = state.accessInvitesError ?? state.userInvitesError;
    if (err !== null) setText(invitesAlertText, err);
    invitesBody.replaceChildren();
    const loading = (state.accessInvites === null && state.accessInvitesError === null) || (state.userInvites === null && state.userInvitesError === null);
    if (loading) {
      invitesBody.append(h('div', { class: 'mem-sk', 'aria-hidden': 'true' }, [1, 2].map(() => h('div', { class: 'mem-sk-row' }, h('span', { class: 'skel' }, 'invite@example.com · Developer · expires in 6 days')))));
      return;
    }
    const all = [...(state.accessInvites ?? []), ...(state.userInvites ?? [])];
    const seen = new Set<string>();
    const pending = all.filter((i) => {
      if (seen.has(i.id) || !isPendingInvitation(i, ctx.now())) return false;
      seen.add(i.id);
      return inviteFilterValue === '' || i.project_id === inviteFilterValue;
    });
    if (pending.length === 0) {
      invitesBody.append(h('p', { class: 'empty' }, 'No pending invitations.'));
      return;
    }
    const list = h('ul', { class: 'inv-list', 'aria-label': 'All pending invitations' });
    for (const inv of pending) {
      const target = invitationTarget(inv);
      const projectName = inv.project_id === null ? 'Controller' : (state.projects?.find((p) => p.id === inv.project_id)?.name ?? inv.project_id);
      const role = inv.project_role ?? inv.global_role ?? 'member';
      const inviter = state.users?.find((u) => u.id === inv.invited_by)?.display_name ?? inv.invited_by;
      const acts = h('div', { class: 'inv-acts' });
      if (inviteLinkFor(inv.id) !== null) {
        const copy = h('button', { class: 'btn', type: 'button' }, 'Copy link');
        copy.setAttribute('aria-label', `Copy invite link for ${target}`);
        copy.addEventListener('click', () => {
          void copyInvitationLink(inv.id, ctx.toast);
        });
        acts.append(copy);
      }
      const show = h('button', { class: 'btn', type: 'button' }, 'View link');
      const remembered = inviteLinkFor(inv.id);
      if (remembered !== null) {
        show.addEventListener('click', () => {
          showInviteResult({ api: ctx.api, toast: ctx.toast, project: inv.project_id ?? '', projectName, isAdmin: true, onDone: afterChange }, inv, remembered, `Invitation to ${projectName}`);
        });
        acts.append(show);
      }
      const revoke = h('button', { class: 'btn', type: 'button' }, 'Revoke');
      revoke.setAttribute('aria-label', `Revoke invitation for ${target}`);
      revoke.addEventListener('click', () => {
        void revokeInvite({ api: ctx.api, toast: ctx.toast, onDone: afterChange }, inv);
      });
      acts.append(revoke);
      list.append(
        h(
          'li',
          { class: 'inv', 'data-invite': inv.id },
          h(
            'div',
            { class: 'inv-info' },
            h('strong', { class: 'inv-target' }, target),
            h('span', { class: 'inv-meta' }, `${projectName} · `, roleBadge(role, { system: inv.global_role === 'admin' }), ` · invited by ${inviter} · ${invitationExpiry(inv.expires_at, ctx.now())}`),
          ),
          acts,
        ),
      );
    }
    invitesBody.append(list);
  };

  const renderAccessProject = (state: AppState): void => {
    const project = accessProject.value;
    const projectName = summaryName(project);
    accessInviteBtn.hidden = project === '';
    const members: readonly Member[] | null = state.accessMembers === null ? null : (state.accessMembers[project] ?? []);
    const allInvites: readonly Invitation[] | null = state.accessInvites === null && state.userInvites === null ? null : [...(state.accessInvites ?? []), ...(state.userInvites ?? [])];
    const invites = allInvites === null ? null : allInvites.filter((i) => i.project_id === project);
    membersPanel.update({
      project,
      projectName,
      members,
      membersError: state.accessMembersError,
      invites,
      invitesError: state.accessInvitesError,
      now: ctx.now(),
      canManage: ctx.can('members.manage'),
      canInvite: ctx.can('members.invite'),
      isAdmin: ctx.perms.me?.global_role === 'admin',
      currentUserId: ctx.perms.me?.user?.id ?? null,
      inviteButton: null,
      hasInviteLink: (i) => inviteLinkFor(i.id) !== null,
    });
  };

  const render = (state: AppState): void => {
    lastState = state;
    const allowed = ctx.can('access.view');
    noAccess.hidden = allowed;
    header.el.hidden = !allowed;
    for (const sec of [peopleSec, invitesSec, accessSec, auditSec]) sec.hidden = !allowed;
    if (!allowed) return;
    header.setLead('People, their global roles, invitations, project access and controller activity.', false);
    populatePickers(state);
    renderPeople(state);
    renderInvites(state);
    renderAccessProject(state);
    const rows = state.audit === null ? null : state.audit.filter((r) => auditFilterValue === '' || r.project_id === auditFilterValue);
    activity.update(rows, state.auditError, () => {
      ctx.loadAudit();
    });
  };

  accessProject.addEventListener('change', () => {
    viewProject = accessProject.value;
    if (lastState !== null) renderAccessProject(lastState);
  });
  inviteFilter.addEventListener('change', () => {
    inviteFilterValue = inviteFilter.value;
    if (lastState !== null) renderInvites(lastState);
  });
  auditFilter.addEventListener('change', () => {
    auditFilterValue = auditFilter.value;
    if (lastState !== null) render(lastState);
  });

  if (ctx.can('access.view')) {
    ctx.loadAccess();
    ctx.loadUsers();
    ctx.loadUserInvites();
    ctx.loadAudit();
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

export type { Invitation, Member };
