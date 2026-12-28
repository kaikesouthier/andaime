// The panel's permission helper: one matrix mirroring the controller's policy
// (`crates/andaime-controller/src/auth/policy.rs`). The server remains the authority; the UI uses
// this to hide surfaces and to disable workflow actions with a visible, assistive reason.
//
// Legacy single-owner mode (`me === null`) and demo mode allow everything, so the existing
// single-project panel keeps behaving exactly as before.

import { h, setAttr } from './dom.ts';
import type { GlobalRole, Me, Member, ProjectRole, ProjectSummary, UserRow } from './types.ts';

export type Capability =
  | 'controller.view'
  | 'controller.manage'
  | 'access.view'
  | 'audit.view'
  | 'project.create'
  | 'project.import'
  | 'project.view'
  | 'project.configure'
  | 'project.start'
  | 'project.pause'
  | 'project.runNew'
  | 'project.archive'
  | 'project.unarchive'
  | 'project.delete'
  | 'run.pause'
  | 'run.resume'
  | 'agent.read'
  | 'agent.message'
  | 'agent.manage'
  | 'agent.create'
  | 'agent.pause'
  | 'agent.resume'
  | 'agent.stop'
  | 'agent.restart'
  | 'cluster.pause'
  | 'task.read'
  | 'task.add'
  | 'task.priority'
  | 'task.reassign'
  | 'task.split'
  | 'desk.answer'
  | 'members.view'
  | 'members.manage'
  | 'members.invite'
  | 'globalRoles'
  | 'globalAdminGrant';

export interface PermissionContext {
  readonly demo: boolean;
  readonly me: Me | null;
  readonly project: string | null;
  readonly projectName: string | null;
  readonly archived: boolean;
}

/** Builds the context from what the panel knows. */
export function permissionContext(opts: {
  readonly demo: boolean;
  readonly me: Me | null;
  readonly project: string | null;
  readonly projects?: readonly ProjectSummary[] | null;
  readonly archived?: boolean;
}): PermissionContext {
  const summary = opts.projects?.find((p) => p.id === opts.project) ?? null;
  return {
    demo: opts.demo,
    me: opts.me,
    project: opts.project,
    projectName: summary?.name ?? opts.project,
    archived: opts.archived ?? summary?.archived ?? summary?.status === 'archived',
  };
}

export function isSystemOwner(me: Me | null): boolean {
  return me?.user?.is_system === true;
}

export function roleOn(me: Me | null, project: string | null): ProjectRole | null {
  if (me === null || project === null) return null;
  return me.memberships.find((m) => m.project === project)?.role ?? null;
}

/** The global role as shown to people: the seeded system admin is the Owner. */
export function globalRoleLabel(role: GlobalRole, isSystem = false): string {
  if (role === 'admin') return isSystem ? 'Owner' : 'Admin';
  if (role === 'auditor') return 'Auditor';
  return 'Member';
}

export function projectRoleLabel(role: ProjectRole): string {
  switch (role) {
    case 'owner':
      return 'Owner';
    case 'operator':
      return 'Operator';
    case 'developer':
      return 'Developer';
    case 'viewer':
      return 'Viewer';
    case 'auditor':
      return 'Auditor';
  }
}

/** The role text shown on a row: a global admin/auditor's override is named explicitly. */
export function effectiveRoleLabel(me: Me | null, project: string | null): string | null {
  if (me === null) return null;
  const role = roleOn(me, project);
  if (role !== null) return projectRoleLabel(role);
  if (me.global_role === 'admin') return globalRoleLabel('admin', isSystemOwner(me));
  if (me.global_role === 'auditor') return 'Auditor';
  return null;
}

const ROLE_VIEW: readonly Capability[] = ['project.view', 'agent.read', 'task.read'];
const ROLE_DEV: readonly Capability[] = [...ROLE_VIEW, 'agent.message', 'task.add', 'task.priority', 'task.reassign', 'task.split'];
const ROLE_OP: readonly Capability[] = [
  ...ROLE_DEV,
  'project.configure',
  'project.start',
  'project.pause',
  'project.runNew',
  'run.pause',
  'run.resume',
  'agent.manage',
  'agent.create',
  'agent.pause',
  'agent.resume',
  'agent.stop',
  'agent.restart',
  'cluster.pause',
  'desk.answer',
  'members.view',
];
const ROLE_OWNER: readonly Capability[] = [
  ...ROLE_OP,
  'project.archive',
  'project.unarchive',
  'project.delete',
  'members.manage',
  'members.invite',
  'audit.view',
];
const ROLE_AUDITOR: readonly Capability[] = [...ROLE_VIEW, 'audit.view'];

