// All work: every project at once.

import type { AgentState } from './agents.ts';
import type { DeskCard } from './desk.ts';

// The live `all` message, whole when the page is opened, then `all_changes`: only what differs from
// what the socket was sent before (`mergeAll` in all-model.ts puts them together).

/** How a project stands and what it is at. */
export interface AllHead {
  readonly name: string;
  /** A `ProjectStatus`; also "starting" and "stopping", and whatever a newer controller says. */
  readonly status: string;
  /** Why it could not start. */
  readonly error: string | null;
  /** Its agents but for those of the center, and how many of them are at work. */
  readonly total: number;
  readonly working: number;
  readonly goals: { readonly works: number; readonly looks: number; readonly total: number } | null;
  /** Tasks that landed since midnight. */
  readonly done_today: number;
  /** What landed last. */
  readonly news: { readonly title: string; readonly at: number } | null;
  /** Why agents are free, in a few words; may be empty. */
  readonly why: string;
  readonly overseer: { readonly id: string; readonly state: AgentState } | null;
}

export interface AllAgent {
  readonly id: string;
  readonly state: AgentState;
  /** Where its tools run; null when not known. */
  readonly worker: string | null;
  readonly task: string | null;
  /** What the task is called; empty without one. */
  readonly title: string;
}

/** A worker machine and what runs on it now, for whichever project. */
export interface AllWorker {
  readonly id: string;
  /** "online", "draining" (takes no new work), "offline". */
  readonly state: string;
  /** Commands running there, and how many it takes at once. */
  readonly running: number;
  readonly slots: number;
}

/** An outcome that waits for the owner's words. */
export interface Ask {
  readonly id: string;
  readonly says: string;
  readonly why: string;
}

/** What only the owner can answer in a project. */
export interface AllDesk {
  readonly cards: readonly DeskCard[];
  readonly asks: readonly Ask[];
}

export interface AllProject {
  readonly id: string;
  readonly head: AllHead;
  readonly desk: AllDesk;
  readonly agents: readonly AllAgent[];
}

/** What all projects together use. */
export interface AllNumbers {
  /** Tokens written in a second, over the last half minute. */
  readonly written_per_sec: number;
  /** Tokens read and written in the last minute. */
  readonly per_min: number;
  /** Tokens read and written since the first day, and since midnight UTC. */
  readonly total: number;
  readonly today: number;
}

export interface AllPage {
  /** The projects this user may see, by id. */
  readonly projects: readonly AllProject[];
  /** The workers, for who may see them; else none, and only those the agents name show. */
  readonly workers: readonly AllWorker[];
  /** Only for who may see the providers. */
  readonly numbers: AllNumbers | null;
}

/** What changed in one project; a new one has it all. */
export interface AllChange {
  readonly id: string;
  readonly head?: AllHead;
  readonly desk?: AllDesk;
  /** The agents that are new or changed, and those that left. */
  readonly agents?: readonly AllAgent[];
  readonly gone?: readonly string[];
}

export interface AllChanges {
  readonly projects: readonly AllChange[];
  /** Projects that are gone, or not this user's any more. */
  readonly removed: readonly string[];
  /** All of them, when one changed. */
  readonly workers?: readonly AllWorker[];
  readonly numbers?: AllNumbers;
}
