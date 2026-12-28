// A fake `Api` for page tests: every call is a spy that resolves with the demo's data, or with
// nothing for the actions. Tests override single methods.

import { vi } from 'vitest';
import type { Mock } from 'vitest';
import type { Api } from '../api.ts';
import type { CreatedInvitation, Invitation, Me, ProjectSummary, UserRow } from '../types.ts';
import { AGENTS, FLEET, PROVIDERS, TASKS, TRANSCRIPT, WORKER_WINDOWS, agentDetail, taskDetail } from './demo.ts';
import { FINDINGS, PROGRESS } from './demo-results.ts';
import { DEMO } from './fixtures.ts';
import { IMPROVE, NETWORK, SETTINGS, SKILLS, playbookText, skillDetail } from './demo-pages.ts';

/** The API as spies, so tests can read their calls. */
export type FakeApi = { readonly [K in keyof Api]: Mock<Api[K]> };

export function fakeApi(over: Partial<FakeApi> = {}): FakeApi {
  const api: FakeApi = {
    setProject: vi.fn<Api['setProject']>(() => undefined),
    overview: vi.fn<Api['overview']>(() => Promise.resolve(DEMO)),
    progress: vi.fn<Api['progress']>(() => Promise.resolve(PROGRESS)),
    findings: vi.fn<Api['findings']>(() => Promise.resolve(FINDINGS)),
    pause: vi.fn<Api['pause']>(() => Promise.resolve()),
    logout: vi.fn<Api['logout']>(() => Promise.resolve()),
    agents: vi.fn<Api['agents']>(() => Promise.resolve(AGENTS)),
    agent: vi.fn<Api['agent']>((id: string) => Promise.resolve(agentDetail(id))),
    agentAction: vi.fn<Api['agentAction']>(() => Promise.resolve()),
    messageAgent: vi.fn<Api['messageAgent']>(() => Promise.resolve()),
    newAgent: vi.fn<Api['newAgent']>(() => Promise.resolve('builder-99')),
    pauseCluster: vi.fn<Api['pauseCluster']>(() => Promise.resolve()),
    decide: vi.fn<Api['decide']>(() => Promise.resolve()),
    answerOutcome: vi.fn<Api['answerOutcome']>(() => Promise.resolve()),
    tasks: vi.fn<Api['tasks']>(() => Promise.resolve(TASKS)),
    task: vi.fn<Api['task']>((id: string) => Promise.resolve(taskDetail(id))),
    addTask: vi.fn<Api['addTask']>(() => Promise.resolve('T-400')),
    setPriority: vi.fn<Api['setPriority']>(() => Promise.resolve()),
    reassign: vi.fn<Api['reassign']>(() => Promise.resolve()),
    split: vi.fn<Api['split']>(() => Promise.resolve()),
    network: vi.fn<Api['network']>(() => Promise.resolve(NETWORK)),
    improve: vi.fn<Api['improve']>(() => Promise.resolve(IMPROVE)),
    playbookText: vi.fn<Api['playbookText']>((name: string, hash: string) => Promise.resolve(playbookText(name, hash))),
    skills: vi.fn<Api['skills']>(() => Promise.resolve(SKILLS)),
    skill: vi.fn<Api['skill']>((name: string) => Promise.resolve(skillDetail(name))),
    settings: vi.fn<Api['settings']>(() => Promise.resolve(SETTINGS)),
    createEnrollToken: vi.fn<Api['createEnrollToken']>(() =>
      Promise.resolve({ token: 'andaime-enroll-v1.0123456789abcdef', row: { id: '01kcz', label: 'new', created_at: 0, expires_at: 1, max_uses: 1, uses: 0, revoked: false } }),
    ),
    revokeEnrollToken: vi.fn<Api['revokeEnrollToken']>(() => Promise.resolve()),
    fleet: vi.fn<Api['fleet']>(() => Promise.resolve(FLEET)),
    drainWorker: vi.fn<Api['drainWorker']>(() => Promise.resolve()),
    revokeWorker: vi.fn<Api['revokeWorker']>(() => Promise.resolve()),
    checkWorker: vi.fn<Api['checkWorker']>(() => Promise.resolve([])),
    updateWorkers: vi.fn<Api['updateWorkers']>(() => Promise.resolve()),
    stopUpdate: vi.fn<Api['stopUpdate']>(() => Promise.resolve()),
    providers: vi.fn<Api['providers']>(() => Promise.resolve(PROVIDERS)),
    agentMessages: vi.fn<Api['agentMessages']>((id: string) => Promise.resolve({ ...TRANSCRIPT, agent: id })),
    workerAgents: vi.fn<Api['workerAgents']>((id: string) => {
      const w = WORKER_WINDOWS[id];
      return w ? Promise.resolve(w) : Promise.reject(new Error(`no demo worker ${id}`));
    }),
    projects: vi.fn<Api['projects']>(() => Promise.resolve([])),
    project: vi.fn<Api['project']>((id: string) => Promise.resolve(projectSummary(id))),
    createProject: vi.fn<Api['createProject']>((input) => Promise.resolve(projectSummary(input.id, input.name))),
    updateProject: vi.fn<Api['updateProject']>((id, patch) => Promise.resolve(projectSummary(id, patch.name ?? id))),
    team: vi.fn<Api['team']>(() => Promise.resolve({ clusters: { build: 5, research: 1 }, max_agents: 6, network: 'direct', sites: [] })),
    saveTeam: vi.fn<Api['saveTeam']>(() => Promise.resolve('now')),
    brief: vi.fn<Api['brief']>(() => Promise.resolve('')),
    saveBrief: vi.fn<Api['saveBrief']>(() => Promise.resolve()),
    startProject: vi.fn<Api['startProject']>(() => Promise.resolve()),
    pauseProject: vi.fn<Api['pauseProject']>(() => Promise.resolve()),
    runNew: vi.fn<Api['runNew']>(() => Promise.resolve()),
    archiveProject: vi.fn<Api['archiveProject']>(() => Promise.resolve()),
    unarchiveProject: vi.fn<Api['unarchiveProject']>(() => Promise.resolve()),
    deleteProject: vi.fn<Api['deleteProject']>(() => Promise.resolve()),
    me: vi.fn<Api['me']>(() => Promise.resolve(adminMe())),
    changePassword: vi.fn<Api['changePassword']>(() => Promise.resolve()),
    users: vi.fn<Api['users']>(() => Promise.resolve([])),
    createUser: vi.fn<Api['createUser']>((input) => Promise.resolve(userRow({ id: 'u-new', username: input.username, display_name: input.display_name }))),
    updateUser: vi.fn<Api['updateUser']>((id, patch) => Promise.resolve(userRow({ id, display_name: patch.display_name ?? 'User', email: patch.email ?? null, global_role: patch.global_role ?? 'member' }))),
    disableUser: vi.fn<Api['disableUser']>(() => Promise.resolve()),
    enableUser: vi.fn<Api['enableUser']>(() => Promise.resolve()),
    resetUserPassword: vi.fn<Api['resetUserPassword']>(() => Promise.resolve()),
    userInvitations: vi.fn<Api['userInvitations']>(() => Promise.resolve([])),
    createUserInvitation: vi.fn<Api['createUserInvitation']>(() => Promise.resolve(createdInvitation())),
    projectMembers: vi.fn<Api['projectMembers']>((project: string) => Promise.resolve({ project, members: [] })),
    projectInvitations: vi.fn<Api['projectInvitations']>(() => Promise.resolve([])),
    createProjectInvitation: vi.fn<Api['createProjectInvitation']>(() => Promise.resolve(createdInvitation())),
    revokeInvitation: vi.fn<Api['revokeInvitation']>(() => Promise.resolve()),
    addProjectMember: vi.fn<Api['addProjectMember']>(() => Promise.resolve()),
    updateProjectMember: vi.fn<Api['updateProjectMember']>(() => Promise.resolve()),
    removeProjectMember: vi.fn<Api['removeProjectMember']>(() => Promise.resolve()),
    acceptInvitation: vi.fn<Api['acceptInvitation']>(() => Promise.resolve({ invitation: invitationRow(), user: null })),
    audit: vi.fn<Api['audit']>(() => Promise.resolve([])),
    projectAudit: vi.fn<Api['projectAudit']>(() => Promise.resolve([])),
  };
  return { ...api, ...over };
}

