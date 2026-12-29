// The Overview, with its mesh, the owner's desk and the outcomes.

import type { ErrorBody, Overview, OverviewResponse } from '../types.ts';
import { bool, check, isRecord, num, str, when } from './check.ts';
import type { Schema } from './check.ts';

/** `Overview.mesh`: the agents of the live mesh (types.ts, `Mesh`). */
const MESH_SCHEMA = {
  object: {
    agents: {
      array: {
        object: {
          id: str,
          cluster_id: str,
          state: { oneOf: ['thinking', 'tool', 'queued', 'paused', 'idle', 'stopped'] },
          worker: { nullable: str },
          task: { nullable: str },
          reason: { optional: str },
        },
      },
    },
    workers: { array: str },
    handoffs: {
      optional: {
        array: {
          object: {
            seq: num,
            kind: { oneOf: ['dispatch', 'tool', 'result', 'finish', 'escalate', 'review'] },
            agent: { nullable: str },
            master: { nullable: num },
            worker: { nullable: str },
            at: num,
          },
        },
      },
    },
  },
} as const satisfies Schema;

/** `Overview.attention`, and the items under a desk card or in the machine's fold. */
const ATTENTION_SCHEMA = {
  object: {
    level: { oneOf: ['bad', 'warn', 'info', 'note'] },
    title: str,
    detail: str,
    at: { optional: when },
    links: { array: { object: { label: str, href: str } } },
    count: { optional: num },
  },
} as const satisfies Schema;

/** A page and how it looked (types.ts, `Shot`). */
const SHOT_SCHEMA = {
  object: { page: str, at: num, agent: str, task: { optional: str }, pictures: { array: { object: { file: str, label: str } } } },
} as const satisfies Schema;

export const DESK_CARD_SCHEMA = {
  object: {
    id: num,
    kind: { oneOf: ['decision', 'status'] },
    matter: { oneOf: ['spend', 'scope', 'approval', 'security', 'infrastructure'] },
    title: str,
    line: { optional: str },
    options: {
      optional: { array: { object: { key: str, label: str, consequence: str, recommended: bool, does: str, words: { optional: bool } } } },
    },
    details: { optional: str },
    waiting: { optional: str },
    from: { oneOf: ['overseer', 'desk'] },
    at: when,
    covered: { optional: { array: ATTENTION_SCHEMA } },
    shots: { optional: { array: SHOT_SCHEMA } },
  },
} as const satisfies Schema;

/** `Overview.desk`: the owner's desk (types.ts, `Desk`). */
const DESK_SCHEMA = {
  object: {
    decisions: { array: DESK_CARD_SCHEMA },
    statuses: { array: DESK_CARD_SCHEMA },
    machine: num,
    machine_items: { array: ATTENTION_SCHEMA },
  },
} as const satisfies Schema;

const SLICE_SCHEMA = { object: { id: str, title: str, state: str, agent: { nullable: str } } } as const satisfies Schema;

/** `Overview.outcomes` (types.ts, `Outcomes`). States and results are plain strings: one this panel
 * does not know yet must not take the page away. */
const OUTCOMES_SCHEMA = {
  object: {
    works: num,
    total: num,
    looks: { optional: num },
    resting: bool,
    running: { nullable: { object: { id: str, since: num } } },
    list: {
      array: {
        object: {
          id: str,
          says: str,
          state: str,
          why: str,
          asks: { optional: bool },
          look: { optional: bool },
          steps: { array: { object: { says: str, ok: { nullable: bool } } } },
          result: { nullable: str },
          detail: str,
          log: str,
          at: { nullable: num },
          commit: str,
          current: bool,
          stand_ins: { array: str },
          slice: { nullable: SLICE_SCHEMA },
          tries: num,
          writing: { optional: { nullable: SLICE_SCHEMA } },
          faults: { optional: num },
        },
      },
    },
  },
} as const satisfies Schema;

export const OVERVIEW_SCHEMA = {
  object: {
    demo: bool,
    project: {
      object: {
        name: str,
        subtitle: str,
        chip: str,
        run: num,
        paused: bool,
        started_at: num,
        done_at: { optional: num },
        done_commit: { optional: str },
        done_summary: { optional: str },
      },
    },
    phases: {
      array: { object: { id: str, label: str, state: { oneOf: ['done', 'current', 'next'] } } },
    },
    elapsed_ms: num,
    slots: {
      object: {
        in_use: num,
        total: num,
        bulk_in_use: num,
        bulk_total: num,
        control_in_use: num,
        control_total: num,
        providers: num,
      },
    },
    agents: { object: { total: num, thinking: num, tools: num, queued: num, paused: num } },
    seats: { optional: { object: { total: num, working: num, free: num, why: str, fault: bool } } },
    tests: { object: { passing: num, defined: num, last_hour: num } },
    gate: { object: { waiting: num, merged: num, sent_back: num } },
    throughput: {
      object: { turns_per_min: num, tokens_per_min: num, cache_hit_pct: { nullable: num } },
    },
    workers: { object: { online: num, enrolled: num, draining: num, slots_free: num } },
    limit: { nullable: { object: { title: str, detail: str, link: str } } },
    clusters: {
      array: {
        object: {
          id: str,
          name: str,
          master: num,
          master_label: str,
          n: num,
          t: num,
          w: num,
          q: num,
          p: num,
          profile: str,
          workers: str,
          playbook: str,
          tasks: { array: str },
        },
      },
    },
    selected: { optional: str },
    attention: { array: ATTENTION_SCHEMA },
    desk: { optional: DESK_SCHEMA },
    chart: {
      object: {
        defined: num,
        hours: num,
        points: { array: { tuple: [num, num] } },
        bands: { array: { object: { label: str, from: num, to: num } } },
      },
    },
    reviews: { array: { object: { at: when, text: str } } },
    controller: {
      object: {
        healthy: bool,
        cores: num,
        mem_gb: { nullable: num },
        db: str,
        version: str,
        signed_in: str,
      },
    },
    mesh: { optional: MESH_SCHEMA },
    recent: {
      optional: {
        array: {
          object: {
            id: num,
            at: num,
            level: { oneOf: ['bad', 'warn', 'info', 'note'] },
            kind: str,
            subject: str,
            title: str,
            detail: str,
            link: str,
          },
        },
      },
    },
    services: {
      optional: {
        array: {
          object: {
            name: str,
            env: str,
            allowed: num,
            refused: num,
            failed: num,
            last_at: { nullable: num },
            last_by: { nullable: str },
            today: num,
            per_day: { nullable: num },
            places: num,
            places_taken: num,
          },
        },
      },
    },
    outcomes: { optional: OUTCOMES_SCHEMA },
    brief: { optional: { object: { state: str, since: num, task: { nullable: str } } } },
    planning: {
      optional: {
        object: { state: str, line: str, done: num, total: num, since: num, task: { nullable: str }, holds: bool },
      },
    },
    shots: { optional: { array: SHOT_SCHEMA } },
    results: { optional: { object: { progress: { optional: str }, findings: { optional: str } } } },
  },
} as const satisfies Schema;

export function isErrorBody(v: unknown): v is ErrorBody {
  return isRecord(v) && typeof v['error'] === 'string';
}

/** The overview, or the error the controller sent instead. Throws `ProtocolError` otherwise. */
export function parseOverviewResponse(v: unknown): OverviewResponse {
  if (isErrorBody(v)) return { error: v.error };
  check(v, OVERVIEW_SCHEMA);
  return v as Overview;
}
