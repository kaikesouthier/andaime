// The Agents page: the list, and one agent in detail.

import type { AgentDetail, AgentsPage } from '../types.ts';
import { bool, num, parse, str, withFields } from './check.ts';
import type { Schema } from './check.ts';

export const AGENT_STATE = { oneOf: ['thinking', 'tool', 'queued', 'paused', 'idle', 'stopped'] } as const;

const AGENT_ROW = {
  id: str,
  role: str,
  cluster: str,
  cluster_id: str,
  state: AGENT_STATE,
  doing: str,
  worker: { nullable: str },
  network: str,
  turns: num,
  task: { nullable: str },
} as const;

export const AGENTS_PAGE_SCHEMA = {
  object: {
    counts: { object: { all: num, thinking: num, tool: num, queued: num, paused: num, idle: num } },
    streams: { object: { in_use: num, total: num } },
    workers: num,
    agents: { array: { object: AGENT_ROW } },
  },
} as const satisfies Schema;

export const STATUS_BLOCK = {
  nullable: {
    object: {
      summary: str,
      done: str,
      next: str,
      blockers: str,
      confidence: { nullable: { oneOf: ['high', 'medium', 'low'] } },
      tests: str,
    },
  },
} as const;

export const AGENT_DETAIL_SCHEMA = {
  object: /* @__PURE__ */ withFields(AGENT_ROW, {
    model: str,
    paused_reason: str,
    status: STATUS_BLOCK,
    layers: { array: { object: { name: str, note: str, tokens: num } } },
    context_window: num,
    last_call: {
      nullable: {
        object: {
          tool: str,
          command: str,
          output: str,
          exit_code: { nullable: num },
          is_error: bool,
          running: bool,
          worker: str,
          at: num,
        },
      },
    },
    network_detail: str,
    bad_turns: {
      object: { today: num, kinds: { array: { object: { label: str, n: num } } }, fixed: num, parked: num },
    },
  }),
} as const satisfies Schema;

export const parseAgentsPage = (v: unknown): AgentsPage => parse(v, AGENTS_PAGE_SCHEMA);
export const parseAgentDetail = (v: unknown): AgentDetail => parse(v, AGENT_DETAIL_SCHEMA);
