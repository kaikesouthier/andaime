import { describe, expect, it } from 'vitest';
import {
  INSTALL_TABS,
  callsText,
  capChips,
  connectionText,
  controllerAddress,
  cpuPct,
  defaultWorker,
  doctorText,
  expiryText,
  fleetLead,
  fleetTotals,
  fleetWorkers,
  installCommand,
  ramText,
  shortFingerprint,
  sizeText,
  slotsText,
  stateNote,
  newerRelease,
  tokenStatus,
  updateBlocked,
  updateNeed,
  updatesSummary,
  usableTokens,
  usesText,
  versionText,
  workerLabel,
  workerState,
} from './fleet-model.ts';
import type { FleetWorker } from './fleet-model.ts';
import { DEMO_NOW } from './format.ts';
import { FLEET } from './test/demo.ts';
import { must } from './test/page.ts';
import type { BuildInfo, Capabilities, LiveWorker, TokenRow, WorkerRow, WorkerUpdateState, WorkersResponse } from './types.ts';

const NOW = DEMO_NOW;
const row = (id: string): WorkerRow => must(FLEET.workers.enrolled.find((w) => w.id === id), id);
const live = (id: string): LiveWorker => must(FLEET.workers.live.find((w) => w.id === id), id);
const worker = (id: string, workers: WorkersResponse = FLEET.workers): FleetWorker => must(fleetWorkers(workers).find((w) => w.id === id), id);
/** The demo fleet with `id` gone from the live connections, its row changed by `patch`. */
function away(id: string, patch: Partial<WorkerRow> = {}): WorkersResponse {
  return {
    enrolled: FLEET.workers.enrolled.map((w) => (w.id === id ? { ...w, ...patch } : w)),
    live: FLEET.workers.live.filter((w) => w.id !== id),
  };
}
/** Capabilities as a worker older than sandboxes sends them. */
const noSandbox = (c: Capabilities): Capabilities => Object.fromEntries(Object.entries(c).filter(([k]) => k !== 'sandbox')) as unknown as Capabilities;
const token = (patch: Partial<TokenRow>): TokenRow => ({
  id: 't1',
  label: 'lab',
  created_at: NOW - 1000,
  expires_at: NOW + 86_400_000,
  max_uses: 2,
  uses: 0,
  revoked: false,
  ...patch,
});

describe('updates', () => {
  const when = (t: number): string => new Date(t).toISOString().slice(0, 10);
  const u = FLEET.updates;
  const release = must(u.releases[0]);
  const withBuild = (patch: Partial<BuildInfo>): Capabilities => ({ ...worker('w-02').caps, build: { ...must(worker('w-02').caps.build), ...patch } });

  it('are the newest release for the worker’s own target', () => {
    const caps = worker('w-02').caps;
    const older = { ...release, build: release.build - 1, sha256: 'older' };
    const arm = { ...release, build: release.build + 1, target: 'aarch64-unknown-linux-gnu' };
    expect(newerRelease(caps, [arm, release, older])).toBe(release);
    expect(newerRelease(withBuild({ build: release.build }), [release])).toBeNull();
    expect(newerRelease(withBuild({ updates: false }), [release])).toBeNull();
  });

  it('need a manual step once where the machine is not set up, if the controller is', () => {
    expect(updateNeed(worker('w-02').caps, u)).toBe('ready');
    expect(updateNeed(worker('w-05').caps, u)).toBe('manual');
    expect(updateNeed(worker('w-05').caps, { ...u, key: false })).toBeNull();
    expect(updateNeed(worker('w-01').caps, u)).toBeNull();
    expect(updateBlocked({ ...worker('w-02'), live: null }, u)).toBe('The worker is offline.');
    expect(updateBlocked(worker('w-02'), null)).toBe('The releases are not loaded yet.');
    expect(updateBlocked(worker('w-02'), u)).toBeNull();
  });

  it('show the version with its build', () => {
    expect(versionText(withBuild({ build: 1_797_580_800 }), when)).toBe('0.1.0 · built 2026-12-18 · 7ca4855');
    expect(versionText(withBuild({ build: 0, updates: false }), when)).toBe('0.1.0 · no build number · 7ca4855 · needs a manual update once');
    expect(versionText(withBuild({ version: '' }), when)).toBe('not reported · needs a manual update once');
  });

  it('are summed up for the box', () => {
    const all = fleetWorkers(FLEET.workers);
    expect(updatesSummary(all, u, when)).toMatchObject({ label: 'Update ready', ready: 6, release, running: false });
    const current = updatesSummary(all.filter((w) => w.id === 'w-01'), u, when);
    expect(current).toMatchObject({ label: 'Up to date', lead: 'No worker has a newer release waiting.', ready: 0, manual: '' });
    expect(updatesSummary(all, { key: true, releases: [], rollout: null }, when)).toBeNull();
  });

  it('say how many go at a time, and why no other starts', () => {
    const lead = (state: 'running' | 'stopping', states: readonly WorkerUpdateState[]): string | undefined => {
      const workers = states.map((s, i) => ({ id: `w-0${i + 1}`, state: s, text: '' }));
      const rollout = { id: '000001', state, version: '0.1.0', commit: 'ab', build: 1_797_580_800, sha256: 'ab', started_at: 1, ended_at: null, workers };
      return updatesSummary([], { ...u, rollout }, when)?.lead;
    };
    const to = 'to 0.1.0 (built 2026-12-18)';
    expect(lead('running', ['updating'])).toBe(`1 worker ${to}. The first failure stops it.`);
    expect(lead('running', ['done', 'updating', 'waiting'])).toBe(`3 workers ${to}, one at a time. The first failure stops it.`);
    expect(lead('running', ['done', 'updating', 'updating', 'waiting'])).toBe(`4 workers ${to}, the first alone, then several at a time. The first failure stops it.`);
    expect(lead('stopping', ['updating', 'skipped'])).toBe('Stopping: no other worker starts.');
    expect(lead('stopping', ['done', 'updating', 'failed', 'skipped'])).toBe('w-03 failed: no other worker starts.');
  });
});

