// The central permission helper: role matrix, read-only reasons, guards and role badges.

import { describe, expect, it } from 'vitest';
import { applyGuard, can, denyReason, globalRoleLabel, monogram, permissionContext, projectRoleLabel, roleBadge } from './permissions-model.ts';
import type { Capability } from './permissions-model.ts';
import { adminMe, projectSummary, userRow } from './test/api.ts';
import type { GlobalRole, Me, ProjectRole, ProjectSummary } from './types.ts';

const project = projectSummary('hostforge', 'Hostforge');

function me(role: ProjectRole | null, global: GlobalRole = 'member'): Me {
  return {
    user: userRow({ id: 'u-1', display_name: 'Dana Kim', global_role: global }),
    global_role: global,
    memberships: role === null ? [] : [{ project: 'hostforge', role }],
    auth_level: 'password',
    via: 'cookie',
  };
}

function ctx(role: ProjectRole | null, global: GlobalRole = 'member', over: { archived?: boolean; demo?: boolean; me?: Me | null; projects?: readonly ProjectSummary[] } = {}) {
  return permissionContext({
    demo: over.demo ?? false,
    me: over.me === undefined ? me(role, global) : over.me,
    project: 'hostforge',
    projects: over.projects ?? [project],
    ...(over.archived === undefined ? {} : { archived: over.archived }),
  });
}

const ALL: readonly Capability[] = [
  'controller.view',
  'controller.manage',
  'access.view',
  'audit.view',
  'project.create',
  'project.import',
  'project.configure',
  'project.start',
  'project.archive',
  'run.pause',
  'agent.read',
  'agent.message',
  'agent.manage',
  'agent.create',
  'agent.pause',
  'cluster.pause',
  'task.read',
  'task.add',
  'task.priority',
  'task.reassign',
  'task.split',
  'desk.answer',
  'members.view',
  'members.manage',
  'members.invite',
  'globalRoles',
  'globalAdminGrant',
];

