// What the client can ask of the controller, and what goes into each request.

import type {
  AgentDetail,
  AgentsPage,
  AuditRow,
  CreateProjectInput,
  CreatedEnrollToken,
  CreatedInvitation,
  FleetData,
  GlobalRole,
  ImprovePage,
  Invitation,
  Me,
  NetworkPage,
  NewEnrollToken,
  OverviewResponse,
  PlaybookText,
  ProjectMembersResponse,
  ProjectRole,
  ProjectSummary,
  ProjectTeam,
  ProvidersPage,
  SettingsPage,
  SkillDetail,
  SkillsPage,
  TaskDetail,
  TaskPriority,
  TasksPage,
  TeamPatch,
  Transcript,
  UserRow,
  WorkerWindow,
} from '../types.ts';
import type { Findings, Progress } from '../results-model.ts';
import type { FetchFn } from './request.ts';

export interface ApiOptions {
  readonly fetch: FetchFn;
  /** Use the mockup's sample run (`?demo=1`). */
  readonly demo: boolean;
  readonly onUnauthorized: () => void;
  readonly timeoutMs?: number;
}

/** What the Agents page can do to one agent (`POST /api/agents/{id}/{action}`). */
export type AgentAction = 'pause' | 'resume' | 'stop' | 'restart';

/** `POST /api/tasks`. */
export interface NewTask {
  readonly title: string;
  readonly description: string;
  /** The cluster's id. */
  readonly cluster: string;
  readonly done_test: string;
  readonly files: readonly string[];
  readonly deps: readonly string[];
}

export interface CreateUserInput {
  readonly username: string;
  readonly display_name: string;
  readonly email?: string;
  readonly password?: string;
  readonly global_role?: GlobalRole;
}

export interface UpdateUserInput {
  readonly display_name?: string;
  readonly email?: string;
  readonly global_role?: GlobalRole;
}

export interface InvitationInput {
  readonly email?: string;
  readonly target_username?: string;
  readonly project_role?: ProjectRole;
  readonly global_role?: GlobalRole;
  readonly ttl_hours?: number;
}

export interface AcceptInvitationInput {
  readonly token: string;
  readonly username?: string;
  readonly display_name?: string;
  readonly password?: string;
  readonly email?: string;
}

export interface AcceptInvitationResult {
  readonly invitation: Invitation;
  readonly user: UserRow | null;
}

export interface AuditQuery {
  readonly project?: string;
  readonly actor?: string;
  readonly action?: string;
  readonly before?: number;
  readonly limit?: number;
}

