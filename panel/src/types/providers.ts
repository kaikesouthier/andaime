// The Providers and limits page.

import type { BadTurns } from './agents.ts';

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
  /** The endpoint's host only; empty when unset or supplied by the provider's keys. */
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
  /** `send_reasoning = true` in andaime.toml. */
  readonly send_reasoning: boolean;
  /** Effective: reasoning goes back when configured, or to DeepSeek's own API (any enabled key for a pool). */
  readonly sends_reasoning: boolean;
  /** Explicit key slots (`[[providers.<id>.keys]]`); absent when the provider has none. */
  readonly keys?: readonly KeyView[];
}

/** One explicit key slot: its variable name, endpoint host and health, never a secret. */
export interface KeyView {
  readonly id: string;
  /** The variable's name, never its value. */
  readonly api_key_env: string | null;
  /** The key's endpoint host (its override or the provider's); empty when unset. */
  readonly host: string;
  readonly rate_scope: 'key' | 'account';
  readonly billing_account: string;
  readonly streams: number;
  readonly weight: number;
  readonly enabled: boolean;
  /** The key's client was built (enabled, endpoint and variable set). */
  readonly ready: boolean;
  readonly quarantined: boolean;
  /** Requests currently assigned to this key. */
  readonly in_use: number;
  /** The key's limiter now, when it has one. */
  readonly limiter: LimiterSnapshot | null;
  /** Effective: reasoning goes back when the provider sends it or this key's host is DeepSeek's own API. */
  readonly sends_reasoning: boolean;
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