describe('worker state', () => {
  it('is revoked first, offline without a connection, else as recorded', () => {
    expect(workerState({ ...row('w-02'), revoked: true }, live('w-02'))).toBe('revoked');
    expect(workerState(row('w-02'), null)).toBe('offline');
    expect(workerState({ ...row('w-02'), state: 'offline' }, live('w-02'))).toBe('online');
    expect(workerState(row('w-04'), live('w-04'))).toBe('draining');
    expect(workerState({ ...row('w-02'), state: 'drained' }, live('w-02'))).toBe('drained');
    // A drain the connection already carries counts before the row catches up.
    expect(workerState(row('w-02'), { ...live('w-02'), draining: true })).toBe('draining');
  });

  it('merges each row with its connection, whose report is the freshest, revoked ones last', () => {
    const fresh = { ...live('w-03'), load: { running: 1, load_avg_1m: 0.5, memory_used_mb: 2048 } };
    const ws = fleetWorkers({
      enrolled: FLEET.workers.enrolled.map((w) => (w.id === 'w-01' ? { ...w, revoked: true } : w)),
      live: FLEET.workers.live.map((w) => (w.id === 'w-03' ? fresh : w)),
    });
    expect(ws.map((w) => w.id)).toEqual(['w-02', 'w-03', 'w-04', 'w-05', 'w-06', 'w-07', 'w-08', 'w-01']);
    expect(ws.find((w) => w.id === 'w-03')?.load).toBe(fresh.load);
    expect(worker('w-02', away('w-02')).load).toBe(row('w-02').load);
  });

  it('shows the first offline worker when none is picked, else the first', () => {
    expect(defaultWorker(fleetWorkers(FLEET.workers))).toBe('w-01');
    expect(defaultWorker(fleetWorkers(away('w-06')))).toBe('w-06');
    expect(defaultWorker([])).toBeNull();
  });
});

