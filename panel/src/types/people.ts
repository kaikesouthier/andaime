// Accounts and roles: who is signed in, members, invitations and the audit log.

export type GlobalRole = 'admin' | 'auditor' | 'member';
export type ProjectRole = 'owner' | 'operator' | 'developer' | 'viewer' | 'auditor';

export interface UserRow {
  readonly id: string;
  readonly username: string;
  readonly display_name: string;
  readonly email: string | null;
  readonly global_role: GlobalRole;
  readonly status: 'active' | 'disabled';
  readonly is_system: boolean;
  readonly created_at: number;
  readonly updated_at: number;
  readonly last_login_at: number | null;
}

export interface Membership {
  readonly project: string;
  readonly role: ProjectRole;
}

/** `GET /api/auth/me`, and the live `me` push. */
export interface Me {
  readonly user: UserRow | null;
  readonly global_role: GlobalRole;
  readonly memberships: readonly Membership[];
  readonly auth_level: string;
  readonly via: string;
}

/** One `GET /api/projects/{project}/members` row. */
export interface Member {
  readonly project: string;
  readonly user_id: string;
  readonly username: string | null;
  readonly display_name: string | null;
  readonly email?: string | null;
  readonly role: ProjectRole;
  readonly invited_by: string;
  readonly created_at: number;
  readonly updated_at: number;
  readonly last_login_at?: number | null;
}

export interface ProjectMembersResponse {
  readonly project: string;
  readonly members: readonly Member[];
}

/** One pending or decided invitation (`GET /api/users/invitations`, project invitations). */
export interface Invitation {
  readonly id: string;
  readonly project_id: string | null;
  readonly global_role: GlobalRole | null;
  readonly project_role: ProjectRole | null;
  readonly email: string | null;
  readonly target_username: string | null;
  readonly invited_by: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly accepted_at: number | null;
  readonly accepted_by: string | null;
  readonly revoked_at: number | null;
}

export interface CreatedInvitation {
  readonly invitation: Invitation;
  readonly token: string;
}

/** One audit/activity row (`GET /api/audit`, `GET /api/projects/{project}/audit`). */
export interface AuditRow {
  readonly id: number;
  readonly at: number;
  readonly actor_user_id: string | null;
  readonly actor_kind: 'user' | 'system' | 'anonymous';
  readonly actor_name: string;
  readonly actor_role: string;
  readonly actor_via: string;
  readonly project_id: string | null;
  readonly action: string;
  readonly target: string;
  readonly outcome: 'ok' | 'denied' | 'failed';
  readonly detail: string;
  readonly request_id: string;
  readonly peer_ip: string;
}
