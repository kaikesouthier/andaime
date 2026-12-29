// Accounts, roles, members, invitations and the audit log.

import type { AuditRow, CreatedInvitation, Invitation, Me, Member, ProjectMembersResponse, UserRow } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

export const GLOBAL_ROLE = { oneOf: ['admin', 'auditor', 'member'] } as const;
export const PROJECT_ROLE = { oneOf: ['owner', 'operator', 'developer', 'viewer', 'auditor'] } as const;

export const USER_SCHEMA = {
  object: {
    id: str,
    username: str,
    display_name: str,
    email: { nullable: str },
    global_role: GLOBAL_ROLE,
    status: { oneOf: ['active', 'disabled'] },
    is_system: bool,
    created_at: num,
    updated_at: num,
    last_login_at: { nullable: num },
  },
} as const satisfies Schema;

export const USERS_SCHEMA = { array: USER_SCHEMA } as const satisfies Schema;

export const ME_SCHEMA = {
  object: {
    user: { nullable: USER_SCHEMA },
    global_role: GLOBAL_ROLE,
    memberships: { array: { object: { project: str, role: PROJECT_ROLE } } },
    auth_level: str,
    via: str,
  },
} as const satisfies Schema;

export const MEMBER_SCHEMA = {
  object: {
    project: str,
    user_id: str,
    username: { nullable: str },
    display_name: { nullable: str },
    email: { optional: { nullable: str } },
    role: PROJECT_ROLE,
    invited_by: str,
    created_at: num,
    updated_at: num,
    last_login_at: { optional: { nullable: num } },
  },
} as const satisfies Schema;

export const PROJECT_MEMBERS_SCHEMA = {
  object: { project: str, members: { array: MEMBER_SCHEMA } },
} as const satisfies Schema;

export const INVITATION_SCHEMA = {
  object: {
    id: str,
    project_id: { nullable: str },
    global_role: { nullable: GLOBAL_ROLE },
    project_role: { nullable: PROJECT_ROLE },
    email: { nullable: str },
    target_username: { nullable: str },
    invited_by: str,
    created_at: num,
    expires_at: num,
    accepted_at: { nullable: num },
    accepted_by: { nullable: str },
    revoked_at: { nullable: num },
  },
} as const satisfies Schema;

export const INVITATIONS_SCHEMA = { array: INVITATION_SCHEMA } as const satisfies Schema;

export const CREATED_INVITATION_SCHEMA = {
  object: { invitation: INVITATION_SCHEMA, token: str },
} as const satisfies Schema;

export const AUDIT_ROW_SCHEMA = {
  object: {
    id: num,
    at: num,
    actor_user_id: { nullable: str },
    actor_kind: { oneOf: ['user', 'system', 'anonymous'] },
    actor_name: str,
    actor_role: str,
    actor_via: str,
    project_id: { nullable: str },
    action: str,
    target: str,
    outcome: { oneOf: ['ok', 'denied', 'failed'] },
    detail: str,
    request_id: str,
    peer_ip: str,
  },
} as const satisfies Schema;

export const AUDIT_SCHEMA = { array: AUDIT_ROW_SCHEMA } as const satisfies Schema;

export const parseUser = (v: unknown): UserRow => parse(v, USER_SCHEMA);
export const parseUsers = (v: unknown): readonly UserRow[] => parse(v, USERS_SCHEMA);
export const parseMe = (v: unknown): Me => parse(v, ME_SCHEMA);
export const parseProjectMembers = (v: unknown): ProjectMembersResponse => parse(v, PROJECT_MEMBERS_SCHEMA);
export const parseInvitations = (v: unknown): readonly Invitation[] => parse(v, INVITATIONS_SCHEMA);
export const parseCreatedInvitation = (v: unknown): CreatedInvitation => parse(v, CREATED_INVITATION_SCHEMA);
export const parseAudit = (v: unknown): readonly AuditRow[] => parse(v, AUDIT_SCHEMA);
/** A single member or invitation, as a mutation's response carries it (`ok` + the row). */
export const parseInvitation = (v: unknown): Invitation => parse(v, INVITATION_SCHEMA);
export const parseMember = (v: unknown): Member => parse(v, MEMBER_SCHEMA);
