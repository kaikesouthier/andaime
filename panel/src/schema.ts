// Runtime checks for the controller's JSON. The schema below mirrors `types.ts`; `schema.test.ts`
// proves at compile time that the two describe exactly the same shape, so they cannot drift.

import type {
  AgentDetail,
  AgentsPage,
  AllChanges,
  AllPage,
  AuditRow,
  CreatedInvitation,
  ErrorBody,
  FleetData,
  Invitation,
  LiveMessage,
  Me,
  Member,
  Overview,
  OverviewResponse,
  ProjectMembersResponse,
  ProjectSummary,
  ProjectTeam,
  ProvidersPage,
  TaskDetail,
  TasksPage,
  CreatedEnrollToken,
  ImprovePage,
  NetworkPage,
  PlaybookText,
  SettingsPage,
  SkillDetail,
  SkillsPage,
  TokenRow,
  Transcript,
  UserRow,
  WorkerWindow,
  UpdatesResponse,
  WorkersResponse,
} from './types.ts';

export type Schema =
  | 'string'
  | 'number'
  | 'boolean'
  | { readonly nullable: Schema }
  | { readonly optional: Schema }
  | { readonly array: Schema }
  | { readonly map: Schema }
  | { readonly tuple: readonly Schema[] }
  | { readonly oneOf: readonly string[] }
  | { readonly anyOf: readonly Schema[] }
  | { readonly object: Readonly<Record<string, Schema>> };

type OptionalKeys<O> = { [K in keyof O]: O[K] extends { readonly optional: Schema } ? K : never }[keyof O];

/** Flattens an intersection of object types into one object type. */
type Flatten<T> = { [K in keyof T]: T[K] };

/** The TypeScript type a schema accepts. */
export type Infer<S> = S extends 'string'
  ? string
  : S extends 'number'
    ? number
    : S extends 'boolean'
      ? boolean
      : S extends { readonly nullable: infer I }
        ? Infer<I> | null
        : S extends { readonly optional: infer I }
          ? Infer<I>
          : S extends { readonly array: infer I }
            ? readonly Infer<I>[]
            : S extends { readonly map: infer I }
            ? Readonly<Record<string, Infer<I>>>
            : S extends { readonly tuple: readonly [infer A, infer B] }
              ? readonly [Infer<A>, Infer<B>]
              : S extends { readonly oneOf: readonly (infer L)[] }
                ? L
                : S extends { readonly anyOf: readonly (infer A)[] }
                  ? Infer<A>
                  : S extends { readonly object: infer O }
                    ? Flatten<
                        { readonly [K in Exclude<keyof O, OptionalKeys<O>>]: Infer<O[K]> } & {
                          readonly [K in OptionalKeys<O>]?: Infer<O[K]>;
                        }
                      >
                    : never;

export class ProtocolError extends Error {
  override name = 'ProtocolError';
  /** The type of the live message that could not be read, if it was one and said it. */
  readonly messageType: string | null;

  constructor(message: string, messageType: string | null = null) {
    super(message);
    this.messageType = messageType;
  }
}

function isRecord(v: unknown): v is Readonly<Record<string, unknown>> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function describe(v: unknown): string {
  if (v === null) return 'null';
  if (Array.isArray(v)) return 'an array';
  return typeof v;
}

/** Throws a `ProtocolError` naming the first value that does not match. */
export function check(v: unknown, s: Schema, path = '$'): void {
  const fail = (want: string): never => {
    throw new ProtocolError(`${path}: expected ${want}, got ${describe(v)}`);
  };
  if (s === 'number') {
    if (typeof v !== 'number' || !Number.isFinite(v)) fail('a finite number');
    return;
  }
  if (s === 'string' || s === 'boolean') {
    if (typeof v !== s) fail(`a ${s}`);
    return;
  }
  if ('nullable' in s) {
    if (v !== null) check(v, s.nullable, path);
    return;
  }
  if ('optional' in s) {
    if (v !== undefined) check(v, s.optional, path);
    return;
  }
  if ('array' in s) {
    if (!Array.isArray(v)) return fail('an array');
    v.forEach((item, i) => {
      check(item, s.array, `${path}[${i}]`);
    });
    return;
  }
  if ('map' in s) {
    if (!isRecord(v)) return fail('an object');
    for (const [key, item] of Object.entries(v)) check(item, s.map, `${path}.${key}`);
    return;
  }
  if ('tuple' in s) {
    if (!Array.isArray(v) || v.length !== s.tuple.length) return fail(`an array of ${s.tuple.length}`);
    s.tuple.forEach((item, i) => {
      check(v[i], item, `${path}[${i}]`);
    });
    return;
  }
  if ('oneOf' in s) {
    if (typeof v !== 'string' || !s.oneOf.includes(v)) fail(`one of ${s.oneOf.join(', ')}`);
    return;
  }
  if ('anyOf' in s) {
    const ok = s.anyOf.some((alt) => {
      try {
        check(v, alt, path);
        return true;
      } catch {
        return false;
      }
    });
    if (!ok) fail(s.anyOf.map((alt) => (typeof alt === 'string' ? alt : 'value')).join(' or '));
    return;
  }
  if (!isRecord(v)) return fail('an object');
  for (const [key, sub] of Object.entries(s.object)) check(v[key], sub, `${path}.${key}`);
}

