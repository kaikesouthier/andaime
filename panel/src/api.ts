// The controller's HTTP API: same origin, session cookie. Requests that change something carry
// `X-Andaime-Request: 1`. A 401 anywhere means the session ended: the client hands over to
// `onUnauthorized` (the panel goes to /login) and rejects with `UnauthorizedError`.

import { isErrorBody, parseAgentDetail, parseAgentsPage, parseAudit, parseCreatedInvitation, parseInvitation, parseInvitations, parseMe, parseOverviewResponse, parseProjectMembers, parseProjectSummaries, parseProjectSummary, parseTaskDetail, parseTasksPage, parseUser, parseUsers } from './schema.ts';
import type { AgentDetail, AgentsPage, AuditRow, CreatedInvitation, CreateProjectInput, GlobalRole, Invitation, Me, OverviewResponse, ProjectMembersResponse, ProjectRole, ProjectSummary, ProjectTeam, TaskDetail, TaskPriority, TasksPage, TeamPatch, UserRow } from './types.ts';
import { parseBrief, parseCreatedToken, parseImprovePage, parseNetworkPage, parsePlaybookText, parseSettingsPage, parseSkillDetail, parseSkillsPage, parseTeam } from './schema.ts';
import { parseProvidersPage, parseTokens, parseTranscript, parseUpdates, parseWorkerCheck, parseWorkerWindow, parseWorkers } from './schema.ts';
import type { FleetData, ProvidersPage, SkillDetail, SkillsPage, Transcript, WorkerWindow } from './types.ts';
import type {
  CreatedEnrollToken,
  ImprovePage,
  NetworkPage,
  NewEnrollToken,
  PlaybookText,
  SettingsPage,
} from './types.ts';
import { parseFindings, parseProgress } from './results-model.ts';
import type { Findings, Progress } from './results-model.ts';

export class ApiError extends Error {
  override name = 'ApiError';
  /** HTTP status, or 0 when the controller could not be reached. */
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

export class UnauthorizedError extends ApiError {
  override name = 'UnauthorizedError';

  constructor() {
    super('Signed out.', 401);
  }
}

export type FetchFn = (input: string, init: RequestInit) => Promise<Response>;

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

const DEFAULT_TIMEOUT_MS = 15_000;
/** The controller gives a worker 60 s for its check. */
const WORKER_CHECK_TIMEOUT_MS = 65_000;

async function readJson(res: Response): Promise<unknown> {
  try {
    return (await res.json()) as unknown;
  } catch {
    return null;
  }
}

/** One JSON request, with a timeout; network failures and timeouts become `ApiError(…, 0)`. */
export async function requestJson(
  fetchFn: FetchFn,
  method: 'GET' | 'POST' | 'PATCH' | 'DELETE',
  url: string,
  opts: { readonly body?: unknown; readonly change?: boolean; readonly timeoutMs?: number; readonly headers?: Readonly<Record<string, string>> } = {},
): Promise<{ readonly status: number; readonly body: unknown }> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  if (opts.headers !== undefined) Object.assign(headers, opts.headers);
  if (opts.change === true) headers['X-Andaime-Request'] = '1';
  const init: RequestInit = { method, headers, credentials: 'same-origin', cache: 'no-store' };
  if (opts.body !== undefined) {
    headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(opts.body);
  }
  const ctrl = new AbortController();
  init.signal = ctrl.signal;
  const timer = setTimeout(() => {
    ctrl.abort();
  }, opts.timeoutMs ?? DEFAULT_TIMEOUT_MS);
  try {
    const res = await fetchFn(url, init);
    return { status: res.status, body: await readJson(res) };
  } catch {
    throw new ApiError(
      ctrl.signal.aborted ? 'The controller did not answer in time.' : 'Could not reach the controller.',
      0,
    );
  } finally {
    clearTimeout(timer);
  }
}

/** The `id` of a creation's answer, `{"id": "…"}`. */
function createdId(body: unknown): string {
  const id = typeof body === 'object' && body !== null && 'id' in body ? body.id : undefined;
  if (typeof id !== 'string') throw new ApiError('The controller did not say what it created.', 200);
  return id;
}

function failure(status: number, body: unknown): ApiError {
  const msg = isErrorBody(body) ? body.error : `The controller answered ${status}.`;
  return new ApiError(msg, status);
}

