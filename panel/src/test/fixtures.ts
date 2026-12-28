// Test data: the controller's `demo()` (the mockup's sample run) copied from
// crates/andaime-controller/src/overview.rs, and a snapshot of a young real run.

import { DEMO_NOW } from '../format.ts';
import type { Cluster, Outcomes, Overview } from '../types.ts';

/** A fixed "now" for tests: 2026-12-18 15:00 local time. */
export const NOW = new Date(2026, 11, 18, 15, 0).getTime();

function c(
  id: string,
  name: string,
  master: number,
  n: number,
  t: number,
  w: number,
  q: number,
  p: number,
  profile: string,
  workers: string,
  playbook: string,
  tasks: readonly string[],
): Cluster {
  const label = ['Plan', 'Research', 'Build', 'Audit', 'Dispatch'][master] ?? 'Dispatch';
  return { id, name, master, master_label: label, n, t, w, q, p, profile, workers, playbook, tasks };
}

/** The sample run's outcomes: one works, one stops at step 3 of 6 with a task on it, one gets its test.
 * Its times are relative to the sample run's "now" (format.ts, `DEMO_NOW`). */
export const OUTCOMES: Outcomes = {
  works: 1,
  total: 3,
  resting: false,
  running: null,
  list: [
    {
      id: 'A1',
      says: 'A visitor makes an account and is still signed in after a restart',
      state: 'works',
      why: '',
      steps: [
        { says: 'The sign-up page opens from the home page', ok: true },
        { says: 'Signing up lands on the dashboard', ok: true },
        { says: 'Signing out and in again works', ok: true },
        { says: 'After a restart the visitor is still signed in', ok: true },
      ],
      result: 'green',
      detail: '',
      log: '',
      at: DEMO_NOW - 12 * 60_000,
      commit: '4f2a91c',
      current: true,
      stand_ins: [],
      slice: null,
      tries: 0,
      faults: 6,
    },
    {
      id: 'A2',
      says: 'A customer orders a plan and gets a website that answers',
      state: 'to_do',
      why: '',
      steps: [
        { says: 'The home page leads to the plans', ok: true },
        { says: 'Every plan shows its monthly price', ok: true },
        { says: 'Picking a plan opens the checkout with that plan in it', ok: false },
        { says: 'Paying with a test card confirms the order', ok: null },
        { says: 'The new website answers at its own address', ok: null },
        { says: 'The order shows on the first bill', ok: null },
      ],
      result: 'wrong',
      detail: 'The checkout opened, but it was empty: it said "No plan selected" after the plan Starter was picked.',
      log: [
        '14:13:58 web      GET /plans 200 in 12 ms',
        '14:14:01 web      POST /api/cart {"plan":"starter"} 200 in 9 ms',
        '14:14:01 billing  cart 8c1e: unknown plan "starter", nothing added',
        '14:14:02 web      GET /checkout 200 in 15 ms',
        '14:14:02 web      checkout rendered without a plan',
      ].join('\n'),
      at: DEMO_NOW - 8 * 60_000,
      commit: '4f2a91c',
      current: true,
      stand_ins: ['Stripe'],
      slice: { id: 'T-171', title: 'Plan picker', state: 'running', agent: 'builder-02' },
      tries: 1,
      faults: 9,
    },
    {
      id: 'A3',
      says: 'A customer asks for help and reads the answer',
      state: 'untested',
      why: '',
      steps: [
        { says: 'The help page takes a question', ok: null },
        { says: 'The question shows in the staff inbox', ok: null },
        { says: 'The answer reaches the customer', ok: null },
      ],
      result: null,
      detail: '',
      log: '',
      at: null,
      commit: '',
      current: true,
      stand_ins: [],
      slice: null,
      tries: 0,
      writing: { id: 'T-174', title: 'Write the test of A3: A customer asks for help and reads the answer', state: 'running', agent: 'research-01' },
    },
  ],
};

