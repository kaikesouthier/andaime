// The floating windows: an agent's transcript and a worker's agents.

import type { Transcript, WorkerWindow } from '../types.ts';
import { AGENT_STATE } from './agents.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

export const TRANSCRIPT_SCHEMA = {
  object: {
    agent: str,
    role: str,
    session: num,
    kind: str,
    task: { nullable: str },
    state: AGENT_STATE,
    doing: str,
    mid_turn: bool,
    ended: str,
    started_at: { nullable: num },
    skipped: num,
    entries: {
      array: {
        object: {
          seq: num,
          at: { nullable: num },
          role: { oneOf: ['system', 'user', 'assistant', 'tool'] },
          title: str,
          folded: bool,
          text: str,
          reasoning: { nullable: str },
          calls: { array: { object: { id: str, name: str, arguments: str } } },
          call_id: { nullable: str },
          tool: { nullable: str },
          pictures: { optional: { array: { object: { file: str, label: str } } } },
        },
      },
    },
    live: {
      optional: {
        nullable: {
          object: {
            started_at: num,
            reasoning: str,
            text: str,
            calls: { array: { object: { id: str, name: str, arguments: str } } },
            trimmed: num,
          },
        },
      },
    },
  },
} as const satisfies Schema;

export const WORKER_WINDOW_SCHEMA = {
  object: {
    id: str,
    name: str,
    state: { oneOf: ['online', 'draining', 'offline', 'revoked'] },
    facts: { array: str },
    running: num,
    slots: num,
    agents: {
      array: {
        object: { id: str, role: str, state: AGENT_STATE, doing: str, task: { nullable: str }, task_title: str, since: { nullable: num } },
      },
    },
  },
} as const satisfies Schema;

export function parseTranscript(v: unknown): Transcript {
  return parse(v, TRANSCRIPT_SCHEMA);
}
export function parseWorkerWindow(v: unknown): WorkerWindow {
  return parse(v, WORKER_WINDOW_SCHEMA);
}