export function createApi(opts: ApiOptions): Api {
  let selectedProject: string | null = null;
  const projectHeaders = (): Readonly<Record<string, string>> =>
    selectedProject !== null && !opts.demo ? { 'X-Andaime-Project': selectedProject } : {};
  const call = async (
    method: 'GET' | 'POST' | 'PATCH' | 'DELETE',
    url: string,
    body?: unknown,
    withProject = true,
    timeoutMs = opts.timeoutMs,
  ): Promise<unknown> => {
    const headers = withProject ? projectHeaders() : {};
    const res = await requestJson(opts.fetch, method, url, {
      body,
      change: method !== 'GET',
      headers,
      ...(timeoutMs === undefined ? {} : { timeoutMs }),
    });
    if (res.status === 401) {
      opts.onUnauthorized();
      throw new UnauthorizedError();
    }
    if (res.status < 200 || res.status >= 300) throw failure(res.status, res.body);
    return res.body;
  };
  const q = opts.demo ? '?demo=1' : '';
  const agentUrl = (id: string): string => `/api/agents/${encodeURIComponent(id)}`;
  const taskUrl = (id: string): string => `/api/tasks/${encodeURIComponent(id)}`;
  const workerUrl = (id: string): string => `/api/workers/${encodeURIComponent(id)}`;
  const projectUrl = (project: string, tail = ''): string => `/api/projects/${encodeURIComponent(project)}${tail}`;
  /** A named project's own address, or the selected project's, which the header names. */
  const of = (project: string | undefined, tail: string): string => (project === undefined ? `/api${tail}` : projectUrl(project, tail));
  const auditQs = (query: AuditQuery | undefined): string => {
    if (query === undefined) return '';
    const p = new URLSearchParams();
    for (const [k, v] of Object.entries(query)) if (v !== undefined) p.set(k, String(v));
    const s = p.toString();
    return s === '' ? '' : `?${s}`;
  };
  return {
    setProject(project) {
      selectedProject = project;
    },
    async overview() {
      return parseOverviewResponse(await call('GET', `/api/overview${q}`));
    },
    async progress() {
      return parseProgress(await call('GET', `/api/progress${q}`));
    },
    async findings(ask) {
      const said = Object.entries(ask).filter(([, v]) => v !== '' && v !== 0);
      const params = new URLSearchParams([...(opts.demo ? [['demo', '1']] : []), ...said.map(([k, v]) => [k, String(v)])]);
      return parseFindings(await call('GET', `/api/findings?${params.toString()}`));
    },
    async pause(paused) {
      await call('POST', '/api/run/pause', { paused });
    },
    async logout() {
      await call('POST', '/api/logout');
    },
    async agents() {
      return parseAgentsPage(await call('GET', `/api/agents${q}`));
    },
    async agent(id) {
      return parseAgentDetail(await call('GET', `${agentUrl(id)}${q}`));
    },
    async agentAction(id, action) {
      await call('POST', `${agentUrl(id)}/${action}`);
    },
    async messageAgent(id, text) {
      await call('POST', `${agentUrl(id)}/message`, { text });
    },
    async newAgent(cluster) {
      return createdId(await call('POST', '/api/agents', { cluster }));
    },
    async pauseCluster(cluster, paused) {
      await call('POST', `/api/clusters/${encodeURIComponent(cluster)}/pause`, { paused });
    },
    async decide(id, option, text, project) {
      await call('POST', of(project, `/decisions/${String(id)}`), text === undefined ? { option } : { option, text }, project === undefined);
    },
    async answerOutcome(id, text, project) {
      await call('POST', of(project, `/outcomes/${encodeURIComponent(id)}/answer`), { text }, project === undefined);
    },
    async tasks() {
      return parseTasksPage(await call('GET', `/api/tasks${q}`));
    },
    async task(id) {
      return parseTaskDetail(await call('GET', `${taskUrl(id)}${q}`));
    },
    async addTask(task) {
      return createdId(await call('POST', '/api/tasks', task));
    },
    async setPriority(id, priority) {
      await call('POST', `${taskUrl(id)}/priority`, { priority });
    },
    async reassign(id, agent) {
      await call('POST', `${taskUrl(id)}/reassign`, { agent });
    },
    async split(id, instructions) {
      await call('POST', `${taskUrl(id)}/split`, { instructions });
    },
    async network() {
      return parseNetworkPage(await call('GET', `/api/network${q}`));
    },
    async improve() {
      return parseImprovePage(await call('GET', `/api/improve${q}`));
    },
    async playbookText(name, hash) {
      return parsePlaybookText(await call('GET', `/api/playbooks/${encodeURIComponent(name)}/${encodeURIComponent(hash)}${q}`));
    },
    async skills() {
      return parseSkillsPage(await call('GET', `/api/skills${q}`));
    },
    async skill(name) {
      return parseSkillDetail(await call('GET', `/api/skills/${encodeURIComponent(name)}${q}`));
    },
    async settings() {
      return parseSettingsPage(await call('GET', `/api/settings${q}`));
    },
    async createEnrollToken(token) {
      return parseCreatedToken(await call('POST', '/api/tokens', token));
    },
    async revokeEnrollToken(id) {
      await call('DELETE', `/api/tokens/${encodeURIComponent(id)}`);
    },
    async fleet() {
      const [workers, tokens, updates] = await Promise.all([
        call('GET', `/api/workers${q}`),
        call('GET', `/api/tokens${q}`),
        call('GET', `/api/updates${q}`),
      ]);
      return { workers: parseWorkers(workers), tokens: parseTokens(tokens), updates: parseUpdates(updates) };
    },
    async updateWorkers(id) {
      await call('POST', '/api/updates', id === null ? {} : { worker: id });
    },
    async stopUpdate() {
      await call('POST', '/api/updates/stop');
    },
    async drainWorker(id, on) {
      await call('POST', `${workerUrl(id)}/drain`, { on });
    },
    async revokeWorker(id) {
      await call('POST', `${workerUrl(id)}/revoke`);
    },
    async checkWorker(id) {
      return parseWorkerCheck(await call('POST', `${workerUrl(id)}/doctor`, undefined, true, WORKER_CHECK_TIMEOUT_MS)).report.problems;
    },
    async providers() {
      return parseProvidersPage(await call('GET', `/api/providers${q}`));
    },
    async agentMessages(id, session, after) {
      const p = new URLSearchParams(opts.demo ? { demo: '1' } : {});
      if (session !== null) p.set('session', String(session));
      if (after !== null) p.set('after', String(after));
      const qs = p.toString();
      return parseTranscript(await call('GET', `${agentUrl(id)}/messages${qs === '' ? '' : `?${qs}`}`));
    },
    async workerAgents(id) {
      return parseWorkerWindow(await call('GET', `${workerUrl(id)}/agents${q}`));
    },
    async projects() {
      return parseProjectSummaries(await call('GET', '/api/projects', undefined, false));
    },
    async project(id) {
      return parseProjectSummary(await call('GET', projectUrl(id), undefined, false));
    },
    async createProject(input) {
      return projectFromBody(await call('POST', '/api/projects', input, false), input.id, input.name);
    },
    async updateProject(id, patch) {
      return projectFromBody(await call('PATCH', projectUrl(id), patch, false), id, patch.name ?? id);
    },
    async team(project) {
      return parseTeam(await call('GET', projectUrl(project), undefined, false));
    },
    async saveTeam(project, patch) {
      // A run at work is stopped and started for it: its agents end their turn first.
      const body = await call('PATCH', projectUrl(project), patch, false, 120_000);
      return typeof body === 'object' && body !== null && 'takes_effect' in body && body.takes_effect === 'now' ? 'now' : 'at_the_next_start';
    },
    async brief(project) {
      try {
        return parseBrief(await call('GET', projectUrl(project, '/brief'), undefined, false)).text;
      } catch (e: unknown) {
        if (e instanceof ApiError && e.status === 404) return '';
        throw e;
      }
    },
    async saveBrief(project, text) {
      await call('POST', projectUrl(project, '/brief'), { text }, false);
    },
    async startProject(id) {
      await call('POST', projectUrl(id, '/start'), undefined, false);
    },
    async pauseProject(id, paused) {
      await call('POST', projectUrl(id, '/pause'), { paused }, false);
    },
    async runNew(id) {
      await call('POST', projectUrl(id, '/run/new'), undefined, false);
    },
    async archiveProject(id) {
      await call('POST', projectUrl(id, '/archive'), undefined, false);
    },
    async unarchiveProject(id) {
      await call('POST', projectUrl(id, '/unarchive'), undefined, false);
    },
    async deleteProject(id, confirm) {
      await call('POST', projectUrl(id, '/delete'), { confirm }, false);
    },
    async me() {
      return parseMe(await call('GET', '/api/auth/me', undefined, false));
    },
    async changePassword(current, next) {
      const body: Record<string, string> = { new_password: next };
      if (current !== null) body['current_password'] = current;
      await call('POST', '/api/auth/password', body, false);
    },
    async users() {
      return parseUsers(await call('GET', '/api/users', undefined, false));
    },
    async createUser(input) {
      const body = await call('POST', '/api/users', input, false);
      const u = isRecord(body) && 'user' in body ? body['user'] : body;
      return parseUser(u);
    },
    async updateUser(id, patch) {
      const body = await call('PATCH', `/api/users/${encodeURIComponent(id)}`, patch, false);
      const u = isRecord(body) && 'user' in body ? body['user'] : body;
      return parseUser(u);
    },
    async disableUser(id) {
      await call('POST', `/api/users/${encodeURIComponent(id)}/disable`, undefined, false);
    },
    async enableUser(id) {
      await call('POST', `/api/users/${encodeURIComponent(id)}/enable`, undefined, false);
    },
    async resetUserPassword(id, password) {
      await call('POST', `/api/users/${encodeURIComponent(id)}/reset-password`, { password }, false);
    },
    async userInvitations() {
      return parseInvitations(await call('GET', '/api/users/invitations', undefined, false));
    },
    async createUserInvitation(input) {
      return parseCreatedInvitation(await call('POST', '/api/users/invitations', input, false));
    },
    async projectMembers(project) {
      return parseProjectMembers(await call('GET', projectUrl(project, '/members'), undefined, false));
    },
    async projectInvitations(project) {
      return parseInvitations(await call('GET', projectUrl(project, '/invitations'), undefined, false));
    },
    async createProjectInvitation(project, input) {
      return parseCreatedInvitation(await call('POST', projectUrl(project, '/invitations'), input, false));
    },
    async revokeInvitation(id) {
      await call('DELETE', `/api/invitations/${encodeURIComponent(id)}`, undefined, false);
    },
    async addProjectMember(project, userId, role) {
      await call('POST', projectUrl(project, '/members'), { user_id: userId, role }, false);
    },
    async updateProjectMember(project, userId, role) {
      await call('PATCH', projectUrl(project, `/members/${encodeURIComponent(userId)}`), { role }, false);
    },
    async removeProjectMember(project, userId) {
      await call('DELETE', projectUrl(project, `/members/${encodeURIComponent(userId)}`), undefined, false);
    },
    async acceptInvitation(input) {
      const body = await call('POST', '/api/invitations/accept', input, false);
      const inv = isRecord(body) && 'invitation' in body ? body['invitation'] : null;
      const parsed = parseInvitation(inv);
      const user = isRecord(body) && 'user' in body && body['user'] !== null && body['user'] !== undefined ? parseUser(body['user']) : null;
      return { invitation: parsed, user };
    },
    async audit(query) {
      return parseAudit(await call('GET', `/api/audit${auditQs(query)}`, undefined, false));
    },
    async projectAudit(project, query) {
      return parseAudit(await call('GET', projectUrl(project, `/audit${auditQs(query)}`), undefined, false));
    },
  };
}

