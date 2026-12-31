// The Providers and limits page.

import type { ProvidersPage } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

const MODEL_REF = { nullable: { object: { provider: str, model: str } } } as const;

const LIMITER = {
  nullable: {
    object: {
      provider: str,
      in_use: num,
      in_use_control: num,
      max_concurrency: num,
      reserve_for_control: num,
      queued_control: num,
      queued_bulk: num,
      rps: num,
      max_rps: num,
      tpm_available: num,
      max_tpm: num,
      paused_ms: num,
      requests: num,
      rate_limited: num,
      tokens_used: num,
      bound: { nullable: { oneOf: ['concurrency', 'request_rate', 'tokens', 'paused'] } },
      last_cut: { nullable: { object: { from_rps: num, to_rps: num, secs_ago: num } } },
    },
  },
} as const;

const KEY_VIEW = {
  object: {
    id: str,
    api_key_env: { nullable: str },
    host: str,
    rate_scope: { oneOf: ['key', 'account'] },
    billing_account: str,
    streams: num,
    weight: num,
    enabled: bool,
    ready: bool,
    quarantined: bool,
    in_use: num,
    limiter: LIMITER,
    sends_reasoning: bool,
  },
} as const;

export const PROVIDERS_PAGE_SCHEMA = {
  object: {
    accounts: {
      array: {
        object: {
          id: str,
          providers: { array: str },
          burst: num,
          limiter: LIMITER,
          pool: {
            nullable: {
              object: {
                in_use: num,
                total: num,
                waiting: { object: { control: num, path: num, normal: num, improve: num } },
                longest_wait_ms: num,
              },
            },
          },
          history: { array: { object: { at: num, rps: num, used_rps: num, rate_limited: num } } },
        },
      },
    },
    providers: {
      array: {
        object: {
          id: str,
          account: str,
          host: str,
          api_key_env: { nullable: str },
          ready: bool,
          lane: { oneOf: ['control', 'bulk'] },
          model: str,
          fast_model: { nullable: str },
          context_window: num,
          max_tokens: num,
          breaker: { nullable: { object: { provider: str, open: bool, turns: num, bad: num } } },
          send_reasoning: bool,
          sends_reasoning: bool,
          keys: { optional: { array: KEY_VIEW } },
        },
      },
    },
    roles: {
      array: {
        object: {
          role: { oneOf: ['overseer', 'desk', 'master', 'watchdog', 'worker'] },
          main: MODEL_REF,
          fallback: MODEL_REF,
          rescue: MODEL_REF,
          state: { oneOf: ['ok', 'moved', 'over_budget', 'not_configured'] },
        },
      },
    },
    spend: {
      array: {
        object: {
          provider: str,
          day: str,
          dollars: num,
          target: num,
          cap: num,
          balance: { nullable: num },
          balance_checked_at: { nullable: num },
          state: { oneOf: ['normal', 'warn', 'capped'] },
        },
      },
    },
    bad_turns: {
      object: { today: num, kinds: { array: { object: { label: str, n: num } } }, fixed: num, parked: num },
    },
    ladder: { object: { max_retries: num, filter_streak: num } },
    breaker: { object: { window_secs: num, threshold: num, min_turns: num, probe_every_secs: num } },
    oversight: {
      object: {
        rules: { object: { stall_mins: num, repeats: num } },
        lenses: { array: str },
        votes_to_pause: num,
        review_every_mins: num,
        today: { object: { flags: num, pauses: num } },
      },
    },
  },
} as const satisfies Schema;

export const parseProvidersPage = (v: unknown): ProvidersPage => parse(v, PROVIDERS_PAGE_SCHEMA);