describe('a worker’s row', () => {
  it('names its size, its sandbox and its labels', () => {
    const w = worker('w-02');
    expect(sizeText(w.caps)).toBe('8 cores · 16 GB');
    expect(capChips(w.caps)).toEqual([
      { text: 'agent sandboxes', level: 'ok' },
      { text: 'browser', level: 'plain' },
      { text: 'eu-residential', level: 'plain' },
    ]);
    expect(capChips(worker('w-05').caps)[0]).toEqual({ text: 'no agent sandboxes', level: 'warn' });
    expect(capChips(noSandbox(w.caps))).toEqual([
      { text: 'sandboxes not reported', level: 'warn' },
      { text: 'browser', level: 'plain' },
      { text: 'eu-residential', level: 'plain' },
    ]);
  });

  it('gives the CPU as load over cores, RAM in use and calls of slots', () => {
    const w = worker('w-02');
    expect(cpuPct(w.caps, w.load)).toBe(64);
    expect(cpuPct(w.caps, {})).toBeNull();
    expect(cpuPct({ ...w.caps, cpus: 0 }, w.load)).toBeNull();
    expect(ramText(w.caps, w.load)).toBe('11 / 16 GB');
    expect(ramText(w.caps, {})).toBe('— / 16 GB');
    expect(callsText(w)).toBe('6 / 7');
    // Away, it runs nothing, whatever its last heartbeat said.
    expect(callsText(worker('w-02', away('w-02')))).toBe('0 / 7');
  });

  it('notes what a draining worker finishes and when an offline one was seen', () => {
    expect(stateNote(worker('w-04'), NOW)).toBe('3 calls finishing');
    expect(stateNote({ ...worker('w-04'), load: {} }, NOW)).toBe('finishing');
    expect(stateNote({ ...worker('w-02'), state: 'drained' }, NOW)).toBe('takes no new work');
    expect(stateNote(worker('w-02', away('w-02', { last_seen_at: NOW - 180_000 })), NOW)).toBe('seen 3 min ago');
    expect(stateNote(worker('w-04', away('w-04', { last_seen_at: NOW - 5000 })), NOW)).toBe('seen just now · drain kept');
    expect(stateNote(worker('w-02', away('w-02', { last_seen_at: null })), NOW)).toBe('never connected');
    expect(stateNote(worker('w-02'), NOW)).toBe('');
  });

  it('reads as one sentence', () => {
    expect(workerLabel(worker('w-04'), NOW)).toBe(
      'w-04, pve-04. Virtual machine, 8 cores · 16 GB. agent sandboxes. 3 / 7 calls. CPU 23%. RAM 6 / 16 GB. Draining, 3 calls finishing',
    );
    expect(workerLabel({ ...worker('w-02'), load: {} }, NOW)).toContain('CPU not reported');
  });
});

describe('the fleet', () => {
  it('describes the fleet under the title', () => {
    expect(fleetLead(fleetWorkers(FLEET.workers))).toBe(
      'One controller and 8 workers: bare metal, virtual machines and containers, all running the same binary. Workers dial out to the controller over mTLS, so no worker needs an open port.',
    );
    const one = { enrolled: [row('w-05')], live: [live('w-05')] };
    expect(fleetLead(fleetWorkers(one))).toMatch(/^One controller and 1 worker: a container, running the same binary\./);
    const two = { enrolled: [row('w-01'), row('w-05')], live: [] };
    expect(fleetLead(fleetWorkers(two))).toMatch(/^One controller and 2 workers: bare metal and a container, all running/);
    expect(fleetLead([])).toBe('One controller and no workers yet. Workers dial out to the controller over mTLS, so no worker needs an open port. Add one below.');
  });

  it('adds up the connected workers, counting enrolled ones apart', () => {
    expect(fleetTotals(fleetWorkers(FLEET.workers))).toEqual({
      enrolled: 8,
      online: 8,
      draining: 1,
      running: 50,
      slots: 67,
      cpus: 76,
      load: 44.4,
      memUsedMb: 101_786,
      memMb: 172_032,
    });
    const t = fleetTotals(fleetWorkers(away('w-01', { revoked: true })));
    expect([t.enrolled, t.online, t.slots]).toEqual([7, 7, 45]);
  });
});