/** A project summary for page tests. */
export function projectSummary(id: string, name = id, over: Partial<ProjectSummary> = {}): ProjectSummary {
  return { id, name, status: 'running', phase: 'Build', run: 3, archived: false, error: null, role: null, ...over };
}

/** A signed-in system admin (Owner), as the legacy owner token resolves. */
export function adminMe(over: Partial<Me> = {}): Me {
  return {
    user: userRow({ id: 'owner', username: 'owner', display_name: 'Owner', global_role: 'admin', is_system: true }),
    global_role: 'admin',
    memberships: [],
    auth_level: 'token',
    via: 'cookie',
    ...over,
  };
}

export function userRow(over: Partial<UserRow> = {}): UserRow {
  return {
    id: 'u-1',
    username: 'dana',
    display_name: 'Dana Kim',
    email: 'dana@example.com',
    global_role: 'member',
    status: 'active',
    is_system: false,
    created_at: 1,
    updated_at: 1,
    last_login_at: null,
    ...over,
  };
}

export function invitationRow(over: Partial<Invitation> = {}): Invitation {
  return {
    id: 'inv-1',
    project_id: 'hostforge',
    global_role: null,
    project_role: 'developer',
    email: 'sam@example.com',
    target_username: null,
    invited_by: 'owner',
    created_at: 1,
    expires_at: Date.now() + 86_400_000,
    accepted_at: null,
    accepted_by: null,
    revoked_at: null,
    ...over,
  };
}

export function createdInvitation(over: Partial<Invitation> = {}, token = 'tok_invite'): CreatedInvitation {
  return { invitation: invitationRow(over), token };
}
