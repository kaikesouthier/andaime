// What the Fleet page shows, worked out from the controller's data: each worker as the stored row
// and its live connection merged, the words for its kind, state and capabilities, the fleet's
// totals, the enrollment tokens still usable, and the commands that add a worker. Pure.

import { fmtAgo, fmtCount, fmtElapsed, fmtGb, fmtNum, fmtSpan, pct, plural } from './format.ts';
import type {
  Capabilities,
  Isolation,
  LiveWorker,
  Load,
  ReleaseRow,
  RolloutState,
  TokenRow,
  UpdatesResponse,
  WorkerRow,
  WorkerState,
  WorkerUpdateState,
  WorkersResponse,
} from './types.ts';

export type FleetState = WorkerState | 'revoked';

/** One worker as the page shows it. */
export interface FleetWorker {
  readonly id: string;
  readonly name: string;
  readonly state: FleetState;
  /** The live connection's, else the stored row's. */
  readonly caps: Capabilities;
  readonly load: Load;
  readonly row: WorkerRow;
  readonly live: LiveWorker | null;
}

export const STATE_LABEL: Readonly<Record<FleetState, string>> = {
  online: 'Online',
  offline: 'Offline',
  draining: 'Draining',
  drained: 'Drained',
  revoked: 'Revoked',
};

export const KIND_LABEL: Readonly<Record<Isolation, string>> = {
  host: 'Bare metal',
  vm: 'Virtual machine',
  container: 'Container',
};

/**
 * Revoked first wins; a worker with no live connection is offline whatever the row last said; a
 * connected one is drained, draining (the connection's flag counts too) or online.
 */
export function workerState(row: WorkerRow, live: LiveWorker | null): FleetState {
  if (row.revoked) return 'revoked';
  if (!live) return 'offline';
  if (row.state === 'drained') return 'drained';
  return live.draining || row.state === 'draining' ? 'draining' : 'online';
}

/** The enrolled workers with their live connections, revoked ones last. */
export function fleetWorkers(w: WorkersResponse): FleetWorker[] {
  const live = new Map(w.live.map((l) => [l.id, l]));
  const all = w.enrolled.map((row): FleetWorker => {
    const l = live.get(row.id) ?? null;
    return {
      id: row.id,
      name: row.name,
      state: workerState(row, l),
      caps: l?.capabilities ?? row.capabilities,
      load: l?.load ?? row.load,
      row,
      live: l,
    };
  });
  return [...all.filter((x) => x.state !== 'revoked'), ...all.filter((x) => x.state === 'revoked')];
}

/** The worker shown when none is picked: the first offline one, as it most needs the owner, else the first. */
export function defaultWorker(workers: readonly FleetWorker[]): string | null {
  return (workers.find((w) => w.state === 'offline') ?? workers[0])?.id ?? null;
}

/** "8 cores · 16 GB" */
export function sizeText(c: Capabilities): string {
  return `${plural(c.cpus, 'core')} · ${fmtGb(c.memory_mb)} GB`;
}

export type ChipLevel = 'ok' | 'warn' | 'plain';

export interface Chip {
  readonly text: string;
  readonly level: ChipLevel;
}

/** Whether agents get their own sandbox here, then the owner's labels. */
export function capChips(c: Capabilities): Chip[] {
  const sandbox: Chip =
    c.sandbox === undefined
      ? { text: 'sandboxes not reported', level: 'warn' }
      : c.sandbox.ready
        ? { text: 'agent sandboxes', level: 'ok' }
        : { text: 'no agent sandboxes', level: 'warn' };
  return [sandbox, ...c.labels.map((l): Chip => ({ text: l, level: 'plain' }))];
}

/** The newest stored release that is an update for a worker with these capabilities. */
export function newerRelease(c: Capabilities, releases: readonly ReleaseRow[]): ReleaseRow | null {
  const b = c.build;
  if (!b?.updates) return null;
  return releases.find((r) => r.target === b.target && r.build > b.build) ?? null;
}

/** What the owner has to do about a worker's version, if the controller is set up for updates. */
export function updateNeed(c: Capabilities, u: UpdatesResponse): 'manual' | 'ready' | null {
  if (!u.key) return null;
  if (!c.build?.updates) return 'manual';
  return newerRelease(c, u.releases) === null ? null : 'ready';
}

