// The Overview, as built by `crates/andaime-controller/src/overview.rs` (`snapshot()` for a real run,
// `demo()` for the mockup's sample run) and sent by `panel.rs`.

import type { Desk } from './desk.ts';
import type { Mesh } from './mesh.ts';
import type { Outcomes } from './outcomes.ts';
import type { TranscriptPicture } from './windows.ts';

/** Milliseconds since the epoch (real runs) or a preformatted label such as "14:15" (`demo()`). */
export type When = number | string;

export type PhaseState = 'done' | 'current' | 'next';

export interface Phase {
  readonly id: string;
  readonly label: string;
  readonly state: PhaseState;
}

export interface Project {
  readonly name: string;
  /** "hostforge · a full web hosting company site · run 3" */
  readonly subtitle: string;
  /** "hostforge · run 3" */
  readonly chip: string;
  readonly run: number;
  readonly paused: boolean;
  readonly started_at: number;
  /** When the run was done; absent while it runs and from older controllers. */
  readonly done_at?: number;
  /** Main's commit when the run was done; absent until then. */
  readonly done_commit?: string;
  /** Why it is done; absent until then. */
  readonly done_summary?: string;
}

export interface Slots {
  readonly in_use: number;
  readonly total: number;
  readonly bulk_in_use: number;
  readonly bulk_total: number;
  readonly control_in_use: number;
  readonly control_total: number;
  /** How many providers are configured. */
  readonly providers: number;
}

export interface Agents {
  /** Every agent in the run's clusters, idle and stopped included. */
  readonly total: number;
  readonly thinking: number;
  readonly tools: number;
  readonly queued: number;
  readonly paused: number;
}

export interface Tests {
  readonly passing: number;
  readonly defined: number;
  /** Change over the last hour; negative when tests regressed. */
  readonly last_hour: number;
}

export interface Gate {
  /** Open gate entries: queued and checking. */
  readonly waiting: number;
  /** Entries merged today (UTC). */
  readonly merged: number;
  /** Entries sent back today (UTC). */
  readonly sent_back: number;
}

export interface Throughput {
  readonly turns_per_min: number;
  readonly tokens_per_min: number;
  /** `null` until prompt-cache hits are measured. */
  readonly cache_hit_pct: number | null;
}

export interface Workers {
  readonly online: number;
  readonly enrolled: number;
  readonly draining: number;
  readonly slots_free: number;
}

/** What limits the machine right now; `null` when nothing does. */
export interface Limit {
  readonly title: string;
  readonly detail: string;
  /** A panel path such as "/providers". */
  readonly link: string;
}

export interface Cluster {
  readonly id: string;
  readonly name: string;
  /** Index into the five masters: plan, research, build, audit, dispatch. */
  readonly master: number;
  readonly master_label: string;
  /** Agents in the cluster: `t + w + q + p` plus idle and stopped agents. */
  readonly n: number;
  /** Thinking. */
  readonly t: number;
  /** On a tool. */
  readonly w: number;
  /** Queued. */
  readonly q: number;
  /** Paused. */
  readonly p: number;
  /** Network profile. */
  readonly profile: string;
  /** "w-01, w-02" or "none online". */
  readonly workers: string;
  readonly playbook: string;
  readonly tasks: readonly string[];
}

export type Level = 'bad' | 'warn' | 'info' | 'note';

export interface Link {
  readonly label: string;
  /** A panel path such as "/agents". */
  readonly href: string;
}

export interface Attention {
  readonly level: Level;
  readonly title: string;
  readonly detail: string;
  /** Absent in `demo()`. */
  readonly at?: When;
  readonly links: readonly Link[];
  /** How many identical items this one stands for, when more than one. */
  readonly count?: number;
}

export interface Band {
  readonly label: string;
  /** Hours since the run started. */
  readonly from: number;
  readonly to: number;
}

/** `[hours since the run started, tests passing]`. */
export type ChartPoint = readonly [hours: number, passing: number];

export interface Chart {
  readonly defined: number;
  /** Length of the run in hours, at least 1. */
  readonly hours: number;
  readonly points: readonly ChartPoint[];
  readonly bands: readonly Band[];
}

export interface Review {
  readonly at: When;
  readonly text: string;
}

export interface ControllerInfo {
  readonly healthy: boolean;
  readonly cores: number;
  /** Total memory in GB, or null where the controller cannot tell. */
  readonly mem_gb: number | null;
  readonly db: string;
  readonly version: string;
  /** "owner · token" */
  readonly signed_in: string;
}