const ALL_CAPS: ReadonlySet<Capability> = new Set<Capability>([
  'controller.view',
  'controller.manage',
  'access.view',
  'audit.view',
  'project.create',
  'project.import',
  'project.view',
  'project.configure',
  'project.start',
  'project.pause',
  'project.runNew',
  'project.archive',
  'project.unarchive',
  'project.delete',
  'run.pause',
  'run.resume',
  'agent.read',
  'agent.message',
  'agent.manage',
  'agent.create',
  'agent.pause',
  'agent.resume',
  'agent.stop',
  'agent.restart',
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
]);

const ROLE_CAPS: Readonly<Record<ProjectRole, ReadonlySet<Capability>>> = {
  viewer: new Set(ROLE_VIEW),
  auditor: new Set(ROLE_AUDITOR),
  developer: new Set(ROLE_DEV),
  operator: new Set(ROLE_OP),
  owner: new Set(ROLE_OWNER),
};

const GLOBAL_AUDITOR_CAPS: ReadonlySet<Capability> = new Set<Capability>(['controller.view', 'audit.view', 'project.view', 'agent.read', 'task.read']);

/** Whether the subject may do `cap` in the current project/demo/legacy context. */
export function can(cap: Capability, ctx: PermissionContext): boolean {
  if (ctx.demo || ctx.me === null) return true; // demo and legacy single-owner mode
  if (ctx.archived && closed(cap)) return false;
  if (ctx.me.global_role === 'admin') return ALL_CAPS.has(cap);
  if (ctx.me.global_role === 'auditor' && GLOBAL_AUDITOR_CAPS.has(cap)) return true;
  const role = roleOn(ctx.me, ctx.project);
  if (role === null) return false;
  return ROLE_CAPS[role].has(cap);
}

/** Whether an archived project refuses it: all that changes something, but for what ends that state. */
function closed(cap: Capability): boolean {
  return isWriteCapability(cap) && cap !== 'project.unarchive' && cap !== 'project.delete';
}

export function isWriteCapability(cap: Capability): boolean {
  return !(
    cap === 'controller.view' ||
    cap === 'audit.view' ||
    cap === 'project.view' ||
    cap === 'agent.read' ||
    cap === 'task.read' ||
    cap === 'members.view'
  );
}

const NEED: Readonly<Partial<Record<Capability, string>>> = {
  'controller.view': 'the Admin or Auditor role',
  'controller.manage': 'the Admin role',
  'access.view': 'the Admin role',
  'audit.view': 'the Auditor or Owner role',
  'project.create': 'the Admin role',
  'project.import': 'the Admin role',
  'project.configure': 'the Owner role',
  'project.start': 'the Operator role',
  'project.pause': 'the Operator role',
  'project.runNew': 'the Operator role',
  'project.archive': 'the Owner role',
  'project.unarchive': 'the Owner role',
  'project.delete': 'the Owner role',
  'run.pause': 'the Operator role',
  'run.resume': 'the Operator role',
  'agent.message': 'the Developer role',
  'agent.manage': 'the Operator role',
  'agent.create': 'the Operator role',
  'agent.pause': 'the Operator role',
  'agent.resume': 'the Operator role',
  'agent.stop': 'the Operator role',
  'agent.restart': 'the Operator role',
  'cluster.pause': 'the Operator role',
  'task.add': 'the Developer role',
  'task.priority': 'the Developer role',
  'task.reassign': 'the Developer role',
  'task.split': 'the Developer role',
  'desk.answer': 'the Operator role',
  'members.manage': 'the Owner role',
  'members.invite': 'the Owner role',
  'globalRoles': 'the Admin role',
  'globalAdminGrant': 'the Owner role',
};

const ACTION: Readonly<Partial<Record<Capability, string>>> = {
  'controller.manage': 'Changing controller settings',
  'project.create': 'Creating a project',
  'project.import': 'Importing a repository',
  'project.configure': 'Editing project settings',
  'project.start': 'Starting the project',
  'project.pause': 'Pausing the run',
  'project.runNew': 'Starting a new run',
  'project.archive': 'Archiving the project',
  'project.unarchive': 'Unarchiving the project',
  'project.delete': 'Deleting the project',
  'run.pause': 'Pausing the run',
  'run.resume': 'Resuming the run',
  'agent.message': 'Messaging an agent',
  'agent.manage': 'Changing an agent’s state',
  'agent.create': 'Starting an agent',
  'agent.pause': 'Pausing an agent',
  'agent.resume': 'Resuming an agent',
  'agent.stop': 'Stopping an agent',
  'agent.restart': 'Restarting an agent',
  'cluster.pause': 'Pausing a cluster',
  'task.add': 'Adding a task',
  'task.priority': 'Changing a task’s priority',
  'task.reassign': 'Reassigning a task',
  'task.split': 'Splitting a task',
  'desk.answer': 'Answering the owner’s desk',
  'members.manage': 'Managing members',
  'members.invite': 'Inviting members',
  'globalRoles': 'Changing global roles',
  'globalAdminGrant': 'Granting or revoking Admin',
};