export const NEEDS_MANUAL = 'needs a manual update once';

/** `capChips`, and what is due about the worker's version. */
export function workerChips(w: FleetWorker, u: UpdatesResponse | null): Chip[] {
  const need = u === null || w.state === 'revoked' ? null : updateNeed(w.caps, u);
  const chips = capChips(w.caps);
  if (need === null) return chips;
  // Before the labels: a row shows two lines of chips, and a label is what it can do without.
  return [...chips.slice(0, 1), { text: need === 'ready' ? 'update ready' : 'manual update', level: 'warn' }, ...chips.slice(1)];
}

/** "0.1.0 · built Dec 9 11:22 · 7ca4855", with "needs a manual update once" where that holds. */
export function versionText(c: Capabilities, when: (at: number) => string): string {
  const b = c.build;
  if (!b || b.version === '') return `not reported · ${NEEDS_MANUAL}`;
  const parts = [b.version, b.build === 0 ? 'no build number' : `built ${when(b.build * 1000)}`, b.commit];
  if (!b.updates) parts.push(NEEDS_MANUAL);
  return parts.filter((t) => t !== '').join(' · ');
}

/** Why a worker cannot be updated now, or `null` when it can. */
export function updateBlocked(w: FleetWorker, u: UpdatesResponse | null): string | null {
  if (u === null) return 'The releases are not loaded yet.';
  if (!w.caps.build?.updates) return 'This worker needs a manual update once: run install-worker.sh with --release-key on it.';
  if (newerRelease(w.caps, u.releases) === null) return 'No newer signed release is stored on the controller.';
  if (u.rollout?.ended_at === null) return 'An update is under way.';
  if (!w.live) return 'The worker is offline.';
  return null;
}

/** One worker of a roll-out, in words. */
export interface UpdateRow {
  readonly id: string;
  readonly text: string;
  readonly label: string;
  /** The badge's class. */
  readonly badge: string;
}

/** What the "Worker updates" box says. */
export interface UpdatesSummary {
  readonly label: string;
  readonly badge: string;
  readonly lead: string;
  readonly rows: readonly UpdateRow[];
  /** Which workers cannot be updated from here yet; empty when all can. */
  readonly manual: string;
  /** The release "Update all" brings, and to how many workers; 0 while it cannot. */
  readonly release: ReleaseRow | null;
  readonly ready: number;
  readonly running: boolean;
  readonly stopping: boolean;
}

const ROLLOUT_LABEL: Readonly<Record<RolloutState, readonly [string, string]>> = {
  running: ['Updating', 'tb-run'],
  stopping: ['Stopping', 'tb-hold'],
  done: ['Up to date', 'tb-done'],
  stopped: ['Stopped', 'tb-hold'],
  failed: ['Failed', 'b-stopped'],
};
const UPDATE_LABEL: Readonly<Record<WorkerUpdateState, readonly [string, string]>> = {
  waiting: ['Waiting', 'tb-wait'],
  updating: ['Updating', 'tb-run'],
  done: ['Updated', 'tb-done'],
  failed: ['Failed', 'b-stopped'],
  skipped: ['Skipped', 'tb-wait'],
};