/** One of the controller's events: `Overview.recent`. */
export interface RecentEvent {
  /** Grows with every event: the panel pops each new one once. */
  readonly id: number;
  readonly at: number;
  readonly level: Level;
  /** What area it concerns: "gate", "watch", "worker", "plan", … */
  readonly kind: string;
  /** What it is about: a task, an agent or a worker id. */
  readonly subject: string;
  /** "T-074 merged" */
  readonly title: string;
  readonly detail: string;
  /** The panel page to open for it: "tasks", "agents", "/fleet", or "". */
  readonly link: string;
}

/** The owner's brief is being read, or nobody could make a list of outcomes from it. */
export interface BriefLook {
  /** "reading", "again" (the owner said something new) or "stuck". */
  readonly state: string;
  readonly since: number;
  /** The task whose agent reads it. */
  readonly task: string | null;
}

/** Many agents find things out and plan at once before the project is built. */
export interface Planning {
  /** "documents" while they write, then "plan" while one makes one plan of it. */
  readonly state: string;
  /** "planning: 14 of 20 documents". */
  readonly line: string;
  readonly done: number;
  readonly total: number;
  readonly since: number;
  /** The task that makes the plan. */
  readonly task: string | null;
  /** Whether tests and building wait for it. */
  readonly holds: boolean;
}

/** How many of the run's agents work, and why the others do not. */
export interface Seats {
  readonly total: number;
  readonly working: number;
  readonly free: number;
  /** "2 goals are being built, nothing else is left to do"; empty when nobody is free. */
  readonly why: string;
  /** They have been free for too long though there is something to do. */
  readonly fault: boolean;
}

export interface Overview {
  readonly demo: boolean;
  readonly project: Project;
  readonly phases: readonly Phase[];
  readonly elapsed_ms: number;
  readonly slots: Slots;
  readonly agents: Agents;
  /** Absent when the run is done, and from older controllers. */
  readonly seats?: Seats;
  readonly tests: Tests;
  readonly gate: Gate;
  readonly throughput: Throughput;
  readonly workers: Workers;
  readonly limit: Limit | null;
  readonly clusters: readonly Cluster[];
  /** The cluster the mockup shows selected; only `demo()` sends it. */
  readonly selected?: string;
  /** The owner's items no card speaks for. */
  readonly attention: readonly Attention[];
  /** Absent from older controllers. */
  readonly desk?: Desk;
  readonly chart: Chart;
  readonly reviews: readonly Review[];
  readonly controller: ControllerInfo;
  /** Every agent of the clusters, for the live mesh. Absent from older controllers and from the
   * sample run: the mesh then draws the clusters' counts, or simulates the sample run. */
  readonly mesh?: Mesh;
  /** The latest events of any level, newest first; absent when there are none, and from older
   * controllers. */
  readonly recent?: readonly RecentEvent[];
  /** What works for a customer. Absent when the project has no outcomes, and from older controllers. */
  readonly outcomes?: Outcomes;
  /** What is being made of the owner's brief. Absent when the outcomes follow it, without a brief,
   * and from older controllers. */
  readonly brief?: BriefLook;
  /** How far the planning before the building is. Absent once its plan is there, for a project without
   * one, and from older controllers. */
  readonly planning?: Planning;
  /** The project's pages as an agent saw them last, the newest first, each once. Absent when none
   * was looked at, and from older controllers. */
  readonly shots?: readonly Shot[];
  /** What main has of the project's own numbers and findings: another value is another content, and
   * they are asked for again. Absent without either, and from older controllers. */
  readonly results?: { readonly progress?: string; readonly findings?: string };
  /** The project's services with a hidden key and how they are used. Absent when it has none, and
   * from older controllers. */
  readonly services?: readonly ServiceUse[];
}

/** A service whose key no agent sees, and how often it was asked since it was set up. */
export interface ServiceUse {
  readonly name: string;
  /** The variable that holds its address in the project's calls. */
  readonly env: string;
  readonly allowed: number;
  readonly refused: number;
  /** Allowed, but no answer came. */
  readonly failed: number;
  readonly last_at: number | null;
  /** Left out when it was someone of another project. */
  readonly last_by: string | null;
  /** Passed on since midnight UTC, and how many may be; null without such a limit. */
  readonly today: number;
  readonly per_day: number | null;
  readonly places: number;
  readonly places_taken: number;
}

/** A page of the project and how it looked last. */
export interface Shot {
  /** Its path, without the language: "/pricing". */
  readonly page: string;
  readonly at: number;
  readonly agent: string;
  readonly task?: string;
  /** The widest first. */
  readonly pictures: readonly TranscriptPicture[];
}

/** Any error body: `{"error": "…"}`. The overview is one when the snapshot failed. */
export interface ErrorBody {
  readonly error: string;
}

export type OverviewResponse = Overview | ErrorBody;