/** A full sentence explaining why a capability is off for this subject. */
export function denyReason(cap: Capability, ctx: PermissionContext): string {
  const project = ctx.projectName ?? 'this project';
  if (ctx.archived && closed(cap)) return `${project} is archived: it is read-only until it is unarchived.`;
  const action = ACTION[cap] ?? 'That action';
  const need = NEED[cap];
  const role = roleOn(ctx.me, ctx.project);
  if (need === undefined) {
    const who = role !== null ? `You’re a ${projectRoleLabel(role)} on ${project}.` : `You don’t have access to ${project}.`;
    return `${action} isn’t available to you. ${who}`;
  }
  if (ctx.me?.global_role === 'member' || ctx.me?.global_role === 'auditor') {
    return `${action} needs ${need}${need.includes('role') && !need.includes('Admin') && !need.includes('Auditor') ? ` on ${project}` : ''}.`;
  }
  return `${action} needs ${need}${need.includes('role') && !need.includes('Admin') && !need.includes('Owner role') && !need.includes('Auditor') ? ` on ${project}` : ''}.`;
}

/** A demo/legacy-safe guard: allows everything when `ctx.me === null` or in demo. */

/** `roleBadge(role)` for page content: a `.badge` with a role-specific token pair. */
export function roleBadge(role: ProjectRole | GlobalRole, opts: { readonly system?: boolean } = {}): HTMLElement {
  if (role === 'admin') return h('span', { class: 'badge role-admin' }, globalRoleLabel('admin', opts.system));
  if (role === 'owner') return h('span', { class: 'badge role-owner' }, 'Owner');
  if (role === 'operator') return h('span', { class: 'badge role-operator' }, 'Operator');
  if (role === 'developer') return h('span', { class: 'badge role-developer' }, 'Developer');
  if (role === 'auditor') return h('span', { class: 'badge role-auditor' }, 'Auditor');
  if (role === 'viewer') return h('span', { class: 'badge role-viewer' }, 'Viewer');
  return h('span', { class: 'badge role-member' }, 'Member');
}

/** A compact role badge for the dark sidebar (`.ps-role`). */
export function sideRoleBadge(text: string, cls = ''): HTMLElement {
  return h('span', { class: `ps-role${cls === '' ? '' : ` ${cls}`}` }, text);
}

/**
 * Applies the disabled-with-reason pattern to a control: `aria-disabled` (not `disabled`, so it
 * stays focusable), `title`, and `aria-describedby` pointing at the visible reason.
 */
export function applyGuard(el: HTMLElement, denied: boolean, reason: string | null, describedBy?: string | null): void {
  const by = describedBy ?? null;
  if (!denied) {
    setAttr(el, 'aria-disabled', null);
    setAttr(el, 'data-perm-denied', null);
    setAttr(el, 'aria-describedby', by);
    return;
  }
  setAttr(el, 'aria-disabled', 'true');
  setAttr(el, 'data-perm-denied', 'true');
  if (reason !== null) setAttr(el, 'title', reason);
  setAttr(el, 'aria-describedby', by ?? el.getAttribute('aria-describedby'));
}

/** Whether a click should be refused for a permission guard; shows `reason` through `toast`. */
export function refuseDenied(el: HTMLElement | null, reason: string | null, toast: (message: string) => void): boolean {
  const denied = reason !== null || el?.getAttribute('data-perm-denied') === 'true';
  if (!denied) return false;
  if (reason !== null) toast(reason);
  return true;
}

/** Converts a member row into a user row, for views that need name/email/monogram. */
export function memberUser(m: Member): Pick<UserRow, 'id' | 'username' | 'display_name' | 'email'> {
  return { id: m.user_id, username: m.username ?? '', display_name: m.display_name ?? m.username ?? m.user_id, email: m.email ?? null };
}

/** Initials for an avatar monogram: "Dana Kim" → "DK". */
export function monogram(name: string): string {
  const parts = name
    .trim()
    .split(/[\s@._-]+/)
    .filter((p) => p !== '');
  if (parts.length === 0) return '?';
  const first = parts[0] ?? '';
  if (parts.length === 1) return first.slice(0, 2).toUpperCase();
  const last = parts[parts.length - 1] ?? '';
  return `${first.slice(0, 1)}${last.slice(0, 1)}`.toUpperCase();
}
