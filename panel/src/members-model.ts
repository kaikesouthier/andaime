// Shared wording and rules for the Members page, the Access page and their dialogs.

import type { GlobalRole, Invitation, Member, ProjectRole, UserRow } from './types.ts';

export const PROJECT_ROLES: readonly ProjectRole[] = ['viewer', 'auditor', 'developer', 'operator', 'owner'];
export const GLOBAL_ROLES: readonly GlobalRole[] = ['member', 'auditor', 'admin'];

/** One line describing what a project role can do, shown in the invite and role dialogs. */
export function roleDescription(role: ProjectRole, project: string): string {
  switch (role) {
    case 'viewer':
      return `Can see every page of ${project}. No changes.`;
    case 'auditor':
      return `Read-only, and can see ${project}’s activity.`;
    case 'developer':
      return `Can message agents and work on tasks and playbooks. Can’t start or pause the run, answer the desk, or change settings.`;
    case 'operator':
      return `Can run ${project}, control agents, answer the desk and view members.`;
    case 'owner':
      return `Can run ${project}, edit its settings, manage members, view activity and archive it.`;
  }
}

export function globalRoleDescription(role: GlobalRole): string {
  switch (role) {
    case 'member':
      return 'Only the projects they are invited to.';
    case 'auditor':
      return 'Read-only across every project and controller page.';
    case 'admin':
      return 'Controller administration and every project.';
  }
}

/** The roles a caller may grant. Only global admins may grant the project Owner role. */
export function assignableProjectRoles(isAdmin: boolean): readonly ProjectRole[] {
  return isAdmin ? PROJECT_ROLES : ['viewer', 'auditor', 'developer', 'operator'];
}

export function cardHolderName(m: Pick<Member, 'display_name' | 'username' | 'user_id'>): string {
  return m.display_name ?? m.username ?? m.user_id;
}

export function displayNameOf(m: Pick<Member, 'display_name' | 'username' | 'user_id'>): string {
  return cardHolderName(m);
}

export function memberEmail(m: Member): string {
  return m.email ?? (m.username?.includes('@') === true ? m.username : '');
}

export function invitationTarget(i: Invitation): string {
  return i.email ?? i.target_username ?? 'Invitation link';
}

/** Pending = neither accepted, revoked, nor expired. */
export function isPendingInvitation(i: Invitation, now: number): boolean {
  return i.accepted_at === null && i.revoked_at === null && i.expires_at > now;
}

export function invitationExpiry(expiresAt: number, now: number): string {
  const ms = expiresAt - now;
  if (ms <= 0) return 'expired';
  const days = Math.floor(ms / 86_400_000);
  if (days >= 1) return `expires in ${String(days)} day${days === 1 ? '' : 's'}`;
  const hours = Math.max(1, Math.floor(ms / 3_600_000));
  return `expires in ${String(hours)} hour${hours === 1 ? '' : 's'}`;
}

/** The invite link: the token rides in the fragment, so it never reaches server logs. */
export function inviteLink(token: string, origin?: string): string {
  const base = origin ?? (typeof window !== 'undefined' ? window.location.origin : '');
  return `${base}/invite#token=${encodeURIComponent(token)}`;
}

/** Whether the caller may change or remove this member's role. */
export function memberRule(opts: {
  readonly canManage: boolean;
  readonly isAdmin: boolean;
  readonly currentUserId: string | null;
  readonly member: Member;
  readonly ownerCount: number;
}): { readonly allowed: boolean; readonly reason: string | null } {
  const { canManage, isAdmin, currentUserId, member, ownerCount } = opts;
  if (!canManage) return { allowed: false, reason: null };
  if (currentUserId !== null && member.user_id === currentUserId) {
    return { allowed: false, reason: 'You cannot change your own role.' };
  }
  if (member.role === 'owner' && !isAdmin) {
    return { allowed: false, reason: 'Only an Admin can change or remove a project Owner.' };
  }
  if (member.role === 'owner' && ownerCount <= 1) {
    return { allowed: false, reason: 'The last project Owner cannot be removed.' };
  }
  return { allowed: true, reason: null };
}

/** A member row as a user row for avatars. */
export function memberAsUser(m: Member): Pick<UserRow, 'id' | 'username' | 'display_name' | 'email'> {
  return {
    id: m.user_id,
    username: m.username ?? '',
    display_name: m.display_name ?? m.username ?? m.user_id,
    email: m.email ?? null,
  };
}
