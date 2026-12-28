// The controller's JSON, as built by `crates/andaime-controller/src/overview.rs` (`snapshot()` for a
// real run, `demo()` for the mockup's sample run) and sent by `panel.rs`.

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

/** What only the owner decides: anything else the machine resolves by itself. */
export type Matter = 'spend' | 'scope' | 'approval' | 'security' | 'infrastructure';

/** One answer of a decision card. */
export interface DeskOption {
  /** What `POST /api/decisions/{id}` names. */
  readonly key: string;
  readonly label: string;
  /** One line: what follows. */
  readonly consequence: string;
  readonly recommended: boolean;
  /** What a click does, in a few words. */
  readonly does: string;
  /** The answer comes with the owner's own words. */
  readonly words?: boolean;
}

/** A card of the owner's desk: a question (`decision`) or something to know (`status`). */
export interface DeskCard {
  readonly id: number;
  readonly kind: 'decision' | 'status';
  readonly matter: Matter;
  /** The question, or the status's headline. */
  readonly title: string;
  readonly line?: string;
  /** A decision's answers; a status has none. */
  readonly options?: readonly DeskOption[];
  /** Folded under the card. */
  readonly details?: string;
  /** What waits on the answer; the rest goes on. */
  readonly waiting?: string;
  /** `overseer`: its own question. */
  readonly from: 'overseer' | 'desk';
  readonly at: When;
  /** The owner's items the card speaks for, folded under it. */
  readonly covered?: readonly Attention[];
  /** The pages it asks about, as they are on main. */
  readonly shots?: readonly Shot[];
}

