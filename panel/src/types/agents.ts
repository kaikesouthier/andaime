// The Agents page: the list, and one agent in detail.

// As the controller sends them (`GET /api/agents`, `/api/tasks` and their details, and the live
// `agents`, `agent`, `tasks` and `task` messages). Times are milliseconds since the epoch.

export type AgentState = 'thinking' | 'tool' | 'queued' | 'paused' | 'idle' | 'stopped';

export interface AgentRow {
  /** "builder-17", "overseer", "master-plan" */
  readonly id: string;
  /** "Builder", "Overseer", "Plan master" */
  readonly role: string;
  /** Display name, "Storefront"; "Center" for the center. */
  readonly cluster: string;
  /** "store"; "center" */
  readonly cluster_id: string;
  readonly state: AgentState;
  /** "cargo test -p panel-api (2m 10s)"; empty when idle. */
  readonly doing: string;
  /** "w-02"; "control" for agents that run only in the controller. */
  readonly worker: string | null;
  /** Network profile name, "direct". */
  readonly network: string;
  readonly turns: number;
  /** "T-188" */
  readonly task: string | null;
}

export interface AgentCounts {
  readonly all: number;
  readonly thinking: number;
  readonly tool: number;
  readonly queued: number;
  readonly paused: number;
  readonly idle: number;
}

export interface AgentsPage {
  readonly counts: AgentCounts;
  /** API streams, all pools. */
  readonly streams: { readonly in_use: number; readonly total: number };
  /** Workers online. */
  readonly workers: number;
  /** Sorted by state, then cluster. */
  readonly agents: readonly AgentRow[];
}

export type Confidence = 'high' | 'medium' | 'low';

/** The structured report that ends a turn. */
export interface StatusBlock {
  /** Goal. */
  readonly summary: string;
  readonly done: string;
  readonly next: string;
  readonly blockers: string;
  readonly confidence: Confidence | null;
  /** "11 passed, 1 failed", or empty. */
  readonly tests: string;
}

/** One layer of an agent's base context. */
export interface Layer {
  /** "Machine charter", "Role card: Builder", "Playbook build-web", "Task packet T-188", "Live turns" */
  readonly name: string;
  /** "same for all agents · cached", "compacted when long" */
  readonly note: string;
  readonly tokens: number;
}

export interface LastCall {
  /** "shell" */
  readonly tool: string;
  /** "pnpm playwright test e2e/checkout.spec.ts", or "read src/a.py" */
  readonly command: string;
  /** The last lines of output, at most 12. */
  readonly output: string;
  readonly exit_code: number | null;
  readonly is_error: boolean;
  /** Still running: the block says so. */
  readonly running: boolean;
  /** "w-02" */
  readonly worker: string;
  readonly at: number;
}

export interface BadTurnKind {
  /** "blocked by the content filter", "dropped stream", "asked instead of acting" */
  readonly label: string;
  readonly n: number;
}

export interface BadTurns {
  readonly today: number;
  readonly kinds: readonly BadTurnKind[];
  /** Fixed by a retry, the fallback, a compaction or the rescue model. */
  readonly fixed: number;
  readonly parked: number;
}

export interface AgentDetail extends AgentRow {
  /** "qwen-3.8-max" */
  readonly model: string;
  /** Empty unless paused: the flag banner's text. */
  readonly paused_reason: string;
  readonly status: StatusBlock | null;
  /** Always five, in order. */
  readonly layers: readonly Layer[];
  /** Tokens: a layer's bar is `tokens / context_window` wide. */
  readonly context_window: number;
  readonly last_call: LastCall | null;
  /** What the network section says after the profile's name. */
  readonly network_detail: string;
  readonly bad_turns: BadTurns;
}
