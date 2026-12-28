// What the pages show before the first data arrives: the same views, filled with placeholder
// values of a realistic length, drawn as grey blocks (`.is-loading .sk` and `.busy .skel` in
// app.css). The page keeps its final layout, so nothing jumps when the data comes.

import type { AgentDetail, Cluster, Overview, TaskDetail } from './types.ts';

export const SKELETON_CLUSTER: Cluster = {
  id: '…',
  name: 'Cluster name',
  master: 2,
  master_label: 'Build',
  n: 0,
  t: 0,
  w: 0,
  q: 0,
  p: 0,
  profile: 'network-profile',
  workers: 'w-01, w-02',
  playbook: 'playbook v1',
  tasks: ['A task the cluster is working on', 'Another task in progress', 'A third task'],
};

export const SKELETON: Overview = {
  demo: false,
  project: { name: 'project', subtitle: 'project · loading the run · run 0', chip: 'project · run 0', run: 0, paused: false, started_at: 0 },
  phases: [
    { id: 'discover', label: 'Discover', state: 'next' },
    { id: 'build', label: 'Build', state: 'next' },
    { id: 'harden', label: 'Harden', state: 'next' },
    { id: 'run', label: 'Run and improve', state: 'next' },
  ],
  elapsed_ms: 0,
  slots: { in_use: 0, total: 0, bulk_in_use: 0, bulk_total: 0, control_in_use: 0, control_total: 0, providers: 0 },
  agents: { total: 0, thinking: 0, tools: 0, queued: 0, paused: 0 },
  tests: { passing: 0, defined: 0, last_hour: 0 },
  gate: { waiting: 0, merged: 0, sent_back: 0 },
  throughput: { turns_per_min: 0, tokens_per_min: 0, cache_hit_pct: null },
  workers: { online: 0, enrolled: 0, draining: 0, slots_free: 0 },
  limit: null,
  clusters: [SKELETON_CLUSTER],
  attention: [
    { level: 'note', title: 'Something that needs the owner', detail: 'A line of detail about it, about this long.', links: [] },
    { level: 'note', title: 'Another event to look at', detail: 'More detail about the event.', links: [] },
    { level: 'note', title: 'A third event', detail: 'And its detail.', links: [] },
  ],
  chart: { defined: 0, hours: 14, points: [], bands: [] },
  reviews: [
    { at: '00:00', text: 'What the overseer decided at this review.' },
    { at: '00:01', text: 'Another review, a little shorter.' },
    { at: '00:02', text: 'A third review of the run.' },
  ],
  controller: { healthy: true, cores: 0, mem_gb: 0, db: 'SQLite', version: '0.0.0', signed_in: 'owner · token' },
};

const STATUS = {
  summary: 'What the agent’s task asks of it',
  done: 'What it has done so far, in a line',
  next: 'What it will do next',
  blockers: 'None',
  confidence: null,
  tests: '',
};

export const SKELETON_AGENT: AgentDetail = {
  id: 'builder-00',
  role: 'Builder',
  cluster: 'Cluster name',
  cluster_id: '…',
  state: 'thinking',
  doing: '',
  worker: 'w-00',
  network: 'network-profile',
  turns: 0,
  task: 'T-000',
  model: 'model-name',
  paused_reason: '',
  status: STATUS,
  layers: [
    { name: 'Machine charter', note: 'same for all · cached', tokens: 3000 },
    { name: 'Role card: Builder', note: 'cached', tokens: 1000 },
    { name: 'Playbook name v1', note: 'versioned · cached', tokens: 6000 },
    { name: 'Task packet T-000', note: 'contract, done-test, files', tokens: 2000 },
    { name: 'Live turns', note: 'compacted when long', tokens: 20_000 },
  ],
  context_window: 0,
  last_call: { tool: 'shell', command: 'a command the agent ran', output: 'its output', exit_code: 0, is_error: false, running: false, worker: 'w-00', at: 0 },
  network_detail: 'what the profile let through in the last hour',
  bad_turns: { today: 0, kinds: [], fixed: 0, parked: 0 },
};

export const SKELETON_TASK: TaskDetail = {
  id: 'T-000',
  title: 'A task’s title',
  cluster: 'Cluster',
  cluster_short: 'Clus',
  kind: 'build',
  state: 'ready',
  priority: 'normal',
  owner: 'builder-00',
  deps: [],
  unblocks: 0,
  description: 'What the task is about, in a sentence of about this length.',
  contract: 'contract /path',
  done_test: 'tests/the-done-test.spec.ts',
  files: ['src/the/lease/**'],
  lease_mode: 'serial',
  reads: ['docs/the-spec.md'],
  exclusive: [],
  actual_files: ['src/the/lease/file.ts'],
  lease_rev: 0,
  base_sha: '1a2b3c4',
  worktree: 'task/T-000 on w-00',
  history: [
    { at: 0, text: 'Created by its master from the plan' },
    { at: 1, text: 'Claimed by an agent on a worker' },
  ],
  result: null,
  tests: null,
  parent: '',
  helpers: [],
};
