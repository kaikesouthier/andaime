// The project/account/member/invitation/audit schemas: exact type parity, parsing and failures.

import { describe, expect, expectTypeOf, it } from 'vitest';
import {
  ProtocolError,
  parseAudit,
  parseCreatedInvitation,
  parseInvitation,
  parseInvitations,
  parseLiveMessage,
  parseMe,
  parseProjectMembers,
  parseProjectSummaries,
  parseProjectSummary,
  parseUsers,
} from './schema.ts';
import type {
  AUDIT_SCHEMA,
  AUDIT_ROW_SCHEMA,
  CREATED_INVITATION_SCHEMA,
  INVITATION_SCHEMA,
  INVITATIONS_SCHEMA,
  Infer,
  ME_SCHEMA,
  MEMBER_SCHEMA,
  PROJECTS_SCHEMA,
  PROJECT_MEMBERS_SCHEMA,
  PROJECT_SUMMARY_SCHEMA,
  USERS_SCHEMA,
  USER_SCHEMA,
} from './schema.ts';
import { adminMe, createdInvitation, invitationRow, projectSummary, userRow } from './test/api.ts';
import type { AuditRow, CreatedInvitation, Invitation, Me, Member, ProjectSummary, UserRow } from './types.ts';

const member: Member = {
  project: 'hostforge',
  user_id: 'u-1',
  username: 'dana',
  display_name: 'Dana Kim',
  email: 'dana@example.com',
  role: 'operator',
  invited_by: 'owner',
  created_at: 1,
  updated_at: 2,
  last_login_at: null,
};
const audit: AuditRow = {
  id: 1,
  at: 100,
  actor_user_id: 'owner',
  actor_kind: 'user',
  actor_name: 'Owner',
  actor_role: 'admin',
  actor_via: 'cookie',
  project_id: 'hostforge',
  action: 'project.member.set',
  target: 'u-1',
  outcome: 'ok',
  detail: 'role=operator',
  request_id: '',
  peer_ip: '127.0.0.1',
};

