// The controller's HTTP API: same origin, session cookie. Requests that change something carry
// `X-Andaime-Request: 1`. A 401 anywhere means the session ended: the client hands over to
// `onUnauthorized` (the panel goes to /login) and rejects with `UnauthorizedError`.

import {
  parseAgentDetail,
  parseAgentsPage,
  parseAudit,
  parseBrief,
  parseCreatedInvitation,
  parseCreatedToken,
  parseImprovePage,
  parseInvitation,
  parseInvitations,
  parseMe,
  parseNetworkPage,
  parseOverviewResponse,
  parsePlaybookText,
  parseProjectMembers,
  parseProjectSummaries,
  parseProjectSummary,
  parseProvidersPage,
  parseSettingsPage,
  parseSkillDetail,
  parseSkillsPage,
  parseTaskDetail,
  parseTasksPage,
  parseTeam,
  parseTokens,
  parseTranscript,
  parseUpdates,
  parseUser,
  parseUsers,
  parseWorkerCheck,
  parseWorkerWindow,
  parseWorkers,
} from './schema.ts';
import type { ProjectSummary } from './types.ts';
import { parseFindings, parseProgress } from './results-model.ts';
import type { Api, ApiOptions, AuditQuery } from './api/contract.ts';
import { ApiError, UnauthorizedError, failure, requestJson } from './api/request.ts';

export { ApiError, UnauthorizedError, requestJson } from './api/request.ts';
export type { FetchFn } from './api/request.ts';
export type {
  AcceptInvitationInput,
  AcceptInvitationResult,
  AgentAction,
  Api,
  ApiOptions,
  AuditQuery,
  CreateUserInput,
  InvitationInput,
  NewTask,
  UpdateUserInput,
} from './api/contract.ts';
export { login, loginWithPassword } from './api/login.ts';
export type { LoginResult } from './api/login.ts';

/** The controller gives a worker 60 s for its check. */
const WORKER_CHECK_TIMEOUT_MS = 65_000;

/** The `id` of a creation's answer, `{"id": "…"}`. */
function createdId(body: unknown): string {
  const id = typeof body === 'object' && body !== null && 'id' in body ? body.id : undefined;
  if (typeof id !== 'string') throw new ApiError('The controller did not say what it created.', 200);
  return id;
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