describe('the selected worker', () => {
  it('prints its report as the worker’s own check does', () => {
    expect(doctorText(worker('w-02')).split('\n')).toEqual([
      'hostname    pve-02.lan',
      'system      linux · x86_64',
      'isolation   virtual machine',
      'cpus        8 · load 5.1 (64%)',
      'memory      16 GB · 11 GB in use',
      'disk        61 GB free for the workspace',
      'sandbox     ready · Docker 27.3.1 · andaime-sandbox:0.1.0',
      'tools       shell, read, write, edit, glob, grep, repo',
      'labels      browser, eu-residential',
      'slots       7 at once · 6 running',
    ]);
    const w5 = doctorText(worker('w-05'));
    expect(w5).toContain('sandbox     not ready: Docker is not reachable from inside this container');
    const bare = { ...worker('w-04', away('w-04')), load: {}, caps: { ...worker('w-04').caps, labels: [], tools: [] } };
    const lines = doctorText({ ...bare, caps: noSandbox(bare.caps) }).split('\n');
    expect(lines).toContain('cpus        8');
    expect(lines).toContain('memory      16 GB');
    expect(lines).toContain('sandbox     not reported: this worker predates agent sandboxes');
    expect(lines).toContain('tools       none');
    expect(lines).toContain('labels      none');
    expect(lines).toContain('slots       7 at once · 0 running');
  });

  it('says how many slots are in use, and how long it has been connected', () => {
    expect(slotsText(worker('w-02'))).toBe('6 of 7 in use');
    expect(slotsText(worker('w-02', away('w-02')))).toBe('7, none in use while it is away');
    expect(connectionText(worker('w-01'), NOW)).toBe('for 14h 9m · heartbeat just now');
    expect(connectionText(worker('w-02', away('w-02', { last_seen_at: NOW - 600_000 })), NOW)).toBe('not now · last seen 10 min ago');
    expect(connectionText(worker('w-02', away('w-02', { last_seen_at: null })), NOW)).toBe('never');
  });

  it('shortens a long fingerprint', () => {
    expect(shortFingerprint(row('w-02').cert_fingerprint)).toBe('sha256:3b7e0c12…3b7e0c12');
    expect(shortFingerprint('sha256:abc')).toBe('sha256:abc');
  });
});

describe('enrollment tokens', () => {
  it('knows which tokens can still enroll a worker', () => {
    expect(tokenStatus(token({}), NOW)).toBe('usable');
    expect(tokenStatus(token({ revoked: true, uses: 2 }), NOW)).toBe('revoked');
    expect(tokenStatus(token({ uses: 2 }), NOW)).toBe('spent');
    expect(tokenStatus(token({ expires_at: NOW }), NOW)).toBe('expired');
  });

  it('lists the usable ones, soonest to expire first, and counts the rest', () => {
    const { shown, hidden } = usableTokens(FLEET.tokens, NOW);
    expect(shown.map((t) => t.label)).toEqual(['compose-lab', 'proxmox-autoscale']);
    expect(hidden).toBe(1);
    const first = must(shown[0]);
    expect(usesText(first)).toBe('2 of 5 used');
    expect(expiryText(first, NOW)).toBe('expires in 6 days');
    expect(expiryText(token({ expires_at: NOW + 3 * 3_600_000 }), NOW)).toBe('expires in 3 h');
  });
});

describe('adding a worker', () => {
  it('dials the panel’s host on the worker port', () => {
    expect(controllerAddress('ctl.lan')).toBe('ctl.lan:7301');
    expect(controllerAddress('10.0.0.5')).toBe('10.0.0.5:7301');
    expect(controllerAddress('fd00::5')).toBe('[fd00::5]:7301');
    expect(controllerAddress('[fd00::5]')).toBe('[fd00::5]:7301');
    expect(controllerAddress('')).toBe('<controller>:7301');
  });

  it('pipes a one-use token into the install script, never as an argument', () => {
    expect(INSTALL_TABS.map((t) => t.kind)).toEqual(['systemd', 'sandboxes', 'manual']);
    const plain = installCommand('systemd', 'ctl.lan:7301');
    expect(plain.split('\n')).toEqual([
      'ssh <controller> sudo -u andaime-controller andaime \\',
      '    --config /etc/andaime/andaime.toml \\',
      '    token create --uses 1 --label <worker> \\',
      '  | ssh <worker> sudo ./install-worker.sh \\',
      '    --controller ctl.lan:7301',
    ]);
    expect(installCommand('sandboxes', 'ctl.lan:7301')).toMatch(/--controller ctl\.lan:7301 --docker$/);
    const manual = installCommand('manual', 'ctl.lan:7301');
    expect(manual).toContain('ANDAIME_TOKEN=andaime1.… andaime --mode worker \\\n    --controller ctl.lan:7301 \\');
    expect(manual).toContain('--data-dir ~/.andaime-worker \\\n    --workspace ~/andaime-work');
    // Every line fits a box 56 characters wide.
    for (const t of INSTALL_TABS) for (const line of installCommand(t.kind, 'ctl.lan:7301').split('\n')) expect(line.length).toBeLessThanOrEqual(56);
  });
});
