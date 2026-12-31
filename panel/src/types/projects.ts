// The projects: their list, the agents of one, and what creates or imports one.

import type { ProjectRole } from './people.ts';

/** IDs of the projects the signed-in user can see, as `/api/projects` lists them. */
export type ProjectStatus = 'running' | 'starting' | 'paused' | 'stopping' | 'created' | 'done' | 'archived' | 'error';

export interface ProjectSummary {
  readonly id: string;
  readonly name: string;
  readonly status: ProjectStatus;
  /** The current phase label, such as "Build"; empty before a run starts. */
  readonly phase: string;
  readonly run: number;
  readonly archived: boolean;
  readonly error: string | null;
  /** The signed-in user's effective project role, or null for global admins/auditors. */
  readonly role: ProjectRole | null;
  /** What is being done and how far it got; absent from older controllers. */
  readonly agents_working?: number;
  readonly outcomes_proven?: number;
  readonly outcomes_total?: number;
  readonly outcomes_looks?: number;
  /** Open questions, and goals that wait for a word of the owner. */
  readonly waits_for_owner?: number;
}

/** A project's agents and what they may open, as its settings have them. */
export interface ProjectTeam {
  /** How many each cluster has at all times. */
  readonly clusters: Readonly<Record<string, number>>;
  /** The most of all clusters together, while there is work for them. */
  readonly max_agents: number;
  /** The network profile all of them have; `null` where they differ. */
  readonly network: string | null;
  /** The only sites they may open, when the project names them itself. */
  readonly sites: readonly string[];
}

/** What to change of it; what is left out stays. */
export interface TeamPatch {
  readonly team?: Readonly<Record<string, number>>;
  readonly max_agents?: number;
  readonly network?: string;
  readonly sites?: readonly string[];
}

export interface CreateProjectInput {
  readonly id: string;
  readonly name: string;
  readonly description?: string;
  readonly goal?: string;
  /** What the project is for, in the owner's words; its outcomes are made from it. */
  readonly brief?: string;
  /** Only the first outcome is worked on until the owner says yes to the list. */
  readonly show_list_first?: boolean;
  /** How many agents work on it at once; absent: what suits the workers and the models. */
  readonly agents?: number;
  /** What its agents reach: `offline` for nothing; absent, and without `sites`: everything. */
  readonly network?: string;
  /** The only sites its agents may open. */
  readonly sites?: readonly string[];
  /** The checkout its code comes from, on the controller's machine. */
  readonly import_path?: string;
}

export interface ImportProjectInput {
  readonly project: string;
  readonly path: string;
  /** Set when importing into a new project created in the same call. */
  readonly name?: string;
}