describe('permission matrix', () => {
  it('gives demo and legacy (no principal) full access', () => {
    for (const cap of ALL) {
      expect(can(cap, ctx(null, 'member', { demo: true }))).toBe(true);
      expect(can(cap, ctx(null, 'member', { me: null }))).toBe(true);
    }
  });

  it('matches the viewer/auditor/developer/operator/owner matrix', () => {
    const allowed = (role: ProjectRole) => ALL.filter((cap) => can(cap, ctx(role)));
    // Viewer: read-only project pages.
    expect(allowed('viewer')).toEqual(expect.arrayContaining(['agent.read', 'task.read']));
    expect(can('run.pause', ctx('viewer'))).toBe(false);
    expect(can('task.add', ctx('viewer'))).toBe(false);
    expect(can('members.view', ctx('viewer'))).toBe(false);
    // Auditor: read-only plus activity.
    expect(can('audit.view', ctx('auditor'))).toBe(true);
    expect(can('members.view', ctx('auditor'))).toBe(false);
    // Developer: message agents, tasks; no run/agent lifecycle or desk.
    expect(can('agent.message', ctx('developer'))).toBe(true);
    expect(can('task.add', ctx('developer'))).toBe(true);
    expect(can('task.priority', ctx('developer'))).toBe(true);
    expect(can('agent.pause', ctx('developer'))).toBe(false);
    expect(can('agent.create', ctx('developer'))).toBe(false);
    expect(can('run.pause', ctx('developer'))).toBe(false);
    expect(can('desk.answer', ctx('developer'))).toBe(false);
    expect(can('project.configure', ctx('developer'))).toBe(false);
    // Operator: run lifecycle, agents, desk, settings, members read; not member management/archive.
    expect(can('run.pause', ctx('operator'))).toBe(true);
    expect(can('run.resume', ctx('operator'))).toBe(true);
    expect(can('agent.pause', ctx('operator'))).toBe(true);
    expect(can('agent.create', ctx('operator'))).toBe(true);
    expect(can('cluster.pause', ctx('operator'))).toBe(true);
    expect(can('desk.answer', ctx('operator'))).toBe(true);
    expect(can('project.configure', ctx('operator'))).toBe(true);
    expect(can('project.start', ctx('operator'))).toBe(true);
    expect(can('members.view', ctx('operator'))).toBe(true);
    expect(can('members.manage', ctx('operator'))).toBe(false);
    expect(can('members.invite', ctx('operator'))).toBe(false);
    expect(can('project.archive', ctx('operator'))).toBe(false);
    // Owner: members, archive, activity.
    expect(can('members.manage', ctx('owner'))).toBe(true);
    expect(can('members.invite', ctx('owner'))).toBe(true);
    expect(can('project.archive', ctx('owner'))).toBe(true);
    expect(can('audit.view', ctx('owner'))).toBe(true);
    expect(can('project.create', ctx('owner'))).toBe(false);
  });

  it('gives global admins everything and global auditors read-only controller/project reads', () => {
    for (const cap of ALL) expect(can(cap, ctx(null, 'admin', { me: adminMe() }))).toBe(true);
    const adm = adminMe();
    expect(can('globalAdminGrant', ctx(null, 'admin', { me: adm }))).toBe(true);
    expect(can('project.create', ctx(null, 'admin', { me: adm }))).toBe(true);
    expect(can('access.view', ctx(null, 'admin', { me: adm }))).toBe(true);
    const aud = ctx(null, 'auditor');
    expect(can('controller.view', aud)).toBe(true);
    expect(can('controller.manage', aud)).toBe(false);
    expect(can('audit.view', aud)).toBe(true);
    expect(can('agent.read', aud)).toBe(true);
    expect(can('run.pause', aud)).toBe(false);
    expect(can('access.view', aud)).toBe(false);
    expect(can('project.create', aud)).toBe(false);
    expect(can('controller.manage', ctx(null, 'admin', { me: adm }))).toBe(true);
    // A project Owner is not a controller Admin.
    expect(can('controller.view', ctx('owner'))).toBe(false);
    expect(can('controller.manage', ctx('owner'))).toBe(false);
    // A member with no membership sees no project capabilities.
    expect(can('agent.read', ctx(null, 'member'))).toBe(false);
  });

  it('treats archived projects as read-only for every write, even admins', () => {
    const archivedProjects = [projectSummary('hostforge', 'Hostforge', { archived: true, status: 'archived' })];
    const adm = ctx(null, 'admin', { me: adminMe(), projects: archivedProjects });
    expect(can('run.pause', adm)).toBe(false);
    expect(can('agent.read', adm)).toBe(true);
    expect(can('audit.view', adm)).toBe(true);
    expect(can('project.unarchive', adm)).toBe(true);
    expect(denyReason('run.pause', adm)).toContain('archived');
  });

  it('explains denied actions in full sentences naming the role and project', () => {
    const viewer = ctx('viewer');
    expect(denyReason('run.pause', viewer)).toContain('Operator');
    expect(denyReason('run.pause', viewer)).toContain('Hostforge');
    expect(denyReason('task.add', viewer)).toContain('Developer');
    expect(denyReason('project.create', ctx('owner'))).toContain('Admin');
    expect(denyReason('members.manage', ctx('operator'))).toContain('Owner');
  });

  it('labels roles, badges and monograms', () => {
    expect(globalRoleLabel('admin', true)).toBe('Owner');
    expect(globalRoleLabel('admin', false)).toBe('Admin');
    expect(globalRoleLabel('auditor')).toBe('Auditor');
    expect(globalRoleLabel('member')).toBe('Member');
    expect(projectRoleLabel('owner')).toBe('Owner');
    expect(projectRoleLabel('developer')).toBe('Developer');
    expect(roleBadge('operator').textContent).toBe('Operator');
    expect(roleBadge('admin', { system: true }).textContent).toBe('Owner');
    expect(roleBadge('viewer').className).toContain('role-viewer');
    expect(monogram('Dana Kim')).toBe('DK');
    expect(monogram('owner')).toBe('OW');
    expect(monogram('')).toBe('?');
  });

  it('applies the disabled-with-reason pattern, keeping controls focusable', () => {
    const el = document.createElement('button');
    applyGuard(el, true, 'Pausing a run needs the Operator role on Hostforge.', 'ro-note');
    expect(el.getAttribute('aria-disabled')).toBe('true');
    expect(el.hasAttribute('disabled')).toBe(false);
    expect(el.getAttribute('title')).toContain('Operator');
    expect(el.getAttribute('aria-describedby')).toBe('ro-note');
    applyGuard(el, false, null, 'ro-note');
    expect(el.hasAttribute('aria-disabled')).toBe(false);
    expect(el.getAttribute('aria-describedby')).toBe('ro-note');
  });
});