const num = 'number';
const str = 'string';
const bool = 'boolean';
const when = { anyOf: [num, str] } as const;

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

const DESK_CARD_SCHEMA = {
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

const AGENT_STATE = { oneOf: ['thinking', 'tool', 'queued', 'paused', 'idle', 'stopped'] } as const;
const PRIORITY = { oneOf: ['control', 'path', 'normal', 'improve'] } as const;

/**
 * An object schema's fields with more fields added. A call marked pure, not a spread: the bundler
 * keeps a top-level spread as a possible side effect, which put these schemas in the login bundle.
 */
function withFields<const A extends Readonly<Record<string, Schema>>, const B extends Readonly<Record<string, Schema>>>(
  a: A,
  b: B,
): A & B {
  return { ...a, ...b };
}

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

const STATUS_BLOCK = {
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

const TASK_ROW = {
  id: str,
  title: str,
  cluster: str,
  cluster_short: str,
  kind: { oneOf: ['build', 'research'] },
  state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
  priority: PRIORITY,
  owner: { nullable: str },
  deps: { array: str },
  unblocks: num,
} as const;

export const TASKS_PAGE_SCHEMA = {
  object: {
    counts: {
      object: { total: num, merged: num, running: num, ready: num, gate: num, waiting: num, held: num },
    },
    tasks: { array: { object: TASK_ROW } },
    queue: {
      array: {
        object: {
          pool: str,
          in_use: num,
          total: num,
          waiting: { array: { object: { agent: str, what: str, priority: PRIORITY, unblocks: num, waited_ms: num } } },
        },
      },
    },
    rate: { nullable: { object: { provider: str, rps: num, max_rps: num } } },
    gate: {
      object: {
        columns: { array: str },
        rows: {
          array: {
            object: {
              task: str,
              title: str,
              checks: { array: { oneOf: ['pass', 'fail', 'running', 'waiting', 'skipped', 'queued'] } },
              result: { oneOf: ['merged', 'checking', 'sent_back', 'queued'] },
              at: { nullable: num },
              position: { nullable: num },
              reason: str,
            },
          },
        },
        merged_today: num,
        sent_back_today: num,
      },
    },
  },
} as const satisfies Schema;

export const TASK_DETAIL_SCHEMA = {
  object: /* @__PURE__ */ withFields(TASK_ROW, {
    description: str,
    contract: str,
    done_test: str,
    files: { array: str },
    lease_mode: { oneOf: ['serial', 'optimistic'] },
    reads: { array: str },
    exclusive: { array: str },
    actual_files: { array: str },
    lease_rev: num,
    base_sha: str,
    worktree: str,
    history: { array: { object: { at: num, text: str } } },
    result: STATUS_BLOCK,
    tests: { nullable: { object: { passed: num, failed: num } } },
    parent: str,
    helpers: {
      array: {
        object: {
          id: str,
          title: str,
          state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
        },
      },
    },
  }),
} as const satisfies Schema;

/** Checks `v` against `schema`, throwing a `ProtocolError` naming the first mismatch. */
function parse<S extends Schema>(v: unknown, schema: S): Infer<S> {
  check(v, schema);
  return v as Infer<S>;
}

export const parseAgentsPage = (v: unknown): AgentsPage => parse(v, AGENTS_PAGE_SCHEMA);
export const parseAgentDetail = (v: unknown): AgentDetail => parse(v, AGENT_DETAIL_SCHEMA);
export const parseTasksPage = (v: unknown): TasksPage => parse(v, TASKS_PAGE_SCHEMA);
export const parseTaskDetail = (v: unknown): TaskDetail => parse(v, TASK_DETAIL_SCHEMA);

export function isErrorBody(v: unknown): v is ErrorBody {
  return isRecord(v) && typeof v['error'] === 'string';
}

/** The overview, or the error the controller sent instead. Throws `ProtocolError` otherwise. */
export function parseOverviewResponse(v: unknown): OverviewResponse {
  if (isErrorBody(v)) return { error: v.error };
  check(v, OVERVIEW_SCHEMA);
  return v as Overview;
}

/** One `/api/live` message, or `null` for a message type this panel does not know. */
export function parseLiveMessage(text: string, last?: LastOverview): LiveMessage | null {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new ProtocolError('live message is not JSON');
  }
  if (!isRecord(v)) throw new ProtocolError('live message is not an object');
  try {
    return readLiveMessage(v, last);
  } catch (e) {
    // With its type, so the page it was for can say what is wrong.
    const type = v['type'];
    throw new ProtocolError(e instanceof Error ? e.message : String(e), typeof type === 'string' ? type : null);
  }
}

/** The Overview a live connection last got, as it came: `overview_changes` holds only the parts
 * that are different since, and is read as the whole Overview it makes. */
export interface LastOverview {
  project: string | undefined;
  data: Readonly<Record<string, unknown>> | null;
}

function readLiveMessage(v: Readonly<Record<string, unknown>>, last?: LastOverview): LiveMessage | null {
  const type = v['type'];
  const data = v['data'];
  const project = v['project'];
  if (project !== undefined && typeof project !== 'string') throw new ProtocolError(`${String(type)}: project is not a string`);
  const p = project === undefined ? {} : { project };
  if (type === 'overview') {
    if (last) {
      last.project = project;
      last.data = isRecord(data) ? data : null;
    }
    return { type, ...p, data: parseOverviewResponse(data) };
  }
  if (type === 'overview_changes') {
    if (!last || last.data === null || last.project !== project) throw new ProtocolError('overview_changes: the Overview they change is missing');
    if (!isRecord(data)) throw new ProtocolError('overview_changes: data is not an object');
    last.data = { ...last.data, ...data };
    return { type: 'overview', ...p, data: parseOverviewResponse(last.data) };
  }
  if (type === 'agents') return { type, ...p, data: parseAgentsPage(data) };
  if (type === 'agent') return { type, ...p, data: parseAgentDetail(data) };
  if (type === 'tasks') return { type, ...p, data: parseTasksPage(data) };
  if (type === 'task') return { type, ...p, data: parseTaskDetail(data) };
  if (type === 'network') return { type, ...p, data: parseNetworkPage(data) };
  if (type === 'improve') return { type, ...p, data: parseImprovePage(data) };
  if (type === 'settings') return { type, ...p, data: parseSettingsPage(data) };
  if (type === 'fleet') return { type, ...p, data: parseFleetData(data) };
  if (type === 'providers') return { type, ...p, data: parseProvidersPage(data) };
  if (type === 'projects') return { type, data: parseProjectSummaries(data) };
  if (type === 'all') return { type, data: parseAllPage(data) };
  if (type === 'all_changes') return { type, data: parseAllChanges(data) };
  if (type === 'me') return { type, data: parseMe(data) };
  if (type === 'watch_error') {
    const error = v['error'];
    const status = v['status'];
    if (typeof error !== 'string') throw new ProtocolError('watch_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('watch_error: status is not a finite number');
    return { type, ...p, error, status };
  }
  if (type === 'page_error') {
    const page = v['page'];
    const detail = v['detail'];
    const error = v['error'];
    const status = v['status'];
    if (typeof page !== 'string') throw new ProtocolError('page_error: page is not a string');
    if (detail !== null && typeof detail !== 'string') throw new ProtocolError('page_error: detail is neither null nor a string');
    if (typeof error !== 'string') throw new ProtocolError('page_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('page_error: status is not a finite number');
    return { type, ...p, page, detail, error, status };
  }
  if (type === 'transcript' || type === 'worker_window') {
    const id = v['id'];
    if (typeof id !== 'string') throw new ProtocolError(`${type}: id is not a string`);
    if (type === 'transcript') return { type, id, ...p, data: parseTranscript(data) };
    return { type, id, ...p, data: parseWorkerWindow(data) };
  }
  if (type === 'subscription_error') {
    const id = v['id'];
    const error = v['error'];
    const status = v['status'];
    if (typeof id !== 'string') throw new ProtocolError('subscription_error: id is not a string');
    if (typeof error !== 'string') throw new ProtocolError('subscription_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('subscription_error: status is not a finite number');
    return { type, id, ...p, error, status };
  }
  if (type === 'response') {
    const id = v['id'];
    if (typeof id !== 'string') throw new ProtocolError('response: id is not a string');
    if (typeof v['ok'] !== 'boolean') throw new ProtocolError('response: ok is not a boolean');
    if (v['ok']) return { type, id, ...p, ok: true, data: v['data'] };
    const error = v['error'];
    const status = v['status'];
    if (typeof error !== 'string') throw new ProtocolError('response: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('response: status is not a finite number');
    return { type, id, ...p, ok: false, error, status };
  }
  return null;
}

// ---- Network, Playbooks, Settings ---------------------------------------------------------------

export const NETWORK_PAGE_SCHEMA = {
  object: {
    enforced: bool,
    profiles: {
      array: {
        object: {
          name: str,
          kind: { oneOf: ['direct', 'allowlist', 'offline'] },
          description: str,
          hosts: { array: str },
          clusters: { array: str },
          agents: num,
          blocked_hour: { nullable: num },
        },
      },
    },
    clusters: { array: { object: { id: str, name: str, agents: num, profile: str } } },
    blocked: { array: { object: { id: str, at: num, agent: str, profile: str, host: str, port: num } } },
    always_blocked: { array: str },
  },
} as const satisfies Schema;

export const IMPROVE_PAGE_SCHEMA = {
  object: {
    playbooks: {
      array: {
        object: {
          name: str,
          live: str,
          clusters: { array: str },
          versions: { array: { object: { hash: str, at: num, tokens: num, note: str } } },
        },
      },
    },
  },
} as const satisfies Schema;

export const PLAYBOOK_TEXT_SCHEMA = { object: { name: str, hash: str, text: str } } as const satisfies Schema;

const WENT = { object: { tasks: num, opened: num, landed: num, sent_back: num, last_at: { nullable: num } } } as const;
const SKILL = {
  object: {
    name: str,
    about: str,
    own: bool,
    comes: { oneOf: ['pages', 'programs', 'research', 'files', 'asked'] },
    patterns: { array: str },
    version: str,
    parts: { array: str },
    went: WENT,
  },
} as const;

export const SKILLS_PAGE_SCHEMA = { object: { at: num, projects: num, skills: { array: SKILL } } } as const satisfies Schema;

export const SKILL_DETAIL_SCHEMA = {
  object: {
    skill: SKILL,
    text: str,
    parts: { array: { object: { name: str, text: str } } },
    versions: { array: { object: { version: str, went: WENT } } },
    recent: {
      array: {
        object: {
          project: str,
          id: str,
          title: str,
          state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
          at: num,
          opened: bool,
          sent_back: bool,
        },
      },
    },
  },
} as const satisfies Schema;

const ROLE_MODEL = { nullable: { object: { provider: str, model: str } } } as const;
const TOKEN_ROW = {
  object: { id: str, label: str, created_at: num, expires_at: num, max_uses: num, uses: num, revoked: bool },
} as const;

export const SETTINGS_PAGE_SCHEMA = {
  object: {
    run: {
      object: {
        project: str,
        goal: str,
        done_test: { nullable: str },
        checks: { array: { object: { name: str, command: str, timeout_secs: num } } },
      },
    },
    budget: {
      array: {
        object: {
          provider: str,
          day: str,
          dollars: num,
          target: num,
          cap: num,
          balance: { nullable: num },
          state: { oneOf: ['normal', 'warn', 'capped'] },
        },
      },
    },
    roles: {
      array: {
        object: {
          role: { oneOf: ['overseer', 'desk', 'master', 'watchdog', 'worker'] },
          main: ROLE_MODEL,
          fallback: ROLE_MODEL,
          rescue: ROLE_MODEL,
        },
      },
    },
    search: {
      object: {
        first_host: str,
        first_api_key_env: { nullable: str },
        first_api_key_set: bool,
        searxng_host: str,
        searxng_api_key_env: { nullable: str },
        searxng_api_key_set: bool,
        brave_configured: bool,
      },
    },
    web_proxy: {
      object: {
        configured: bool,
        host: { nullable: str },
        port: { nullable: num },
        env: { nullable: str },
        session_ttl_secs: num,
      },
    },
    tokens: { array: TOKEN_ROW },
  },
} as const satisfies Schema;

export const CREATED_TOKEN_SCHEMA = { object: { token: str, row: TOKEN_ROW } } as const satisfies Schema;

// Declarations, not constants: `parseLiveMessage` above calls them.
export function parseNetworkPage(v: unknown): NetworkPage {
  return parse(v, NETWORK_PAGE_SCHEMA);
}
export function parseImprovePage(v: unknown): ImprovePage {
  return parse(v, IMPROVE_PAGE_SCHEMA);
}
const BRIEF_SCHEMA = { object: { text: str } } as const satisfies Schema;

/** Of `GET /api/projects/<id>/brief`, what the owner wrote. */
export function parseBrief(v: unknown): { readonly text: string } {
  return parse(v, BRIEF_SCHEMA);
}
const TEAM_SCHEMA = {
  object: { team: { object: { clusters: { map: num }, max_agents: num, network: { nullable: str }, sites: { array: str } } } },
} as const satisfies Schema;

/** Of `GET /api/projects/<id>`, its agents and what they may open. */
export function parseTeam(v: unknown): ProjectTeam {
  return parse(v, TEAM_SCHEMA).team;
}
export function parsePlaybookText(v: unknown): PlaybookText {
  return parse(v, PLAYBOOK_TEXT_SCHEMA);
}
export function parseSkillsPage(v: unknown): SkillsPage {
  return parse(v, SKILLS_PAGE_SCHEMA);
}
export function parseSkillDetail(v: unknown): SkillDetail {
  return parse(v, SKILL_DETAIL_SCHEMA);
}
export function parseSettingsPage(v: unknown): SettingsPage {
  return parse(v, SETTINGS_PAGE_SCHEMA);
}
export function parseCreatedToken(v: unknown): CreatedEnrollToken {
  return parse(v, CREATED_TOKEN_SCHEMA);
}

// ---- The Fleet page, and the Providers and limits page ------------------------------------------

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

const MODEL_REF = { nullable: { object: { provider: str, model: str } } } as const;

export const PROVIDERS_PAGE_SCHEMA = {
  object: {
    accounts: {
      array: {
        object: {
          id: str,
          providers: { array: str },
          burst: num,
          limiter: {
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
          },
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

export const parseWorkers = (v: unknown): WorkersResponse => parse(v, WORKERS_SCHEMA);
export const parseTokens = (v: unknown): readonly TokenRow[] => parse(v, TOKENS_SCHEMA);
/** `POST /api/workers/{id}/doctor`: of the worker's report, what the panel shows. */
export const WORKER_CHECK_SCHEMA = { object: { report: { object: { problems: { array: str } } } } } as const satisfies Schema;
export const parseWorkerCheck = (v: unknown): Infer<typeof WORKER_CHECK_SCHEMA> => parse(v, WORKER_CHECK_SCHEMA);
export const parseUpdates = (v: unknown): UpdatesResponse => parse(v, UPDATES_SCHEMA);
export const parseFleetData = (v: unknown): FleetData => parse(v, FLEET_SCHEMA);
export const parseProvidersPage = (v: unknown): ProvidersPage => parse(v, PROVIDERS_PAGE_SCHEMA);

// ---- The floating windows ----------------------------------------------------------------------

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

// ---- Projects, accounts, roles, members, invitations and audit ---------------------------------

export const PROJECT_STATUS = { oneOf: ['running', 'paused', 'created', 'done', 'archived', 'error'] } as const;
export const GLOBAL_ROLE = { oneOf: ['admin', 'auditor', 'member'] } as const;
export const PROJECT_ROLE = { oneOf: ['owner', 'operator', 'developer', 'viewer', 'auditor'] } as const;

export const PROJECT_SUMMARY_SCHEMA = {
  object: {
    id: str,
    name: str,
    status: PROJECT_STATUS,
    phase: str,
    run: num,
    archived: bool,
    error: { nullable: str },
    role: { nullable: PROJECT_ROLE },
    agents_working: { optional: num },
    outcomes_proven: { optional: num },
    outcomes_total: { optional: num },
    outcomes_looks: { optional: num },
    waits_for_owner: { optional: num },
  },
} as const satisfies Schema;

export const PROJECTS_SCHEMA = { array: PROJECT_SUMMARY_SCHEMA } as const satisfies Schema;

export const USER_SCHEMA = {
  object: {
    id: str,
    username: str,
    display_name: str,
    email: { nullable: str },
    global_role: GLOBAL_ROLE,
    status: { oneOf: ['active', 'disabled'] },
    is_system: bool,
    created_at: num,
    updated_at: num,
    last_login_at: { nullable: num },
  },
} as const satisfies Schema;

export const USERS_SCHEMA = { array: USER_SCHEMA } as const satisfies Schema;

export const ME_SCHEMA = {
  object: {
    user: { nullable: USER_SCHEMA },
    global_role: GLOBAL_ROLE,
    memberships: { array: { object: { project: str, role: PROJECT_ROLE } } },
    auth_level: str,
    via: str,
  },
} as const satisfies Schema;

export const MEMBER_SCHEMA = {
  object: {
    project: str,
    user_id: str,
    username: { nullable: str },
    display_name: { nullable: str },
    email: { optional: { nullable: str } },
    role: PROJECT_ROLE,
    invited_by: str,
    created_at: num,
    updated_at: num,
    last_login_at: { optional: { nullable: num } },
  },
} as const satisfies Schema;

export const PROJECT_MEMBERS_SCHEMA = {
  object: { project: str, members: { array: MEMBER_SCHEMA } },
} as const satisfies Schema;

export const INVITATION_SCHEMA = {
  object: {
    id: str,
    project_id: { nullable: str },
    global_role: { nullable: GLOBAL_ROLE },
    project_role: { nullable: PROJECT_ROLE },
    email: { nullable: str },
    target_username: { nullable: str },
    invited_by: str,
    created_at: num,
    expires_at: num,
    accepted_at: { nullable: num },
    accepted_by: { nullable: str },
    revoked_at: { nullable: num },
  },
} as const satisfies Schema;

export const INVITATIONS_SCHEMA = { array: INVITATION_SCHEMA } as const satisfies Schema;

export const CREATED_INVITATION_SCHEMA = {
  object: { invitation: INVITATION_SCHEMA, token: str },
} as const satisfies Schema;

export const AUDIT_ROW_SCHEMA = {
  object: {
    id: num,
    at: num,
    actor_user_id: { nullable: str },
    actor_kind: { oneOf: ['user', 'system', 'anonymous'] },
    actor_name: str,
    actor_role: str,
    actor_via: str,
    project_id: { nullable: str },
    action: str,
    target: str,
    outcome: { oneOf: ['ok', 'denied', 'failed'] },
    detail: str,
    request_id: str,
    peer_ip: str,
  },
} as const satisfies Schema;

export const AUDIT_SCHEMA = { array: AUDIT_ROW_SCHEMA } as const satisfies Schema;

export const parseProjectSummary = (v: unknown): ProjectSummary => parse(v, PROJECT_SUMMARY_SCHEMA);
export const parseProjectSummaries = (v: unknown): readonly ProjectSummary[] => parse(v, PROJECTS_SCHEMA);
export const parseUser = (v: unknown): UserRow => parse(v, USER_SCHEMA);
export const parseUsers = (v: unknown): readonly UserRow[] => parse(v, USERS_SCHEMA);
export const parseMe = (v: unknown): Me => parse(v, ME_SCHEMA);
export const parseProjectMembers = (v: unknown): ProjectMembersResponse => parse(v, PROJECT_MEMBERS_SCHEMA);
export const parseInvitations = (v: unknown): readonly Invitation[] => parse(v, INVITATIONS_SCHEMA);
export const parseCreatedInvitation = (v: unknown): CreatedInvitation => parse(v, CREATED_INVITATION_SCHEMA);
export const parseAudit = (v: unknown): readonly AuditRow[] => parse(v, AUDIT_SCHEMA);
/** A single member or invitation, as a mutation's response carries it (`ok` + the row). */
export const parseInvitation = (v: unknown): Invitation => parse(v, INVITATION_SCHEMA);
export const parseMember = (v: unknown): Member => parse(v, MEMBER_SCHEMA);

// ---- All work: every project at once ------------------------------------------------------------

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