/** `null` when there is nothing to say: no release is stored and none was ever rolled out. */
export function updatesSummary(workers: readonly FleetWorker[], u: UpdatesResponse, when: (at: number) => string): UpdatesSummary | null {
  const last = u.rollout;
  if (u.releases.length === 0 && last === null) return null;
  const active = workers.filter((w) => w.state !== 'revoked');
  const manual = active.filter((w) => updateNeed(w.caps, u) === 'manual').map((w) => w.id);
  const manualText = manual.length === 0 ? '' : `${manual.join(', ')}: ${NEEDS_MANUAL}, with install-worker.sh and --release-key.`;
  const name = (r: { readonly version: string; readonly build: number }): string => `${r.version} (built ${when(r.build * 1000)})`;
  const running = last?.ended_at === null;
  // A finished one says nothing the workers' versions do not; one that failed is news until the next.
  const rows =
    last === null || last.state === 'done'
      ? []
      : last.workers.map((w): UpdateRow => ({ id: w.id, text: w.text, label: UPDATE_LABEL[w.state][0], badge: UPDATE_LABEL[w.state][1] }));
  if (last !== null && running) {
    const [label, badge] = ROLLOUT_LABEL[last.state];
    const failed = last.workers.find((w) => w.state === 'failed');
    const count = last.workers.length;
    // Up to three, half of those left after the first is one.
    const pace = count > 3 ? 'the first alone, then several at a time' : 'one at a time';
    const lead =
      last.state === 'stopping'
        ? `${failed ? `${failed.id} failed` : 'Stopping'}: no other worker starts.`
        : `${plural(count, 'worker')} to ${name(last)}${count > 1 ? `, ${pace}` : ''}. The first failure stops it.`;
    return { label, badge, lead, rows, manual: manualText, release: null, ready: 0, running, stopping: last.state === 'stopping' };
  }
  const release = u.releases.find((r) => active.some((w) => newerRelease(w.caps, [r]) !== null)) ?? null;
  const ready = release === null ? 0 : active.filter((w) => newerRelease(w.caps, [release]) !== null).length;
  const ended = last !== null && last.state !== 'done' ? `The last update, to ${name(last)}, ${last.state === 'failed' ? 'failed' : 'was stopped'}. ` : '';
  const [label, badge] = ended !== '' && last !== null ? ROLLOUT_LABEL[last.state] : ready > 0 ? ['Update ready', 'tb-hold'] : ROLLOUT_LABEL.done;
  const now = release === null ? 'No worker has a newer release waiting.' : `${name(release)} is ready for ${plural(ready, 'worker')}.`;
  return { label, badge, lead: `${ended}${now}`, rows, manual: manualText, release, ready, running, stopping: false };
}

/** The 1-minute load average as a share of the cores, or `null` before the first heartbeat. */
export function cpuPct(c: Capabilities, load: Load): number | null {
  if (load.load_avg_1m === undefined || c.cpus <= 0) return null;
  return Math.round(pct(load.load_avg_1m, c.cpus));
}

/** "11 / 16 GB" */
export function ramText(c: Capabilities, load: Load): string {
  const used = load.memory_used_mb === undefined ? '—' : fmtGb(load.memory_used_mb);
  return `${used} / ${fmtGb(c.memory_mb)} GB`;
}

/** Tool calls running of the worker's slots: "6 / 7". */
export function callsText(w: FleetWorker): string {
  const running = w.live ? (w.load.running ?? 0) : 0;
  return `${fmtCount(running)} / ${fmtCount(w.caps.slots)}`;
}

/** The line under the state: what a draining worker still runs, or when an offline one was seen. */
export function stateNote(w: FleetWorker, now: number): string {
  const running = w.load.running ?? 0;
  switch (w.state) {
    case 'draining':
      return running > 0 ? `${plural(running, 'call')} finishing` : 'finishing';
    case 'drained':
      return 'takes no new work';
    case 'offline': {
      const seen = w.row.last_seen_at;
      const note = seen === null ? 'never connected' : `seen ${fmtAgo(now - seen)}`;
      return w.row.draining ? `${note} · drain kept` : note;
    }
    case 'online':
    case 'revoked':
      return '';
  }
}

/** A row as one sentence, for screen readers. */
export function workerLabel(w: FleetWorker, now: number, u: UpdatesResponse | null = null): string {
  const cpu = cpuPct(w.caps, w.load);
  const parts = [
    `${w.id}, ${w.name}`,
    `${KIND_LABEL[w.caps.isolation]}, ${sizeText(w.caps)}`,
    workerChips(w, u)
      .map((c) => c.text)
      .join(', '),
    `${callsText(w)} calls`,
    cpu === null ? 'CPU not reported' : `CPU ${cpu}%`,
    `RAM ${ramText(w.caps, w.load)}`,
    [STATE_LABEL[w.state], stateNote(w, now)].filter((t) => t !== '').join(', '),
  ];
  return parts.join('. ');
}

