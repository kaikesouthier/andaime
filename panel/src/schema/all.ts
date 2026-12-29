// All work: every project at once.

import type { AllChanges, AllPage } from '../types.ts';
import { AGENT_STATE } from './agents.ts';
import { num, parse, str } from './check.ts';
import type { Schema } from './check.ts';
import { DESK_CARD_SCHEMA } from './overview.ts';

const ALL_HEAD = {
  object: {
    name: str,
    status: str,
    error: { nullable: str },
    total: num,
    working: num,
    goals: { nullable: { object: { works: num, looks: num, total: num } } },
    done_today: num,
    news: { nullable: { object: { title: str, at: num } } },
    why: str,
    overseer: { nullable: { object: { id: str, state: AGENT_STATE } } },
  },
} as const satisfies Schema;
const ALL_AGENTS = { array: { object: { id: str, state: AGENT_STATE, worker: { nullable: str }, task: { nullable: str }, title: str } } } as const satisfies Schema;
const ALL_WORKERS = { array: { object: { id: str, state: str, running: num, slots: num } } } as const satisfies Schema;
const ALL_NUMBERS = { object: { written_per_sec: num, per_min: num, total: num, today: num } } as const satisfies Schema;
const ALL_DESK = {
  object: { cards: { array: DESK_CARD_SCHEMA }, asks: { array: { object: { id: str, says: str, why: str } } } },
} as const satisfies Schema;

export const ALL_PAGE_SCHEMA = {
  object: { projects: { array: { object: { id: str, head: ALL_HEAD, desk: ALL_DESK, agents: ALL_AGENTS } } }, workers: ALL_WORKERS, numbers: { nullable: ALL_NUMBERS } },
} as const satisfies Schema;

export const ALL_CHANGES_SCHEMA = {
  object: {
    projects: {
      array: {
        object: { id: str, head: { optional: ALL_HEAD }, desk: { optional: ALL_DESK }, agents: { optional: ALL_AGENTS }, gone: { optional: { array: str } } },
      },
    },
    removed: { array: str },
    workers: { optional: ALL_WORKERS },
    numbers: { optional: ALL_NUMBERS },
  },
} as const satisfies Schema;

export function parseAllPage(v: unknown): AllPage {
  return parse(v, ALL_PAGE_SCHEMA);
}
export function parseAllChanges(v: unknown): AllChanges {
  return parse(v, ALL_CHANGES_SCHEMA);
}
