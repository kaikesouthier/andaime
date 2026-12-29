// The mesh: the agents drawn as neurons, and the hand-offs between them.

import type { AgentState } from './agents.ts';

/** One agent of a cluster, as the live mesh draws it. */
export interface MeshAgent {
  /** "builder-17" */
  readonly id: string;
  /** "store": one of the overview's clusters. */
  readonly cluster_id: string;
  readonly state: AgentState;
  /** Where its tools run: "w-02", or "control" for the controller itself; null when not known. */
  readonly worker: string | null;
  /** "T-188" */
  readonly task: string | null;
  /** Why it is paused or stopped; absent otherwise, and from older controllers. */
  readonly reason?: string;
}

/**
 * A hand-off between the mesh's nodes. dispatch: a master gave an agent a turn; tool: an agent
 * called a tool on its worker; result: the tool's result came back; finish: the agent handed its
 * task to the merge gate; escalate: the agent asked the overseer and paused; review: the overseer
 * reviewed a master's work.
 */
export type HandoffKind = 'dispatch' | 'tool' | 'result' | 'finish' | 'escalate' | 'review';

export interface MeshHandoff {
  /** One more than the run's previous hand-off: the panel shows each once. */
  readonly seq: number;
  readonly kind: HandoffKind;
  /** The agent; null for a review. */
  readonly agent: string | null;
  /** A review's master: 0 to 4, as `Cluster.master`; else null. */
  readonly master: number | null;
  /** A tool call's or result's worker; else null. */
  readonly worker: string | null;
  readonly at: number;
}

/** The run's agents for the live mesh: `Overview.mesh`. */
export interface Mesh {
  /** The agents of the overview's clusters (not the overseer and masters), in any order. */
  readonly agents: readonly MeshAgent[];
  /** Workers online, by name. */
  readonly workers: readonly string[];
  /** The latest hand-offs, oldest first, at most 128. Absent until the controller records them:
   * the panel then derives them from agents' state changes between two overviews. */
  readonly handoffs?: readonly MeshHandoff[];
}
