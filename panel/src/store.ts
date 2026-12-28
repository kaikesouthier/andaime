// The panel's state, shared by the shell and the current page: the latest overview, the agents
// and tasks pages with the detail being watched, the last errors, and the live connection.
// Listeners run after every change. Global slices survive project switches; project-scoped slices
// are cleared by `clearProjectScope()`.

import type { ConnectionState } from './live.ts';
import type { PopBatch } from './pops.ts';
import type { AgentDetail, AgentsPage, Overview, TaskDetail, TasksPage } from './types.ts';
import type { ImprovePage, NetworkPage, SettingsPage } from './types.ts';
import type { AllPage, FleetData, ProvidersPage, SkillDetail, SkillsPage } from './types.ts';
import type { AuditRow, Invitation, Me, Member, ProjectSummary, UserRow } from './types.ts';

export interface MemberList {
  readonly project: string;
  readonly members: readonly Member[];
}

export interface InviteList {
  readonly project: string;
  readonly invitations: readonly Invitation[];
}

/** One skill as it was asked for; `detail` is null when there is none of that name. */
export interface ShownSkill {
  readonly name: string;
  readonly detail: SkillDetail | null;
}

export interface AppState {
  // Global slices.
  readonly overview: Overview | null;
  /** When `overview` arrived (ms since the epoch), for the run timer. */
  readonly receivedAt: number;
  /** Why the last load failed, until data arrives again. */
  readonly error: string | null;
  readonly connection: ConnectionState;
  readonly agents: AgentsPage | null;
  /** Why the agents could not load, until they do. */
  readonly agentsError: string | null;
  readonly tasks: TasksPage | null;
  readonly tasksError: string | null;
  /** The latest detail of a watched agent; pages check its id against their selection. */
  readonly agent: AgentDetail | null;
  readonly task: TaskDetail | null;
  /** Why the watched agent's or task's detail could not load. */
  readonly detailError: string | null;
  /** The Network, Playbooks and Settings pages, and why each could not load. */
  readonly network: NetworkPage | null;
  readonly networkError: string | null;
  readonly improve: ImprovePage | null;
  readonly improveError: string | null;
  /** The Skills page, and the skill opened on it. */
  readonly skills: SkillsPage | null;
  readonly skill: ShownSkill | null;
  /** Why the skills, or the opened one, could not load. */
  readonly skillsError: string | null;
  readonly settings: SettingsPage | null;
  readonly settingsError: string | null;
  /** The Fleet page's workers and tokens. */
  readonly fleet: FleetData | null;
  readonly fleetError: string | null;
  readonly providers: ProvidersPage | null;
  readonly providersError: string | null;
  /** Every project at once, for "All work": of no project, so a switch keeps it. */
  readonly all: AllPage | null;
  readonly allError: string | null;
  /** The latest pops (a task merged, an agent paused), for the mesh's bursts. */
  readonly pops: PopBatch | null;
  /** Identity and projects: null while unknown/loading; legacy mode keeps them null. */
  readonly me: Me | null;
  readonly meError: string | null;
  readonly projects: readonly ProjectSummary[] | null;
  readonly projectsError: string | null;
  readonly selectedProject: string | null;
  /** True between selecting a project and its first push or error. */
  readonly switching: boolean;
  /** Bumped on every project switch so late pushes and responses can be dropped. */
  readonly projectGeneration: number;
  /** Set when an explicit deep link names a project the user cannot see. */
  readonly notFoundProject: string | null;
  /** Set when a 401 stopped the live socket and the re-auth dialog is up. */
  readonly sessionExpired: boolean;
  // Project members/invitations of the selected project, and the controller-wide administration
  // slices used by the Members, Access and Activity views.
  readonly projectMembers: MemberList | null;
  readonly projectMembersError: string | null;
  readonly projectInvites: InviteList | null;
  readonly projectInvitesError: string | null;
  readonly users: readonly UserRow[] | null;
  readonly usersError: string | null;
  readonly userInvites: readonly Invitation[] | null;
  readonly userInvitesError: string | null;
  readonly accessMembers: Readonly<Record<string, readonly Member[]>> | null;
  readonly accessMembersError: string | null;
  readonly accessInvites: readonly Invitation[] | null;
  readonly accessInvitesError: string | null;
  readonly audit: readonly AuditRow[] | null;
  readonly auditError: string | null;
  readonly projectAudit: readonly AuditRow[] | null;
  readonly projectAuditError: string | null;
}

export const INITIAL_STATE: AppState = {
  overview: null,
  receivedAt: 0,
  error: null,
  connection: 'connecting',
  agents: null,
  agentsError: null,
  tasks: null,
  tasksError: null,
  agent: null,
  task: null,
  detailError: null,
  network: null,
  networkError: null,
  improve: null,
  improveError: null,
  skills: null,
  skill: null,
  skillsError: null,
  settings: null,
  settingsError: null,
  fleet: null,
  fleetError: null,
  providers: null,
  providersError: null,
  all: null,
  allError: null,
  pops: null,
  me: null,
  meError: null,
  projects: null,
  projectsError: null,
  selectedProject: null,
  switching: false,
  projectGeneration: 0,
  notFoundProject: null,
  sessionExpired: false,
  projectMembers: null,
  projectMembersError: null,
  projectInvites: null,
  projectInvitesError: null,
  users: null,
  usersError: null,
  userInvites: null,
  userInvitesError: null,
  accessMembers: null,
  accessMembersError: null,
  accessInvites: null,
  accessInvitesError: null,
  audit: null,
  auditError: null,
  projectAudit: null,
  projectAuditError: null,
};

/** The project-scoped slices to clear when the selected project changes. */
export function clearProjectScope(): Partial<AppState> {
  return {
    overview: null,
    receivedAt: 0,
    error: null,
    agents: null,
    agentsError: null,
    tasks: null,
    tasksError: null,
    agent: null,
    task: null,
    detailError: null,
    network: null,
    networkError: null,
    improve: null,
    improveError: null,
    skills: null,
    skill: null,
    skillsError: null,
    settings: null,
    settingsError: null,
    providers: null,
    providersError: null,
    pops: null,
    switching: true,
    projectMembers: null,
    projectMembersError: null,
    projectInvites: null,
    projectInvitesError: null,
    projectAudit: null,
    projectAuditError: null,
  };
}

type Listener<T> = (state: T, prev: T) => void;

export class Store<T extends object> {
  #state: T;
  readonly #listeners = new Set<Listener<T>>();

  constructor(initial: T) {
    this.#state = initial;
  }

  get(): T {
    return this.#state;
  }

  set(patch: Partial<T>): void {
    const prev = this.#state;
    const next = { ...prev, ...patch };
    const keys = Object.keys(patch) as (keyof T)[];
    if (keys.every((k) => Object.is(prev[k], next[k]))) return;
    this.#state = next;
    for (const fn of this.#listeners) fn(next, prev);
  }

  subscribe(fn: Listener<T>): () => void {
    this.#listeners.add(fn);
    return () => this.#listeners.delete(fn);
  }
}