/** "bare metal, virtual machines and containers" */
function kindsText(workers: readonly FleetWorker[]): string {
  const words: Readonly<Record<Isolation, readonly [string, string]>> = {
    host: ['bare metal', 'bare metal'],
    vm: ['a virtual machine', 'virtual machines'],
    container: ['a container', 'containers'],
  };
  const kinds = (['host', 'vm', 'container'] as const).flatMap((k) => {
    const n = workers.filter((w) => w.caps.isolation === k).length;
    return n === 0 ? [] : [words[k][n === 1 ? 0 : 1]];
  });
  if (kinds.length <= 1) return kinds.join('');
  return `${kinds.slice(0, -1).join(', ')} and ${kinds[kinds.length - 1] ?? ''}`;
}

/** The sentence under the page title. */
export function fleetLead(workers: readonly FleetWorker[]): string {
  const active = workers.filter((w) => w.state !== 'revoked');
  const dial = 'Workers dial out to the controller over mTLS, so no worker needs an open port.';
  if (active.length === 0) return `One controller and no workers yet. ${dial} Add one below.`;
  const all = active.length === 1 ? '' : 'all ';
  return `One controller and ${plural(active.length, 'worker')}: ${kindsText(active)}, ${all}running the same binary. ${dial}`;
}

export interface FleetTotals {
  /** Enrolled and not revoked. */
  readonly enrolled: number;
  readonly online: number;
  readonly draining: number;
  readonly running: number;
  readonly slots: number;
  readonly cpus: number;
  readonly load: number;
  readonly memUsedMb: number;
  readonly memMb: number;
}

/** What the connected workers add up to. */
export function fleetTotals(workers: readonly FleetWorker[]): FleetTotals {
  const live = workers.filter((w) => w.live !== null && w.state !== 'revoked');
  const sum = (f: (w: FleetWorker) => number): number => live.reduce((n, w) => n + f(w), 0);
  return {
    enrolled: workers.filter((w) => w.state !== 'revoked').length,
    online: live.length,
    draining: live.filter((w) => w.state === 'draining' || w.state === 'drained').length,
    running: sum((w) => w.load.running ?? 0),
    slots: sum((w) => w.caps.slots),
    cpus: sum((w) => w.caps.cpus),
    load: sum((w) => w.load.load_avg_1m ?? 0),
    memUsedMb: sum((w) => w.load.memory_used_mb ?? 0),
    memMb: sum((w) => w.caps.memory_mb),
  };
}

/** The capability report, as the worker's own check prints it. */
export function doctorText(w: FleetWorker): string {
  const c = w.caps;
  const cpu = cpuPct(c, w.load);
  const line = (k: string, v: string): string => `${k.padEnd(12)}${v}`;
  const sandbox =
    c.sandbox === undefined
      ? 'not reported: this worker predates agent sandboxes'
      : c.sandbox.ready
        ? `ready · Docker ${c.sandbox.docker} · ${c.sandbox.image}`
        : `not ready: ${c.sandbox.problem ?? 'Docker or the image is missing'}`;
  return [
    line('hostname', c.hostname),
    line('system', `${c.os} · ${c.arch}`),
    line('isolation', KIND_LABEL[c.isolation].toLowerCase()),
    line('cpus', cpu === null ? fmtCount(c.cpus) : `${fmtCount(c.cpus)} · load ${fmtNum(w.load.load_avg_1m ?? 0)} (${cpu}%)`),
    line(
      'memory',
      w.load.memory_used_mb === undefined ? `${fmtGb(c.memory_mb)} GB` : `${fmtGb(c.memory_mb)} GB · ${fmtGb(w.load.memory_used_mb)} GB in use`,
    ),
    line('disk', `${fmtGb(c.disk_free_mb)} GB free for the workspace`),
    line('sandbox', sandbox),
    line('tools', c.tools.length === 0 ? 'none' : c.tools.join(', ')),
    line('labels', c.labels.length === 0 ? 'none' : c.labels.join(', ')),
    line('slots', `${fmtCount(c.slots)} at once · ${fmtCount(w.live ? (w.load.running ?? 0) : 0)} running`),
  ].join('\n');
}

/** "6 of 7 in use", or why none is. */
export function slotsText(w: FleetWorker): string {
  if (!w.live) return `${fmtCount(w.caps.slots)}, none in use while it is away`;
  return `${fmtCount(w.load.running ?? 0)} of ${fmtCount(w.caps.slots)} in use`;
}