export const DEMO: Overview = {
  demo: true,
  project: {
    name: 'hostforge',
    subtitle: 'hostforge · a full web hosting company site · run 3',
    chip: 'hostforge · run 3',
    run: 3,
    paused: false,
    started_at: NOW - (14 * 60 + 22) * 60_000,
  },
  phases: [
    { id: 'discover', label: 'Discover', state: 'done' },
    { id: 'build', label: 'Build', state: 'current' },
    { id: 'harden', label: 'Harden', state: 'next' },
    { id: 'run', label: 'Run and improve', state: 'next' },
  ],
  elapsed_ms: (14 * 60 + 22) * 60_000,
  slots: { in_use: 58, total: 64, bulk_in_use: 55, bulk_total: 60, control_in_use: 3, control_total: 4, providers: 2 },
  agents: { total: 160, thinking: 58, tools: 64, queued: 33, paused: 5 },
  tests: { passing: 412, defined: 538, last_hour: 38 },
  gate: { waiting: 9, merged: 124, sent_back: 6 },
  throughput: { turns_per_min: 341, tokens_per_min: 2_100_000, cache_hit_pct: 81 },
  workers: { online: 8, enrolled: 9, draining: 1, slots_free: 31 },
  limit: {
    title: 'Limit right now: request rate.',
    detail:
      'The bulk provider was cut from 12 to 6 requests a second after a burst of 429s; 30 agents wait for a request token, not for a slot.',
    link: '/providers',
  },
  clusters: [
    c('research', 'Research', 1, 18, 6, 7, 4, 1, 'research-pool', 'w-03, w-04', 'research v9', [
      'Survey VPS plans on 12 hosting sites',
      'Collect DNS provider API docs',
      'Summarize card-payment rules',
    ]),
    c('store', 'Storefront', 2, 26, 9, 12, 5, 0, 'builders-allowlist', 'w-01, w-02, w-05', 'build-web v14', [
      'Plan picker and checkout page',
      'Domain search with live availability',
      'End-to-end tests for the pricing page',
    ]),
    c('panel', 'Control panel', 2, 24, 8, 11, 5, 0, 'builders-allowlist', 'w-02, w-06', 'build-web v14', [
      'File manager uploads',
      'DNS zone editor',
      'SSL certificate status card',
    ]),
    c('prov', 'Provisioning', 2, 22, 7, 10, 4, 1, 'wg-staging', 'w-06, w-07', 'build-ops v6', [
      'Create a VPS from a template',
      'Disk quota enforcement',
      'Suspend and resume accounts',
    ]),
    c('bill', 'Billing', 2, 16, 6, 6, 3, 1, 'builders-allowlist', 'w-05', 'build-web v14', [
      'Invoices with tax lines',
      'Proration on plan change',
      'Dunning e-mails, mocked',
    ]),
    c('audit', 'Audit', 3, 18, 7, 8, 3, 0, 'offline', 'w-08', 'audit v11', [
      'Auth flows through the security lens',
      'Contract tests for billing v3',
      'Accessibility pass on checkout',
    ]),
    c('ops', 'Ops', 4, 12, 5, 4, 3, 0, 'wg-staging', 'w-07', 'ops v5', [
      'Deploy the staging stack',
      'Backup and restore drill',
      'Load test: 500 sign-ups a minute',
    ]),
    c('improve', 'Improve', 0, 10, 4, 3, 1, 2, 'research-pool', 'w-04', 'improve v3', [
      'Benchmark playbook build-web v15 against v14',
      'Mine sent-back merges for new rules',
    ]),
    c('arch', 'Architecture', 0, 8, 3, 3, 2, 0, 'builders-allowlist', 'w-01', 'architect v7', [
      'Billing API contract v3',
      'Review the provisioning data model',
    ]),
  ],
  selected: 'store',
  attention: [
    {
      level: 'bad',
      title: 'Profile eu-residential failed its health check',
      detail: '4 agents paused, failing closed. 2 of 5 proxies time out.',
      links: [{ label: 'Open profile', href: '/network' }],
    },
  ],
  desk: {
    decisions: [
      {
        id: 7,
        kind: 'decision',
        matter: 'scope',
        title: 'M0 is done. Go on into M1?',
        options: [
          {
            key: 'a',
            label: 'Go on into M1',
            consequence: "Planning starts on M1's 40 tasks; spend stays under the cap.",
            recommended: true,
            does: 'Tells the overseer: Go on into M1.',
          },
          {
            key: 'b',
            label: 'Stop at M0',
            consequence: "The run winds down once M0's last checks pass.",
            recommended: false,
            does: 'Tells the overseer: Stop at M0.',
          },
          {
            key: 'c',
            label: 'Pause the run',
            consequence: 'Nothing new starts until you resume.',
            recommended: false,
            does: 'Pauses the run',
          },
        ],
        details: "M0's done-test passed on main at 14:02. M1 adds the billing portal and the DNS editor.",
        waiting: "Planning M1 waits; M0's hardening goes on.",
        from: 'desk',
        at: '14:05',
      },
    ],
    statuses: [
      {
        id: 6,
        kind: 'status',
        matter: 'spend',
        title: "Spend is past today's target",
        line: '$2.40 of the $5.00 cap; on pace to stay under it.',
        from: 'desk',
        at: '13:52',
        covered: [
          {
            level: 'warn',
            title: 'deepseek spend is past its daily target',
            detail: '$2.40 of $2.00 target, cap $5.00.',
            links: [{ label: 'Open', href: '/providers' }],
          },
        ],
      },
    ],
    machine: 3,
    machine_items: [
      {
        level: 'warn',
        title: 'builder-17 paused by the watchdogs',
        detail: 'Same failing test for 25 minutes; 14 edits that undo each other.',
        links: [{ label: 'Open agent', href: '/agents' }],
        count: 2,
      },
      {
        level: 'note',
        title: 'The merge gate sent back T-212',
        detail: 'Contract test billing/invoice.spec failed on the merged tree.',
        links: [{ label: 'Open task', href: '/tasks' }],
      },
    ],
  },
  chart: {
    defined: 538,
    hours: 14,
    points: [0, 0, 0, 6, 22, 48, 85, 130, 176, 222, 268, 315, 350, 385, 412].map((v, i) => [i, v] as const),
    bands: [{ label: 'Discover', from: 0, to: 3 }],
  },
  reviews: [
    { at: '14:15', text: 'Rebalanced Billing; contract v3 published to every builder.' },
    { at: '14:00', text: 'No change. Storefront ahead of plan, 22 tests green this hour.' },
    { at: '13:45', text: 'Escalation: builder-09 and audit-03 disagreed on auth; audit wins, rule added.' },
    { at: '13:30', text: 'Opened Harden prep: 12 security tasks queued behind Build.' },
  ],
  controller: { healthy: true, cores: 4, mem_gb: 8, db: 'SQLite', version: '0.1.0', signed_in: 'owner · token' },
  outcomes: OUTCOMES,
  results: { progress: 'demo', findings: 'demo' },
};