function isRecord(v: unknown): v is Readonly<Record<string, unknown>> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

/** Reads a project summary from a creation/update response, filling in what the server omitted. */
function projectFromBody(body: unknown, id: string, name: string): ProjectSummary {
  const raw = isRecord(body) && 'project' in body ? body['project'] : body;
  if (isRecord(raw) && typeof raw['id'] === 'string' && typeof raw['name'] === 'string' && typeof raw['status'] === 'string') {
    return parseProjectSummary(raw);
  }
  const rid = isRecord(raw) && typeof raw['id'] === 'string' ? raw['id'] : id;
  return { id: rid, name, status: 'created', phase: '', run: 0, archived: false, error: null, role: null };
}

export type LoginResult = { readonly ok: true } | { readonly ok: false; readonly error: string };

/** Exchanges the owner token for a session cookie. */
export async function login(fetchFn: FetchFn, token: string): Promise<LoginResult> {
  return loginRequest(fetchFn, { token });
}

/** Signs in with a local account's username and password. */
export async function loginWithPassword(fetchFn: FetchFn, username: string, password: string): Promise<LoginResult> {
  return loginRequest(fetchFn, { username, password });
}

async function loginRequest(fetchFn: FetchFn, body: { readonly token?: string; readonly username?: string; readonly password?: string }): Promise<LoginResult> {
  let res: { readonly status: number; readonly body: unknown };
  try {
    res = await requestJson(fetchFn, 'POST', '/api/login', { body });
  } catch (e) {
    return { ok: false, error: e instanceof ApiError ? e.message : 'Sign-in failed.' };
  }
  if (res.status >= 200 && res.status < 300) return { ok: true };
  return { ok: false, error: failure(res.status, res.body).message };
}