/** How long the connection has been up, or when the worker was last seen. */
export function connectionText(w: FleetWorker, now: number): string {
  if (w.live) return `for ${fmtElapsed(w.live.connected_secs * 1000)} · heartbeat ${fmtAgo(w.live.last_heartbeat_secs * 1000)}`;
  const seen = w.row.last_seen_at;
  return seen === null ? 'never' : `not now · last seen ${fmtAgo(now - seen)}`;
}

/** A long fingerprint, shortened for the eye: "sha256:9f2c41ad…9f2c41ad". */
export function shortFingerprint(fp: string): string {
  return fp.length <= 28 ? fp : `${fp.slice(0, 15)}…${fp.slice(-8)}`;
}

export type TokenStatus = 'usable' | 'spent' | 'expired' | 'revoked';

export function tokenStatus(t: TokenRow, now: number): TokenStatus {
  if (t.revoked) return 'revoked';
  if (t.uses >= t.max_uses) return 'spent';
  if (t.expires_at <= now) return 'expired';
  return 'usable';
}

/** The tokens that can still enroll a worker, soonest to expire first, and how many cannot. */
export function usableTokens(tokens: readonly TokenRow[], now: number): { readonly shown: TokenRow[]; readonly hidden: number } {
  const shown = tokens.filter((t) => tokenStatus(t, now) === 'usable').sort((a, b) => a.expires_at - b.expires_at);
  return { shown, hidden: tokens.length - shown.length };
}

/** "expires in 6 days" */
export function expiryText(t: TokenRow, now: number): string {
  return `expires in ${fmtSpan(t.expires_at - now)}`;
}

/** "7 of 20 used" */
export function usesText(t: TokenRow): string {
  return `${fmtCount(t.uses)} of ${fmtCount(t.max_uses)} used`;
}

export type InstallKind = 'systemd' | 'sandboxes' | 'manual';

export interface InstallTab {
  readonly kind: InstallKind;
  readonly label: string;
  readonly note: string;
}

export const INSTALL_TABS: readonly InstallTab[] = [
  {
    kind: 'systemd',
    label: 'Debian or Ubuntu',
    note: 'Copy the andaime binary, deploy/install-worker.sh and deploy/andaime-worker.service to the worker. The token goes from the controller straight into the script’s standard input, never as an argument; the script creates the andaime-worker user, installs the unit, enrolls and then deletes the token. With --release-key <file> and the two deploy/andaime-update units beside it, this page can update the worker later.',
  },
  {
    kind: 'sandboxes',
    label: 'With agent sandboxes',
    note: 'The same, plus Docker and the sandbox image, so each agent runs its commands in a container of its own. The docker group is root on that machine: give it only to a worker that runs nothing else of value.',
  },
  {
    kind: 'manual',
    label: 'By hand',
    note: 'Any machine with the binary: create a one-use token on the controller, then start the worker with it. It keeps its key and certificate in its data dir and needs the token only once.',
  },
];

/** The controller's worker address as a worker dials it: the panel's host on the worker port. */
export function controllerAddress(host: string): string {
  const name = host.trim() === '' ? '<controller>' : host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
  return `${name}:7301`;
}

/** The commands for one way of adding a worker, in lines short enough for a narrow box. */
export function installCommand(kind: InstallKind, controller: string): string {
  const create = [
    'sudo -u andaime-controller andaime \\',
    '    --config /etc/andaime/andaime.toml \\',
    '    token create --uses 1 --label <worker>',
  ];
  switch (kind) {
    case 'systemd':
    case 'sandboxes':
      return [
        `ssh <controller> ${create.join('\n')} \\`,
        '  | ssh <worker> sudo ./install-worker.sh \\',
        `    --controller ${controller}${kind === 'sandboxes' ? ' --docker' : ''}`,
      ].join('\n');
    case 'manual':
      return [
        '# on the controller',
        ...create,
        '',
        '# on the worker, with the token it printed',
        'ANDAIME_TOKEN=andaime1.… andaime --mode worker \\',
        `    --controller ${controller} \\`,
        '    --data-dir ~/.andaime-worker \\',
        '    --workspace ~/andaime-work',
      ].join('\n');
  }
}
