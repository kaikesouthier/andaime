// The Fleet page: the workers, their tokens and their updates.

import type { FleetData, TokenRow, UpdatesResponse, WorkersResponse } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Infer, Schema } from './check.ts';

const CAPABILITIES = {
  object: {
    os: str,
    arch: str,
    hostname: str,
    cpus: num,
    memory_mb: num,
    disk_free_mb: num,
    isolation: { oneOf: ['host', 'vm', 'container'] },
    tools: { array: str },
    labels: { array: str },
    slots: num,
    sandbox: { optional: { object: { ready: bool, image: str, docker: str, problem: { optional: str } } } },
    build: { optional: { object: { version: str, commit: str, build: num, target: str, updates: bool } } },
  },
} as const;

const LOAD = { object: { running: { optional: num }, load_avg_1m: { optional: num }, memory_used_mb: { optional: num } } } as const;

export const WORKERS_SCHEMA = {
  object: {
    enrolled: {
      array: {
        object: {
          id: str,
          name: str,
          cert_fingerprint: str,
          token_id: str,
          enrolled_at: num,
          last_seen_at: { nullable: num },
          state: { oneOf: ['online', 'offline', 'draining', 'drained'] },
          address: { nullable: str },
          capabilities: CAPABILITIES,
          load: LOAD,
          revoked: bool,
          draining: bool,
        },
      },
    },
    live: {
      array: {
        object: {
          id: str,
          name: str,
          address: str,
          connected_secs: num,
          last_heartbeat_secs: num,
          draining: bool,
          capabilities: CAPABILITIES,
          load: LOAD,
        },
      },
    },
  },
} as const satisfies Schema;

export const TOKENS_SCHEMA = {
  array: { object: { id: str, label: str, created_at: num, expires_at: num, max_uses: num, uses: num, revoked: bool } },
} as const satisfies Schema;

export const UPDATES_SCHEMA = {
  object: {
    key: bool,
    releases: { array: { object: { version: str, commit: str, build: num, target: str, sha256: str, size: num } } },
    rollout: {
      nullable: {
        object: {
          id: str,
          state: { oneOf: ['running', 'stopping', 'done', 'stopped', 'failed'] },
          version: str,
          commit: str,
          build: num,
          sha256: str,
          started_at: num,
          ended_at: { nullable: num },
          workers: { array: { object: { id: str, state: { oneOf: ['waiting', 'updating', 'done', 'failed', 'skipped'] }, text: str } } },
        },
      },
    },
  },
} as const satisfies Schema;

export const FLEET_SCHEMA = { object: { workers: WORKERS_SCHEMA, tokens: TOKENS_SCHEMA, updates: UPDATES_SCHEMA } } as const satisfies Schema;

export const parseWorkers = (v: unknown): WorkersResponse => parse(v, WORKERS_SCHEMA);
export const parseTokens = (v: unknown): readonly TokenRow[] => parse(v, TOKENS_SCHEMA);
/** `POST /api/workers/{id}/doctor`: of the worker's report, what the panel shows. */
export const WORKER_CHECK_SCHEMA = { object: { report: { object: { problems: { array: str } } } } } as const satisfies Schema;
export const parseWorkerCheck = (v: unknown): Infer<typeof WORKER_CHECK_SCHEMA> => parse(v, WORKER_CHECK_SCHEMA);
export const parseUpdates = (v: unknown): UpdatesResponse => parse(v, UPDATES_SCHEMA);
export const parseFleetData = (v: unknown): FleetData => parse(v, FLEET_SCHEMA);