export interface Api {
  /** The selected project for legacy HTTP calls (sent as `X-Andaime-Project`). */
  setProject(project: string | null): void;
  overview(): Promise<OverviewResponse>;
  /** The project's own numbers. */
  progress(): Promise<Progress>;
  /** What the project found; what is empty is not asked for. */
  findings(ask: Readonly<Record<string, string | number>>): Promise<Findings>;
  pause(paused: boolean): Promise<void>;
  logout(): Promise<void>;
  agents(): Promise<AgentsPage>;
  agent(id: string): Promise<AgentDetail>;
  agentAction(id: string, action: AgentAction): Promise<void>;
  messageAgent(id: string, text: string): Promise<void>;
  /** Starts an agent in a cluster; resolves to its id. */
  newAgent(cluster: string): Promise<string>;
  pauseCluster(cluster: string, paused: boolean): Promise<void>;
  /** Answers a decision card of the owner's desk with one of its options, and with the owner's words
   * where that takes some. `project`: whose card it is, when not the selected project's. */
  decide(id: number, option: string, text?: string, project?: string): Promise<void>;
  /** Tells the machine what an outcome waited for, in the owner's words. */
  answerOutcome(id: string, text: string, project?: string): Promise<void>;
  tasks(): Promise<TasksPage>;
  task(id: string): Promise<TaskDetail>;
  /** Adds a task; resolves to its id. */
  addTask(task: NewTask): Promise<string>;
  setPriority(id: string, priority: TaskPriority): Promise<void>;
  /** Gives the task to an agent; an empty `agent` means any idle agent. */
  reassign(id: string, agent: string): Promise<void>;
  split(id: string, instructions: string): Promise<void>;
  // The Network, Playbooks and Settings pages.
  network(): Promise<NetworkPage>;
  improve(): Promise<ImprovePage>;
  /** One version of a playbook: never changes. */
  playbookText(name: string, hash: string): Promise<PlaybookText>;
  skills(): Promise<SkillsPage>;
  /** One skill with its text, its versions and the last tasks that had it. */
  skill(name: string): Promise<SkillDetail>;
  settings(): Promise<SettingsPage>;
  /** An enrollment token: resolves to the token (shown once) and its row. */
  createEnrollToken(token: NewEnrollToken): Promise<CreatedEnrollToken>;
  revokeEnrollToken(id: string): Promise<void>;
  /** The Fleet page's data: the workers and the enrollment tokens, read together. */
  fleet(): Promise<FleetData>;
  /** Drains a worker (`on`), or ends its drain. */
  drainWorker(id: string, on: boolean): Promise<void>;
  revokeWorker(id: string): Promise<void>;
  /** The worker checks its checkouts now; resolves to what is wrong with them, empty when all is well. */
  checkWorker(id: string): Promise<readonly string[]>;
  /** Starts updating one worker, or all of them (`null`), to the newest stored release that fits. */
  updateWorkers(id: string | null): Promise<void>;
  /** No other worker starts its update. */
  stopUpdate(): Promise<void>;
  providers(): Promise<ProvidersPage>;
  /** The agent's latest session after `after` in `session` (both null: from its start). */
  agentMessages(id: string, session: number | null, after: number | null): Promise<Transcript>;
  /** A worker and the agents on it. */
  workerAgents(id: string): Promise<WorkerWindow>;
  // Projects and lifecycle.
  projects(): Promise<readonly ProjectSummary[]>;
  project(id: string): Promise<ProjectSummary>;
  createProject(input: CreateProjectInput): Promise<ProjectSummary>;
  /** The project's agents and what they may open. */
  team(project: string): Promise<ProjectTeam>;
  /** Changes them; whether the run has them now, or gets them when it starts. */
  saveTeam(project: string, patch: TeamPatch): Promise<'now' | 'at_the_next_start'>;
  updateProject(id: string, patch: { readonly name?: string; readonly description?: string }): Promise<ProjectSummary>;
  /** What the project is for, in the owner's words; empty when nobody has written it yet. */
  brief(project: string): Promise<string>;
  saveBrief(project: string, text: string): Promise<void>;
  startProject(id: string): Promise<void>;
  pauseProject(id: string, paused: boolean): Promise<void>;
  runNew(id: string): Promise<void>;
  archiveProject(id: string): Promise<void>;
  unarchiveProject(id: string): Promise<void>;
  /** Deletes an archived project for good. `confirm` is its id, as the owner typed it. */
  deleteProject(id: string, confirm: string): Promise<void>;
  // Identity and account.
  me(): Promise<Me>;
  changePassword(current: string | null, next: string): Promise<void>;
  // Administration: users, invitations, project members, audit.
  users(): Promise<readonly UserRow[]>;
  createUser(input: CreateUserInput): Promise<UserRow>;
  updateUser(id: string, patch: UpdateUserInput): Promise<UserRow>;
  disableUser(id: string): Promise<void>;
  enableUser(id: string): Promise<void>;
  resetUserPassword(id: string, password: string): Promise<void>;
  userInvitations(): Promise<readonly Invitation[]>;
  createUserInvitation(input: InvitationInput): Promise<CreatedInvitation>;
  projectMembers(project: string): Promise<ProjectMembersResponse>;
  projectInvitations(project: string): Promise<readonly Invitation[]>;
  createProjectInvitation(project: string, input: InvitationInput): Promise<CreatedInvitation>;
  revokeInvitation(id: string): Promise<void>;
  addProjectMember(project: string, userId: string, role: ProjectRole): Promise<void>;
  updateProjectMember(project: string, userId: string, role: ProjectRole): Promise<void>;
  removeProjectMember(project: string, userId: string): Promise<void>;
  acceptInvitation(input: AcceptInvitationInput): Promise<AcceptInvitationResult>;
  audit(query?: AuditQuery): Promise<readonly AuditRow[]>;
  projectAudit(project: string, query?: AuditQuery): Promise<readonly AuditRow[]>;
}