describe('project and account schemas', () => {
  it('describe the types exactly', () => {
    expectTypeOf<Infer<typeof PROJECT_SUMMARY_SCHEMA>>().toEqualTypeOf<ProjectSummary>();
    expectTypeOf<Infer<typeof PROJECTS_SCHEMA>>().toEqualTypeOf<readonly ProjectSummary[]>();
    expectTypeOf<Infer<typeof USER_SCHEMA>>().toEqualTypeOf<UserRow>();
    expectTypeOf<Infer<typeof USERS_SCHEMA>>().toEqualTypeOf<readonly UserRow[]>();
    expectTypeOf<Infer<typeof ME_SCHEMA>>().toEqualTypeOf<Me>();
    expectTypeOf<Infer<typeof MEMBER_SCHEMA>>().toEqualTypeOf<Member>();
    expectTypeOf<Infer<typeof PROJECT_MEMBERS_SCHEMA>>().toEqualTypeOf<{ readonly project: string; readonly members: readonly Member[] }>();
    expectTypeOf<Infer<typeof INVITATION_SCHEMA>>().toEqualTypeOf<Invitation>();
    expectTypeOf<Infer<typeof INVITATIONS_SCHEMA>>().toEqualTypeOf<readonly Invitation[]>();
    expectTypeOf<Infer<typeof CREATED_INVITATION_SCHEMA>>().toEqualTypeOf<CreatedInvitation>();
    expectTypeOf<Infer<typeof AUDIT_ROW_SCHEMA>>().toEqualTypeOf<AuditRow>();
    expectTypeOf<Infer<typeof AUDIT_SCHEMA>>().toEqualTypeOf<readonly AuditRow[]>();
  });

  it('parses projects, me, members, invitations, users and audit rows', () => {
    const p = projectSummary('hostforge', 'Hostforge', { role: 'operator' });
    expect(parseProjectSummary(p)).toEqual(p);
    expect(parseProjectSummaries([p])).toEqual([p]);
    expect(parseMe(adminMe())).toEqual(adminMe());
    expect(parseProjectMembers({ project: 'hostforge', members: [member] })).toEqual({ project: 'hostforge', members: [member] });
    const inv = invitationRow();
    const created = createdInvitation({}, 'tok_x');
    expect(parseInvitations([inv])).toEqual([inv]);
    expect(parseInvitation(inv)).toEqual(inv);
    expect(parseCreatedInvitation(created)).toEqual(created);
    expect(parseUsers([userRow()])).toEqual([userRow()]);
    expect(parseAudit([audit])).toEqual([audit]);
  });

  it('accepts the starting and stopping statuses in summaries and project pushes', () => {
    const starting = projectSummary('hostforge', 'Hostforge', { status: 'starting' });
    const stopping = projectSummary('linkshort', 'Linkshort', { status: 'stopping' });
    expect(parseProjectSummary(starting)).toEqual(starting);
    expect(parseProjectSummaries([starting, stopping])).toEqual([starting, stopping]);
    expect(parseLiveMessage(JSON.stringify({ type: 'projects', data: [starting, stopping] }))).toEqual({
      type: 'projects',
      data: [starting, stopping],
    });
  });

  it('accepts optional member fields absent and refuses wrong values', () => {
    const minimal = { ...member } as Record<string, unknown>;
    delete minimal['email'];
    delete minimal['last_login_at'];
    expect(parseProjectMembers({ project: 'hostforge', members: [minimal] }).members[0]?.email).toBeUndefined();
    expect(() => parseProjectSummary({ ...projectSummary('x'), status: 'sleeping' })).toThrow(/status/);
    expect(() => parseProjectSummary({ ...projectSummary('x'), role: 'manager' })).toThrow(/role/);
    expect(() => parseUsers([{ ...userRow(), global_role: 'owner' }])).toThrow(/global_role/);
    expect(() => parseAudit([{ ...audit, outcome: 'maybe' }])).toThrow(/outcome/);
    expect(() => parseInvitations([{ ...invitationRow(), project_role: 'manager' }])).toThrow(/project_role/);
    expect(() => parseProjectMembers({ project: 'x', members: [{ ...member, role: 'boss' }] })).toThrow(ProtocolError);
  });
});

describe('project-scoped live messages', () => {
  it('keeps the optional project field and parses the new pushes', () => {
    const project = 'hostforge';
    expect(parseLiveMessage(JSON.stringify({ type: 'projects', data: [projectSummary('hostforge')] }))).toEqual({
      type: 'projects',
      data: [projectSummary('hostforge')],
    });
    expect(parseLiveMessage(JSON.stringify({ type: 'me', data: adminMe() }))).toEqual({ type: 'me', data: adminMe() });
    expect(parseLiveMessage(JSON.stringify({ type: 'watch_error', project, status: 404, error: 'no such project' }))).toEqual({
      type: 'watch_error',
      project,
      status: 404,
      error: 'no such project',
    });
    expect(parseLiveMessage(JSON.stringify({ type: 'overview', project, data: { error: 'locked' } }))).toEqual({
      type: 'overview',
      project,
      data: { error: 'locked' },
    });
    expect(parseLiveMessage(JSON.stringify({ type: 'response', id: 'r1', project, ok: true, data: null }))).toEqual({
      type: 'response',
      id: 'r1',
      project,
      ok: true,
      data: null,
    });
    expect(() => parseLiveMessage(JSON.stringify({ type: 'overview', data: { error: 'locked' }, project: 7 }))).toThrow(ProtocolError);
  });

  it('refuses a bad project field or malformed new push', () => {
    expect(() => parseLiveMessage(JSON.stringify({ type: 'projects', data: [{ id: 1 }] }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'me', data: { global_role: 'admin' } }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'watch_error', project: 5, status: 404, error: 'x' }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'agents', project: 5, data: {} }))).toThrow(ProtocolError);
  });
});