/** The owner's desk: decisions first, then statuses, then what the machine handles itself. */
export interface Desk {
  readonly decisions: readonly DeskCard[];
  readonly statuses: readonly DeskCard[];
  /** Open items the machine resolves by itself; never cards. */
  readonly machine: number;
  /** The newest of them, for the fold. */
  readonly machine_items: readonly Attention[];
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

/** One thing that must be true for an outcome, seen from outside. */
export interface OutcomeStep {
  /** "Signing up lands on the dashboard" */
  readonly says: string;
  /** How the last run found it; null when the run did not get there. */
  readonly ok: boolean | null;
}

/** The one piece of work that shall turn an outcome's next step green. */
export interface OutcomeSlice {
  /** "T-171": a task of the Tasks page. */
  readonly id: string;
  readonly title: string;
  /** A `TaskState`; a newer controller may send one this panel does not know. */
  readonly state: string;
  readonly agent: string | null;
}

/** What a customer can do with the finished product, and how the last run of its proof went. */
export interface Outcome {
  /** "A1" */
  readonly id: string;
  /** One sentence in a customer's words. */
  readonly says: string;
  /** works, broke (it worked before), to_do, stuck, waits (for the owner) or untested (no run yet);
   * a newer controller may send one this panel does not know. */
  readonly state: string;
  /** Why it is stuck or waits, in a sentence; else empty. */
  readonly why: string;
  /** It waits for something the owner can say now (`Api.answerOutcome`). */
  readonly asks?: boolean;
  /** It is there and only waits for the owner's look: a card of the desk asks for it. */
  readonly look?: boolean;
  readonly steps: readonly OutcomeStep[];
  /** The last run: green, not_started (the product), could_not_act (the test could not go on), wrong, or
   * broken (the test itself); null before the first, and as open as `state`. */
  readonly result: string | null;
  /** About the first step that is not ok; may be empty. */
  readonly detail: string;
  /** The last lines the product printed; may be long or empty. */
  readonly log: string;
  /** When it was last tried. */
  readonly at: number | null;
  /** The short commit it was tried on, or empty. */
  readonly commit: string;
  /** False once main has moved since. */
  readonly current: boolean;
  /** The outside services a stand-in plays: "Proxmox". */
  readonly stand_ins: readonly string[];
  readonly slice: OutcomeSlice | null;
  /** Pieces of work so far without a new step working. */
  readonly tries: number;
  /** The task that writes its test, or mends it. */
  readonly writing?: OutcomeSlice | null;
  /** The wrong products its test was tried on, all of which it noticed; 0 when nobody did that. */
  readonly faults?: number;
}

/** The project's outcomes: what a customer can do, each proven on the finished product. */
export interface Outcomes {
  /** How many are proven on main now. */
  readonly works: number;
  readonly total: number;
  /** How many are there and only wait for the owner's look. Absent from older controllers. */
  readonly looks?: number;
  /** Everything left is stuck or waits for the owner: nothing is being worked on. */
  readonly resting: boolean;
  /** The one that is being tried right now. */
  readonly running: { readonly id: string; readonly since: number } | null;
  readonly list: readonly Outcome[];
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


// ---- The Agents page, and the Tasks and merge gate page -----------------------------------------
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

export type TaskState = 'waiting' | 'ready' | 'running' | 'gate' | 'sent_back' | 'paused' | 'merged';
export type TaskPriority = 'control' | 'path' | 'normal' | 'improve';

export interface TaskRow {
  /** "T-188" */
  readonly id: string;
  /** "Checkout page" */
  readonly title: string;
  /** "Storefront" */
  readonly cluster: string;
  /** "Store": at most 6 characters, for graph nodes. */
  readonly cluster_short: string;
  readonly kind: 'build' | 'research';
  readonly state: TaskState;
  readonly priority: TaskPriority;
  /** "builder-17" */
  readonly owner: string | null;
  /** Ids it depends on. */
  readonly deps: readonly string[];
  /** Tasks waiting on it, directly or not. */
  readonly unblocks: number;
}

export interface QueueEntry {
  readonly agent: string;
  /** "T-224 proration" */
  readonly what: string;
  /** After aging. */
  readonly priority: TaskPriority;
  readonly unblocks: number;
  readonly waited_ms: number;
}

export interface QueuePool {
  /** Provider account, "driftwood". */
  readonly pool: string;
  readonly in_use: number;
  readonly total: number;
  /** In serving order. */
  readonly waiting: readonly QueueEntry[];
}

export type CheckState = 'pass' | 'fail' | 'running' | 'waiting' | 'skipped' | 'queued';
export type GateResult = 'merged' | 'checking' | 'sent_back' | 'queued';

export interface GateRow {
  readonly task: string;
  readonly title: string;
  /** One per column. */
  readonly checks: readonly CheckState[];
  readonly result: GateResult;
  /** When it was merged, sent back or started. */
  readonly at: number | null;
  /** Place in line when queued (2 is "2nd in line"). */
  readonly position: number | null;
  /** Why it was sent back. */
  readonly reason: string;
}

export interface TaskCounts {
  readonly total: number;
  readonly merged: number;
  readonly running: number;
  readonly ready: number;
  readonly gate: number;
  readonly waiting: number;
  readonly held: number;
}

export interface RequestRate {
  /** "driftwood" */
  readonly provider: string;
  readonly rps: number;
  readonly max_rps: number;
}

export interface GateTable {
  /** The configured checks, then "Audit lens". */
  readonly columns: readonly string[];
  /** Newest first, at most 20. */
  readonly rows: readonly GateRow[];
  readonly merged_today: number;
  readonly sent_back_today: number;
}

export interface TasksPage {
  readonly counts: TaskCounts;
  readonly tasks: readonly TaskRow[];
  readonly queue: readonly QueuePool[];
  /** What limits the queue: "request rate on driftwood (1.6 of 2 req/s)". */
  readonly rate: RequestRate | null;
  readonly gate: GateTable;
}

export interface HistoryItem {
  readonly at: number;
  readonly text: string;
}

export interface TaskDetail extends TaskRow {
  readonly description: string;
  readonly contract: string;
  readonly done_test: string;
  /** The file lease. */
  readonly files: readonly string[];
  /** How `files` is enforced: legacy `serial`, or opt-in `optimistic`. */
  readonly lease_mode: 'serial' | 'optimistic';
  /** Advisory read intent. */
  readonly reads: readonly string[];
  /** Scopes (path globs or `resource:<name>`) that always serialize. */
  readonly exclusive: readonly string[];
  /** Files the committed branch actually changed. */
  readonly actual_files: readonly string[];
  /** Bumped on every lease change for compare-and-set. */
  readonly lease_rev: number;
  /** Commit the task branch was based on, when claimed. */
  readonly base_sha: string;
  /** "task/T-188 on w-02", or empty. */
  readonly worktree: string;
  /** The task that delegated this helper, or empty. */
  readonly parent: string;
  /** Child helper tasks that have not been replaced, in sequence order. */
  readonly helpers: readonly { readonly id: string; readonly title: string; readonly state: TaskState }[];
  readonly history: readonly HistoryItem[];
  readonly result: StatusBlock | null;
  readonly tests: { readonly passed: number; readonly failed: number } | null;
}

/** The page the panel shows, and the agent or task it shows in detail. */
export type WatchPage =
  | 'overview'
  | 'agents'
  | 'tasks'
  | 'fleet'
  | 'providers'
  | 'network'
  | 'improve'
  | 'settings'
  | 'all';

export interface Watch {
  readonly page: WatchPage;
  readonly detail: string | null;
  /** The selected project; omitted in demo mode and legacy single-project frames. */
  readonly project?: string;
}

/** A subscription the panel asks the live socket for: one agent's transcript or one worker's window. */
export type Subscribe =
  | {
      readonly type: 'subscribe';
      readonly id: string;
      readonly what: 'agent';
      readonly agent: string;
      readonly project?: string;
    }
  | {
      readonly type: 'subscribe';
      readonly id: string;
      readonly what: 'worker';
      readonly worker: string;
      readonly project?: string;
    };

/** Cancels a subscription previously sent with `sub.id`. */
export interface Unsubscribe {
  readonly type: 'unsubscribe';
  readonly id: string;
}

/** One read RPC over the live socket. */
export interface LiveRequest {
  readonly type: 'request';
  readonly id: string;
  readonly op: string;
  readonly args: Readonly<Record<string, unknown>>;
  readonly project?: string;
}

/** IDs of the projects the signed-in user can see, as `/api/projects` lists them. */
export type ProjectStatus = 'running' | 'paused' | 'created' | 'done' | 'archived' | 'error';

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

export type GlobalRole = 'admin' | 'auditor' | 'member';
export type ProjectRole = 'owner' | 'operator' | 'developer' | 'viewer' | 'auditor';

export interface UserRow {
  readonly id: string;
  readonly username: string;
  readonly display_name: string;
  readonly email: string | null;
  readonly global_role: GlobalRole;
  readonly status: 'active' | 'disabled';
  readonly is_system: boolean;
  readonly created_at: number;
  readonly updated_at: number;
  readonly last_login_at: number | null;
}

export interface Membership {
  readonly project: string;
  readonly role: ProjectRole;
}

/** `GET /api/auth/me`, and the live `me` push. */
export interface Me {
  readonly user: UserRow | null;
  readonly global_role: GlobalRole;
  readonly memberships: readonly Membership[];
  readonly auth_level: string;
  readonly via: string;
}

/** One `GET /api/projects/{project}/members` row. */
export interface Member {
  readonly project: string;
  readonly user_id: string;
  readonly username: string | null;
  readonly display_name: string | null;
  readonly email?: string | null;
  readonly role: ProjectRole;
  readonly invited_by: string;
  readonly created_at: number;
  readonly updated_at: number;
  readonly last_login_at?: number | null;
}

export interface ProjectMembersResponse {
  readonly project: string;
  readonly members: readonly Member[];
}

/** One pending or decided invitation (`GET /api/users/invitations`, project invitations). */
export interface Invitation {
  readonly id: string;
  readonly project_id: string | null;
  readonly global_role: GlobalRole | null;
  readonly project_role: ProjectRole | null;
  readonly email: string | null;
  readonly target_username: string | null;
  readonly invited_by: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly accepted_at: number | null;
  readonly accepted_by: string | null;
  readonly revoked_at: number | null;
}

export interface CreatedInvitation {
  readonly invitation: Invitation;
  readonly token: string;
}

/** One audit/activity row (`GET /api/audit`, `GET /api/projects/{project}/audit`). */
export interface AuditRow {
  readonly id: number;
  readonly at: number;
  readonly actor_user_id: string | null;
  readonly actor_kind: 'user' | 'system' | 'anonymous';
  readonly actor_name: string;
  readonly actor_role: string;
  readonly actor_via: string;
  readonly project_id: string | null;
  readonly action: string;
  readonly target: string;
  readonly outcome: 'ok' | 'denied' | 'failed';
  readonly detail: string;
  readonly request_id: string;
  readonly peer_ip: string;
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

/** Messages on `/api/live`. */
export type LiveMessage =
  | { readonly type: 'overview'; readonly project?: string; readonly data: OverviewResponse }
  | { readonly type: 'agents'; readonly project?: string; readonly data: AgentsPage }
  | { readonly type: 'agent'; readonly project?: string; readonly data: AgentDetail }
  | { readonly type: 'tasks'; readonly project?: string; readonly data: TasksPage }
  | { readonly type: 'task'; readonly project?: string; readonly data: TaskDetail }
  | { readonly type: 'network'; readonly project?: string; readonly data: NetworkPage }
  | { readonly type: 'improve'; readonly project?: string; readonly data: ImprovePage }
  | { readonly type: 'settings'; readonly project?: string; readonly data: SettingsPage }
  | { readonly type: 'fleet'; readonly project?: string; readonly data: FleetData }
  | { readonly type: 'providers'; readonly project?: string; readonly data: ProvidersPage }
  | { readonly type: 'projects'; readonly data: readonly ProjectSummary[] }
  | { readonly type: 'all'; readonly data: AllPage }
  | { readonly type: 'all_changes'; readonly data: AllChanges }
  | { readonly type: 'me'; readonly data: Me }
  /** The socket cannot follow the project: it is gone, or not this user's. */
  | { readonly type: 'watch_error'; readonly project?: string; readonly status: number; readonly error: string }
  /** The controller could not build a page, or the agent or task (`detail`) open on it. */
  | {
      readonly type: 'page_error';
      readonly project?: string;
      /** A `WatchPage`, or a page this panel does not know yet. */
      readonly page: string;
      readonly detail: string | null;
      readonly error: string;
      readonly status: number;
    }
  | { readonly type: 'transcript'; readonly id: string; readonly project?: string; readonly data: Transcript }
  | { readonly type: 'worker_window'; readonly id: string; readonly project?: string; readonly data: WorkerWindow }
  | {
      readonly type: 'subscription_error';
      readonly id: string;
      readonly project?: string;
      readonly error: string;
      readonly status: number;
    }
  | { readonly type: 'response'; readonly id: string; readonly project?: string; readonly ok: true; readonly data: unknown }
  | {
      readonly type: 'response';
      readonly id: string;
      readonly project?: string;
      readonly ok: false;
      readonly error: string;
      readonly status: number;
    };

// ---- The Network, Playbooks and Settings pages --------------------------------------------------
// As the controller sends them (`GET /api/network`, `/api/improve`, `/api/settings`, the playbook
// texts, and the live `network`, `improve` and `settings` messages).

/** direct: any host, logged. allowlist: only its hosts. offline: loopback only. */
export type ProfileKind = 'direct' | 'allowlist' | 'offline';

export interface NetworkProfile {
  /** "builders-allowlist": a-z, 0-9 and "-", at most 32. */
  readonly name: string;
  readonly kind: ProfileKind;
  /** One line, or empty. */
  readonly description: string;
  /** Allowlist only, else empty: "registry.npmjs.org", "*.crates.io", "github.com:22". */
  readonly hosts: readonly string[];
  /** Ids of the clusters that use it. */
  readonly clusters: readonly string[];
  /** Agents of those clusters. */
  readonly agents: number;
  /** Requests refused in the last hour; `null` while profiles are not enforced. */
  readonly blocked_hour: number | null;
}

export interface NetworkCluster {
  /** "store" */
  readonly id: string;
  /** "Storefront" */
  readonly name: string;
  readonly agents: number;
  /** A profile's name. */
  readonly profile: string;
}

export interface BlockedRequest {
  /** Unique and stable. */
  readonly id: string;
  readonly at: number;
  /** "builder-17" */
  readonly agent: string;
  readonly profile: string;
  /** "api.stripe.com" */
  readonly host: string;
  readonly port: number;
}

export interface NetworkPage {
  /** Whether the egress proxy enforces the profiles: sandboxes are on. Otherwise they are only shown. */
  readonly enforced: boolean;
  /** Every profile, and every name a cluster uses. */
  readonly profiles: readonly NetworkProfile[];
  /** In andaime.toml's order. */
  readonly clusters: readonly NetworkCluster[];
  /** The last hour, newest first, at most 500. */
  readonly blocked: readonly BlockedRequest[];
  /** What no profile lets through: "private and LAN ranges", … */
  readonly always_blocked: readonly string[];
}

export interface PlaybookVersion {
  /** "3f2a9c1e": the first 8 hex digits of the text's FNV-1a hash. */
  readonly hash: string;
  /** When the controller first saw it. */
  readonly at: number;
  /** Its size, as the context bars count tokens. */
  readonly tokens: number;
  /** Where it came from: "from andaime.toml", "built in". */
  readonly note: string;
}

export interface PlaybookInfo {
  /** The file's stem, "build-web"; "default" for the built-in one. */
  readonly name: string;
  /** The hash agents get now. */
  readonly live: string;
  /** Names of the clusters that use it. */
  readonly clusters: readonly string[];
  /** Newest first, the live one among them, at most 50. */
  readonly versions: readonly PlaybookVersion[];
}

export interface ImprovePage {
  readonly playbooks: readonly PlaybookInfo[];
}

/** `GET /api/playbooks/{name}/{hash}`: never changes. */
export interface PlaybookText {
  readonly name: string;
  readonly hash: string;
  readonly text: string;
}

// The Skills page (`GET /api/skills` and `/api/skills/{name}`): counted at most every half minute,
// over the projects its viewer may see. It is asked for and never pushed.

/** How work with a skill, or with one version of it, went. */
export interface SkillWent {
  /** Tasks that had it. */
  readonly tasks: number;
  /** Of `tasks`, those whose agent opened it itself. */
  readonly opened: number;
  /** Of `tasks`, those that landed. */
  readonly landed: number;
  /** Of `landed`, those that the merge gate sent back at least once before. */
  readonly sent_back: number;
  readonly last_at: number | null;
}

/** Which tasks a skill comes with; `asked`: with none, agents open it. */
export type SkillComes = 'pages' | 'programs' | 'research' | 'files' | 'asked';

export interface SkillInfo {
  /** Its folder: "visual-design". */
  readonly name: string;
  readonly about: string;
  /** The project's own, from its repository; else one that comes with Andaime. */
  readonly own: boolean;
  readonly comes: SkillComes;
  /** With `files`: the patterns that the files of a task must fit. */
  readonly patterns: readonly string[];
  readonly version: string;
  /** The names of its parts, `references/<part>.md`. */
  readonly parts: readonly string[];
  readonly went: SkillWent;
}

export interface SkillsPage {
  /** When its numbers were counted. */
  readonly at: number;
  /** Of how many projects. */
  readonly projects: number;
  readonly skills: readonly SkillInfo[];
}

export interface SkillVersion {
  readonly version: string;
  readonly went: SkillWent;
}

/** A task that had the skill. */
export interface SkillWork {
  readonly project: string;
  readonly id: string;
  readonly title: string;
  readonly state: TaskState;
  readonly at: number;
  readonly opened: boolean;
  readonly sent_back: boolean;
}

export interface SkillDetail {
  readonly skill: SkillInfo;
  readonly text: string;
  readonly parts: readonly { readonly name: string; readonly text: string }[];
  /** The one agents get now first, then those with the latest work. */
  readonly versions: readonly SkillVersion[];
  readonly recent: readonly SkillWork[];
}

/** One check of the merge gate, as `[[project.checks]]`. */
export interface GateCheck {
  readonly name: string;
  readonly command: string;
  readonly timeout_secs: number;
}

export interface RunView {
  readonly project: string;
  readonly goal: string;
  /** `null`: none. */
  readonly done_test: string | null;
  readonly checks: readonly GateCheck[];
}

/** One paid provider's day (`Spend` in the controller). */
export interface BudgetDay {
  readonly provider: string;
  /** "YYYY-MM-DD", UTC. */
  readonly day: string;
  /** Spent today. */
  readonly dollars: number;
  readonly target: number;
  readonly cap: number;
  /** The account balance at the last check, if the provider reports one. */
  readonly balance: number | null;
  readonly state: 'normal' | 'warn' | 'capped';
}

export type RoleName = 'overseer' | 'desk' | 'master' | 'watchdog' | 'worker';

export interface RoleModel {
  readonly provider: string;
  readonly model: string;
}

export interface RoleModels {
  readonly role: RoleName;
  /** `null`: not configured. */
  readonly main: RoleModel | null;
  readonly fallback: RoleModel | null;
  readonly rescue: RoleModel | null;
}

/** The `web_search` backends as Settings shows them: hosts and variable names, never keys. */
export interface SearchView {
  /** The host of the owner's service that is asked first; empty when there is none. */
  readonly first_host: string;
  /** The variable that holds its key, when one is named. */
  readonly first_api_key_env: string | null;
  /** Whether that variable is set. */
  readonly first_api_key_set: boolean;
  /** The SearXNG server or gateway's host; empty when none is configured. */
  readonly searxng_host: string;
  /** The variable that holds the gateway's API key, when one is named. */
  readonly searxng_api_key_env: string | null;
  /** Whether that variable is set. */
  readonly searxng_api_key_set: boolean;
  /** Whether the Brave Search API key is set. */
  readonly brave_configured: boolean;
}

/** An enrollment token as `GET /api/tokens` lists it (`TokenRow` in the store). */
export interface EnrollTokenRow {
  readonly id: string;
  readonly label: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly max_uses: number;
  readonly uses: number;
  readonly revoked: boolean;
}

/** `POST /api/tokens`. */
export interface NewEnrollToken {
  readonly label: string;
  readonly uses: number;
  readonly ttl_hours: number;
}

/** What `POST /api/tokens` answers: the token, shown once, and its row. */
export interface CreatedEnrollToken {
  readonly token: string;
  readonly row: EnrollTokenRow;
}

export interface WebProxyInfo {
  readonly configured: boolean;
  readonly host: string | null;
  readonly port: number | null;
  readonly env: string | null;
  readonly session_ttl_secs: number;
}

export interface SettingsPage {
  readonly run: RunView;
  /** Every `[budget.<provider>]`; empty when none is set. */
  readonly budget: readonly BudgetDay[];
  /** Always the four, in `RoleName`'s order. */
  readonly roles: readonly RoleModels[];
  readonly search: SearchView;
  /** The web tools' proxy, without credentials. */
  readonly web_proxy: WebProxyInfo;
  /** As `GET /api/tokens`: newest first, all of them. */
  readonly tokens: readonly EnrollTokenRow[];
}

// ---- The Fleet page, and the Providers and limits page ------------------------------------------
// As the controller sends them: `GET /api/workers`, `GET /api/tokens`, `GET /api/providers`, and the
// live `fleet` and `providers` messages.

export type WorkerState = 'online' | 'offline' | 'draining' | 'drained';
/** How a worker is separated from the machine it runs on: a host, a virtual machine, a container. */
export type Isolation = 'host' | 'vm' | 'container';

export interface SandboxCaps {
  /** Docker answers and the sandbox image is present. */
  readonly ready: boolean;
  readonly image: string;
  /** Docker's version; empty when Docker did not answer. */
  readonly docker: string;
  /** Why sandboxes do not work; absent when they do. */
  readonly problem?: string;
}

/** What a worker reported about itself when it connected. */
export interface Capabilities {
  /** "linux" */
  readonly os: string;
  /** "x86_64" */
  readonly arch: string;
  readonly hostname: string;
  readonly cpus: number;
  readonly memory_mb: number;
  /** Free space where the worker keeps its workspace. */
  readonly disk_free_mb: number;
  readonly isolation: Isolation;
  readonly tools: readonly string[];
  /** Owner-given labels, such as "gpu". */
  readonly labels: readonly string[];
  /** Tool calls it runs at once. */
  readonly slots: number;
  /** Absent in the rows of workers older than sandboxes. */
  readonly sandbox?: SandboxCaps;
  /** Absent from workers older than updates over their connection. */
  readonly build?: BuildInfo;
}

/** Which build a worker runs. */
export interface BuildInfo {
  /** "0.1.0" */
  readonly version: string;
  readonly commit: string;
  /** Unix seconds of the build; 0 when it was built without a number. */
  readonly build: number;
  /** "x86_64-unknown-linux-gnu" */
  readonly target: string;
  /** Its machine can install a signed release the controller sends. */
  readonly updates: boolean;
}

/** A worker's last heartbeat; empty until its first one. */
export interface Load {
  /** Tool calls running now. */
  readonly running?: number;
  readonly load_avg_1m?: number;
  readonly memory_used_mb?: number;
}

export interface WorkerRow {
  /** "w-02" */
  readonly id: string;
  /** The name it enrolled with. */
  readonly name: string;
  readonly cert_fingerprint: string;
  readonly token_id: string;
  readonly enrolled_at: number;
  readonly last_seen_at: number | null;
  /** As the controller last saw it. */
  readonly state: WorkerState;
  /** Where it last connected from. */
  readonly address: string | null;
  readonly capabilities: Capabilities;
  readonly load: Load;
  readonly revoked: boolean;
  /** The owner's drain, kept across reconnects. */
  readonly draining: boolean;
}

/** A connected worker: its capabilities and load are the freshest. */
export interface LiveWorker {
  readonly id: string;
  readonly name: string;
  readonly address: string;
  readonly connected_secs: number;
  readonly last_heartbeat_secs: number;
  readonly draining: boolean;
  readonly capabilities: Capabilities;
  readonly load: Load;
}

export interface WorkersResponse {
  /** In enrollment order, revoked ones included. */
  readonly enrolled: readonly WorkerRow[];
  /** Sorted by id. */
  readonly live: readonly LiveWorker[];
}

export interface TokenRow {
  readonly id: string;
  /** Empty when none was given. */
  readonly label: string;
  readonly created_at: number;
  readonly expires_at: number;
  readonly max_uses: number;
  readonly uses: number;
  readonly revoked: boolean;
}

/** A signed release the controller holds for its workers. */
export interface ReleaseRow {
  readonly version: string;
  readonly commit: string;
  /** Unix seconds of the build. */
  readonly build: number;
  readonly target: string;
  readonly sha256: string;
  readonly size: number;
}

export type RolloutState = 'running' | 'stopping' | 'done' | 'stopped' | 'failed';
export type WorkerUpdateState = 'waiting' | 'updating' | 'done' | 'failed' | 'skipped';

/** One release on its way to some workers: to one first, then to several at a time. */
export interface Rollout {
  readonly id: string;
  readonly state: RolloutState;
  readonly version: string;
  readonly commit: string;
  readonly build: number;
  readonly sha256: string;
  readonly started_at: number;
  readonly ended_at: number | null;
  /** In the order of their ids; `text` says what happens now or how it ended. */
  readonly workers: readonly { readonly id: string; readonly state: WorkerUpdateState; readonly text: string }[];
}

/** `GET /api/updates`. */
export interface UpdatesResponse {
  /** The controller has the owner's public key; without it it stores no release. */
  readonly key: boolean;
  /** Newest first. */
  readonly releases: readonly ReleaseRow[];
  /** The latest one, under way or ended. */
  readonly rollout: Rollout | null;
}

/** What the Fleet page shows: the `fleet` live message, and `panel/demo/fleet.json`. */
export interface FleetData {
  readonly workers: WorkersResponse;
  readonly tokens: readonly TokenRow[];
  readonly updates: UpdatesResponse;
}

export type Lane = 'control' | 'bulk';
/** What the head of a limiter's queue waits for. */
export type Bound = 'concurrency' | 'request_rate' | 'tokens' | 'paused';
export type SpendState = 'normal' | 'warn' | 'capped';
export type ModelRole = 'overseer' | 'desk' | 'master' | 'watchdog' | 'worker';
/**
 * `moved`: masters past every control route's daily cap run on the worker model. `over_budget`:
 * no eligible route is left, so watchdogs use the rules in code and the overseer waits for the
 * next UTC day. A capped primary with another pool route stays `ok`.
 */
export type RoleState = 'ok' | 'moved' | 'over_budget' | 'not_configured';

export interface RateCut {
  readonly from_rps: number;
  readonly to_rps: number;
  readonly secs_ago: number;
}

/** A provider account's limiter now, as `andaime-provider` serializes it. */
export interface LimiterSnapshot {
  /** The account. */
  readonly provider: string;
  /** Streams open now. */
  readonly in_use: number;
  /** Of them, the control lane's. */
  readonly in_use_control: number;
  readonly max_concurrency: number;
  readonly reserve_for_control: number;
  /** Requests waiting for a start. */
  readonly queued_control: number;
  readonly queued_bulk: number;
  /** The start rate allowed now. */
  readonly rps: number;
  readonly max_rps: number;
  /** 0 without a token budget. */
  readonly tpm_available: number;
  /** 0: no token budget. */
  readonly max_tpm: number;
  /** Time left waiting out a 429. */
  readonly paused_ms: number;
  /** Starts since the controller started, retries included. */
  readonly requests: number;
  /** 429s since the controller started. */
  readonly rate_limited: number;
  readonly tokens_used: number;
  /** `null` when nothing waits. */
  readonly bound: Bound | null;
  readonly last_cut: RateCut | null;
}

/** Turns waiting for a stream, by the priority they are served at now. */
export interface WaitingCounts {
  readonly control: number;
  readonly path: number;
  readonly normal: number;
  readonly improve: number;
}

/** An account's scheduler pool: the API streams handed to agent turns. */
export interface PoolView {
  readonly in_use: number;
  readonly total: number;
  readonly waiting: WaitingCounts;
  /** 0 when none waits. */
  readonly longest_wait_ms: number;
}

/** One minute of an account's limiter. */
export interface RatePoint {
  /** The end of the minute. */
  readonly at: number;
  /** The start rate allowed then. */
  readonly rps: number;
  /** Starts in the minute, per second. */
  readonly used_rps: number;
  /** 429s in the minute. */
  readonly rate_limited: number;
}

export interface Account {
  /** "driftwood" */
  readonly id: string;
  /** The providers billing to it. */
  readonly providers: readonly string[];
  /** Starts that may go at once after a quiet spell; 0 means the rate rounded up. */
  readonly burst: number;
  /** `null` when none of its providers has an endpoint and a key. */
  readonly limiter: LimiterSnapshot | null;
  readonly pool: PoolView | null;
  /** Oldest first, at most 30. */
  readonly history: readonly RatePoint[];
}

export interface BreakerSnapshot {
  readonly provider: string;
  readonly open: boolean;
  /** Turns in the window. */
  readonly turns: number;
  /** Of them, bad for a reason that is the provider's. */
  readonly bad: number;
}

export interface ProviderView {
  /** "deepseek" */
  readonly id: string;
  readonly account: string;
  /** The endpoint's host only; empty when unset. */
  readonly host: string;
  /** The variable's name, never its value. */
  readonly api_key_env: string | null;
  /** Its endpoint and key are set. */
  readonly ready: boolean;
  readonly lane: Lane;
  readonly model: string;
  readonly fast_model: string | null;
  readonly context_window: number;
  readonly max_tokens: number;
  /** `null` when not ready. */
  readonly breaker: BreakerSnapshot | null;
}

export interface ModelRef {
  readonly provider: string;
  readonly model: string;
}

export interface RoleView {
  readonly role: ModelRole;
  /** `null`: the role has no models in andaime.toml. */
  readonly main: ModelRef | null;
  readonly fallback: ModelRef | null;
  readonly rescue: ModelRef | null;
  readonly state: RoleState;
}

/** A paid provider's day. */
export interface Spend {
  readonly provider: string;
  /** "YYYY-MM-DD", UTC. */
  readonly day: string;
  readonly dollars: number;
  /** Past it, the day warns. */
  readonly target: number;
  /** At it, the day is capped. */
  readonly cap: number;
  /** Dollars at the last check, if the provider reports a balance. */
  readonly balance: number | null;
  readonly balance_checked_at: number | null;
  readonly state: SpendState;
}

export interface Oversight {
  /** Tier 0, rules in code. */
  readonly rules: { readonly stall_mins: number; readonly repeats: number };
  /** Tier 1: one watchdog per lens, in parallel. */
  readonly lenses: readonly string[];
  readonly votes_to_pause: number;
  /** Tier 2: how often the overseer reviews the run. */
  readonly review_every_mins: number;
  /** Today's flags judged, and those that paused the agent (each escalates to the overseer). */
  readonly today: { readonly flags: number; readonly pauses: number };
}

export interface LadderSettings {
  /** Bad attempts in a row before compaction, rescue and parking. */
  readonly max_retries: number;
  /** Content-filter stops in a row that go straight to the rescue model. */
  readonly filter_streak: number;
}

export interface BreakerSettings {
  readonly window_secs: number;
  /** The share of bad turns that opens it, 0 to 1. */
  readonly threshold: number;
  readonly min_turns: number;
  readonly probe_every_secs: number;
}

export interface ProvidersPage {
  /** Sorted by id. */
  readonly accounts: readonly Account[];
  /** Sorted by id. */
  readonly providers: readonly ProviderView[];
  /** Overseer, master, watchdog, worker. */
  readonly roles: readonly RoleView[];
  /** One per budgeted provider. */
  readonly spend: readonly Spend[];
  /** Today, every agent of the run. */
  readonly bad_turns: BadTurns;
  readonly ladder: LadderSettings;
  readonly breaker: BreakerSettings;
  readonly oversight: Oversight;
}

// ---- The floating windows: an agent's transcript and a worker's agents --------------------------

export type EntryRole = 'system' | 'user' | 'assistant' | 'tool';

/** A tool call an assistant message made. */
export interface TranscriptCall {
  readonly id: string;
  readonly name: string;
  /** As the model wrote them (JSON, if it behaved), capped at about 16 KB. */
  readonly arguments: string;
}

/** A picture a tool returned: `GET /api/pictures/{file}` shows it, for as long as it is kept. */
export interface TranscriptPicture {
  readonly file: string;
  /** What it shows, such as "1. /pricing at 375 px, light". */
  readonly label: string;
}

/** One message of an agent's session, as `GET /api/agents/{id}/messages` reads it. */
export interface TranscriptEntry {
  /** -1 for the system prompt; the checkpoint has the seq the turns after it start at. */
  readonly seq: number;
  readonly at: number | null;
  readonly role: EntryRole;
  /** "System prompt", "Task packet", "Checkpoint", "Unreadable message", or empty. */
  readonly title: string;
  /** Shown folded at first. */
  readonly folded: boolean;
  readonly text: string;
  /** The model's reasoning, when the provider sent any. */
  readonly reasoning: string | null;
  readonly calls: readonly TranscriptCall[];
  /** The call a tool result answers, and its tool when known. */
  readonly call_id: string | null;
  readonly tool: string | null;
  /** What a tool result shows; absent from older controllers. */
  readonly pictures?: readonly TranscriptPicture[];
}

/** `GET /api/agents/{id}/messages?session=&after=`: the agent's latest session after `after`. */
export interface Transcript {
  readonly agent: string;
  readonly role: string;
  /** 0 before its first session. */
  readonly session: number;
  /** "task", "plan", "review"; empty before the first session. */
  readonly kind: string;
  readonly task: string | null;
  readonly state: AgentState;
  readonly doing: string;
  /** A model is answering it or one of its tools runs. */
  readonly mid_turn: boolean;
  /** How the session ended; empty while it is open. */
  readonly ended: string;
  readonly started_at: number | null;
  /** Newer entries than `after` left out by the cap of 500: the oldest of them. */
  readonly skipped: number;
  readonly entries: readonly TranscriptEntry[];
  /** The turn the model is answering now, as far as it streamed; absent from older controllers. */
  readonly live?: LiveTurn | null;
}

/** A turn in flight: what the model has streamed so far, at most 64 KB (the start cut first). */
export interface LiveTurn {
  /** When its request went out. */
  readonly started_at: number;
  readonly reasoning: string;
  readonly text: string;
  /** Tool calls as they form: arguments as written so far. */
  readonly calls: readonly TranscriptCall[];
  /** Bytes cut from its start. */
  readonly trimmed: number;
}

/** An agent placed on a worker. */
export interface WorkerAgent {
  readonly id: string;
  readonly role: string;
  readonly state: AgentState;
  readonly doing: string;
  readonly task: string | null;
  /** Empty without a task. */
  readonly task_title: string;
  /** When its current session began. */
  readonly since: number | null;
}

/** `GET /api/workers/{id}/agents`. */
export interface WorkerWindow {
  readonly id: string;
  readonly name: string;
  readonly state: 'online' | 'draining' | 'offline' | 'revoked';
  /** "linux x86_64", "8 CPUs", "16 GB", "4 slots", "vm", "sandboxes", its labels. */
  readonly facts: readonly string[];
  /** Tool calls running now. */
  readonly running: number;
  readonly slots: number;
  /** Busiest first. */
  readonly agents: readonly WorkerAgent[];
}

// ---- All work: every project at once ------------------------------------------------------------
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