/** A real run two hours in: no provider, no agents, one event, no reviews. */
export const REAL: Overview = {
  demo: false,
  project: { name: 'acme', subtitle: 'acme · run 1', chip: 'acme · run 1', run: 1, paused: false, started_at: NOW - 7_200_000 },
  phases: [
    { id: 'discover', label: 'Discover', state: 'current' },
    { id: 'build', label: 'Build', state: 'next' },
  ],
  elapsed_ms: 7_200_000,
  slots: { in_use: 0, total: 0, bulk_in_use: 0, bulk_total: 0, control_in_use: 0, control_total: 0, providers: 0 },
  agents: { total: 0, thinking: 0, tools: 0, queued: 0, paused: 0 },
  tests: { passing: 0, defined: 0, last_hour: 0 },
  gate: { waiting: 0, merged: 0, sent_back: 0 },
  throughput: { turns_per_min: 0, tokens_per_min: 0, cache_hit_pct: null },
  workers: { online: 1, enrolled: 1, draining: 0, slots_free: 4 },
  limit: null,
  clusters: [c('core', 'Core', 2, 0, 0, 0, 0, 0, 'direct', 'w-01', 'none yet', [])],
  attention: [
    {
      level: 'info',
      title: 'Created an enrollment token',
      detail: '1 uses, expires in 24 h',
      at: NOW - 600_000,
      links: [{ label: 'Open', href: '/fleet' }],
    },
  ],
  chart: { defined: 0, hours: 2, points: [], bands: [] },
  reviews: [],
  controller: { healthy: true, cores: 8, mem_gb: 16, db: 'SQLite', version: '0.1.0', signed_in: 'owner · token' },
};

/** A copy of an overview without its outcomes, as a project that has none. */
export function withoutOutcomes(o: Overview): Overview {
  const copy: { -readonly [K in keyof Overview]: Overview[K] } = { ...o };
  delete copy.outcomes;
  return copy;
}

/** A copy of an overview with some fields replaced. */
export function withChanges(o: Overview, patch: Partial<Overview>): Overview {
  return { ...o, ...patch };
}
