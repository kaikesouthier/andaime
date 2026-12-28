import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEMO_OFF } from './actions.ts';
import { ApiError } from './api.ts';
import { createFleet } from './fleet.ts';
import { FLEET } from './test/demo.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO } from './test/fixtures.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { FleetData, Rollout, WorkerRow } from './types.ts';
import { WORKER_ROW_H, workerRowId } from './views/worker-list.ts';

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

function setup(over: Parameters<typeof testContext>[1] = {}, rowsInView = 10) {
  const ctx: TestContext = testContext('/fleet', over);
  const page = createFleet(ctx);
  document.body.replaceChildren(page.el);
  // jsdom does no layout: give the list a height, so the virtual list renders this many rows.
  const scroller = $(page.el, '.wlist');
  Object.defineProperty(scroller, 'clientHeight', { configurable: true, value: rowsInView * WORKER_ROW_H });
  let top = 0;
  Object.defineProperty(scroller, 'scrollTop', {
    configurable: true,
    get: () => top,
    set: (v: number) => {
      top = v;
    },
  });
  const rows = (): HTMLElement[] => $$(scroller, '.wrow').sort((a, b) => Number(a.dataset['index']) - Number(b.dataset['index']));
  const ids = (): string[] => rows().map((r) => r.dataset['key'] ?? '');
  const row = (id: string): HTMLElement => $(scroller, `#${workerRowId(id)}`);
  const button = (label: string): HTMLButtonElement => {
    const b = $$(page.el, 'button').find((x) => x.textContent === label);
    if (!b) throw new Error(`no button ${label}`);
    return b as HTMLButtonElement;
  };
  const key = (k: string, target: HTMLElement = scroller): void => {
    target.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true }));
  };
  return { ctx, page, scroller, rows, ids, row, button, key, detail: $(page.el, '.wdetail') };
}

const loaded = (fleet: FleetData = FLEET) => appState({ fleet, overview: DEMO });

/** The demo fleet with one worker's row changed, and its connection dropped when `away`. */
function changed(id: string, patch: Partial<WorkerRow>, away = false): FleetData {
  return {
    ...FLEET,
    workers: {
      enrolled: FLEET.workers.enrolled.map((w) => (w.id === id ? { ...w, ...patch } : w)),
      live: away ? FLEET.workers.live.filter((w) => w.id !== id) : FLEET.workers.live,
    },
  };
}

describe('Fleet page', () => {
  it('shows skeletons with the final layout while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect(isHidden($(t.page.el, '.wlist-sk'))).toBe(false);
    expect(isHidden(t.scroller)).toBe(true);
    expect($(t.page.el, '.workers-sec').getAttribute('aria-busy')).toBe('true');
    expect(t.detail.getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.cstrip').getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.tokens').getAttribute('aria-busy')).toBe('true');
    expect(t.button('Drain').getAttribute('aria-disabled')).toBe('true');
    // How to add a worker needs no data.
    expect(visibleText($(t.page.el, '.addw pre'))).toContain('install-worker.sh');
  });

  it('lists the workers with their kind, capabilities, calls, CPU, RAM and state', () => {
    const t = setup();
    t.page.update(loaded());
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/^One controller and 8 workers: bare metal, virtual machines and containers/);
    expect(t.ids()).toEqual(['w-01', 'w-02', 'w-03', 'w-04', 'w-05', 'w-06', 'w-07', 'w-08']);
    expect(visibleText(t.row('w-02'))).toBe('w-02 0.1.0 pve-02 Virtual machine 8 cores · 16 GB agent sandboxes update ready browser eu-residential 6 / 7 64% 11 / 16 GB Online');
    expect(visibleText(t.row('w-04'))).toContain('Draining 3 calls finishing');
    expect(t.row('w-04').querySelector('.wst')?.className).toBe('wst ws-draining');
    expect(t.row('w-05').querySelector('.cap')?.className).toBe('cap cap-warn');
    expect(t.row('w-02').getAttribute('aria-label')).toMatch(/^w-02, pve-02\. Virtual machine, 8 cores · 16 GB\./);
    expect(t.row('w-02').getAttribute('aria-setsize')).toBe('8');
    expect(visibleText($(t.page.el, '.workers-sec .tfoot'))).toBe('8 workers');
    expect($(t.page.el, '.workers-sec').getAttribute('aria-busy')).toBeNull();
  });

  it('sums up the controller and the fleet in the strip', () => {
    const t = setup();
    t.page.update(appState({ fleet: FLEET }));
    const strip = $(t.page.el, '.cstrip');
    // The controller waits for the overview; the fleet's totals are there.
    expect(strip.getAttribute('aria-busy')).toBe('true');
    t.page.update(loaded());
    expect(strip.getAttribute('aria-busy')).toBeNull();
    expect($$(strip, '.cs-item').map((i) => visibleText(i))).toEqual([
      'Controller andaime 0.1.0 4 cores · 8 GB · healthy',
      'Workers online 8 of 8',
      'Tool calls running 50 of 67 slots',
      'Worker memory in use 99 / 168 GB',
      'Database SQLite tasks, results and keys',
    ]);
    expect($$(strip, '.fill').map((f) => f.style.width)).toEqual(['100%', '75%', '59%']);
    t.page.update(loaded(changed('w-03', {}, true)));
    expect(visibleText($$(strip, '.cs-item')[1])).toBe('Workers online 7 of 8');
    expect($$(strip, '.fill')[0]?.classList.contains('is-warn')).toBe(true);
  });

  it('shows the first worker in detail, or the first offline one, without writing it in the address', () => {
    const t = setup();
    t.page.update(loaded());
    expect(t.row('w-01').getAttribute('aria-selected')).toBe('true');
    expect(visibleText($(t.detail, 'h2'))).toBe('w-01');
    expect(t.ctx.setParam).not.toHaveBeenCalled();

    const away = setup({ demo: true });
    away.page.update(loaded(changed('w-06', { last_seen_at: 1_797_603_000_000 }, true)));
    expect(visibleText($(away.detail, 'h2'))).toBe('w-06');
    expect(visibleText($(away.detail, '.badge'))).toBe('Offline');
    expect(visibleText(away.row('w-06'))).toContain('Offline seen 12 min ago');
  });

  it("opens a worker's window when its row is chosen", () => {
    const t = setup();
    t.page.update(loaded());
    expect(t.ctx.openWindow).not.toHaveBeenCalled();
    t.row('w-03').click();
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('worker', 'w-03');
    expect(t.ctx.openWindow).toHaveBeenLastCalledWith('worker', 'w-03');
  });

  it('shows the worker in the address, with its report, slots and connection', () => {
    const t = setup({ demo: true, search: 'worker=w-05' });
    t.page.update(loaded());
    expect(visibleText($(t.detail, '.wd-title'))).toBe('w-05 Container Online');
    expect(visibleText($(t.detail, '.ad-meta'))).toBe('compose-05 · compose-05.lan · linux x86_64');
    expect(visibleText($(t.detail, '.flag'))).toMatch(/^No agent sandboxes: Docker is not reachable from inside this container/);
    expect(visibleText($(t.detail, '.wd-doctor'))).toContain('isolation container');
    // One line per key, in the order of the report.
    expect(Array.from($(t.detail, '.wd-doctor').children, (el) => el.textContent.split(' ')[0])).toEqual([
      'hostname',
      'system',
      'isolation',
      'cpus',
      'memory',
      'disk',
      'sandbox',
      'tools',
      'labels',
      'slots',
    ]);
    expect($(t.detail, '.wd-doctor').getAttribute('aria-label')).toBe('What w-05 reported');
    expect(visibleText($(t.detail, '.wd-slots strong'))).toBe('Machine slots: 3 of 3 in use');
    expect(visibleText($(t.detail, 'dl'))).toMatch(/^Version 0\.1\.0 · built Dec 11 12:00 · 7ca4855 · needs a manual update once Connected for 14h 6m · heartbeat just now Address 10\.40\.0\.15:51228 Enrolled Dec 12 11:22 with token compose-lab Certificate sha256:e6b2d904…e6b2d904$/);
    expect($(t.detail, 'dd.mono[title]').getAttribute('title')).toBe(must(FLEET.workers.enrolled[4]).cert_fingerprint);
    expect(t.button('Drain').getAttribute('aria-disabled')).toBeNull();
    expect(t.button('Check workspace').getAttribute('aria-disabled')).toBeNull();
  });

  it('picks a worker by click or keyboard, and writes it in the address', () => {
    const t = setup();
    t.page.update(loaded());
    t.row('w-03').click();
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('worker', 'w-03');
    expect(visibleText($(t.detail, 'h2'))).toBe('w-03');
    t.scroller.dispatchEvent(new FocusEvent('focus'));
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(workerRowId('w-03'));
    t.key('ArrowDown');
    t.key('ArrowDown');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(workerRowId('w-05'));
    expect(t.row('w-05').classList.contains('is-active')).toBe(true);
    t.key('Enter');
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('worker', 'w-05');
    t.key('End');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(workerRowId('w-08'));
    t.key('Home');
    t.key('ArrowUp');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(workerRowId('w-01'));
    t.key('PageDown');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(workerRowId('w-08'));
    t.key('PageUp');
    t.key(' ');
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('worker', 'w-01');
    t.key('x');
    expect(t.ctx.setParam).toHaveBeenCalledTimes(3);
  });

  it('renders only the rows in view of a large fleet, patching them on a push', () => {
    const many: FleetData = {
      ...FLEET,
      workers: {
        enrolled: Array.from({ length: 400 }, (_x, i) => ({ ...must(FLEET.workers.enrolled[1]), id: `w-${String(i).padStart(3, '0')}` })),
        live: [],
      },
    };
    const t = setup({}, 10);
    t.page.update(loaded(many));
    expect(t.rows().length).toBeLessThan(30);
    const first = t.row('w-000');
    t.page.update(loaded({ ...many, tokens: [] }));
    expect(t.row('w-000')).toBe(first);
    expect(visibleText($(t.page.el, '.workers-sec .tfoot'))).toBe('400 workers');
  });

  it('drains a worker and ends its drain, and the buttons wait for the answer', async () => {
    const t = setup({ search: 'worker=w-02' });
    t.page.update(loaded());
    t.button('Drain').click();
    expect(t.ctx.api.drainWorker).toHaveBeenCalledWith('w-02', true);
    expect(t.button('Drain').getAttribute('aria-disabled')).toBe('true');
    t.button('Drain').click();
    expect(t.ctx.api.drainWorker).toHaveBeenCalledTimes(1);
    await flush();
    expect(t.ctx.toast).toHaveBeenCalledWith('w-02 drains: its agents go on elsewhere.');
    expect(t.button('Drain').getAttribute('aria-disabled')).toBeNull();

    const d = setup({ search: 'worker=w-04' });
    d.page.update(loaded());
    d.button('End drain').click();
    expect(d.ctx.api.drainWorker).toHaveBeenCalledWith('w-04', false);
    await flush();
    expect(d.ctx.toast).toHaveBeenCalledWith('w-04 takes work again.');
  });

  it('says why a drain failed', async () => {
    const t = setup({ search: 'worker=w-02', api: { drainWorker: vi.fn(() => Promise.reject(new Error('the worker is gone'))) } });
    t.page.update(loaded());
    t.button('Drain').click();
    await flush();
    expect(t.ctx.toast).toHaveBeenCalledWith('Could not drain w-02: the worker is gone');
  });

  it('revokes a worker only after a confirmation', async () => {
    const t = setup({ search: 'worker=w-03' });
    t.page.update(loaded());
    t.button('Revoke').click();
    const d = openDialogEl();
    expect(visibleText($(d, 'h2'))).toBe('Revoke w-03?');
    expect(visibleText(d)).toContain('To use pve-03 again, enroll it anew with a new token.');
    expect(t.ctx.api.revokeWorker).not.toHaveBeenCalled();
    must($$(d, 'button').find((b) => b.textContent === 'Revoke worker')).click();
    await flush();
    expect(t.ctx.api.revokeWorker).toHaveBeenCalledWith('w-03');
    expect(t.ctx.toast).toHaveBeenCalledWith('w-03 revoked.');
  });

  it('keeps a revoked worker listed last, with its actions off', () => {
    const t = setup({ search: 'worker=w-02' });
    t.page.update(loaded(changed('w-02', { revoked: true }, true)));
    expect(t.ids().at(-1)).toBe('w-02');
    expect(t.row('w-02').classList.contains('is-revoked')).toBe(true);
    expect(visibleText($(t.detail, '.flag'))).toMatch(/^Revoked: its certificate is refused/);
    for (const label of ['Update', 'Drain', 'Check workspace', 'Revoke']) expect(t.button(label).getAttribute('aria-disabled')).toBe('true');
    t.button('Drain').click();
    t.button('Revoke').click();
    expect(t.ctx.api.drainWorker).not.toHaveBeenCalled();
    expect(document.querySelector('dialog[open]')).toBeNull();
    expect(visibleText($(t.page.el, '.workers-sec .tfoot'))).toBe('7 workers · 1 revoked, listed last');
  });

  it('refuses changes in the demo', async () => {
    const t = setup({ demo: true, search: 'worker=w-02' });
    t.page.update(loaded());
    t.button('Drain').click();
    await flush();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
    expect(t.ctx.api.drainWorker).not.toHaveBeenCalled();
    t.button('Revoke').click();
    must($$(openDialogEl(), 'button').find((b) => b.textContent === 'Revoke worker')).click();
    await flush();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
    expect(t.ctx.api.revokeWorker).not.toHaveBeenCalled();
    t.button('Check workspace').click();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
    expect(t.ctx.api.checkWorker).not.toHaveBeenCalled();
  });

  it('checks a worker’s workspace, once at a time, and lists what is wrong', async () => {
    const t = setup({ search: 'worker=w-02' });
    t.page.update(loaded());
    t.button('Check workspace').click();
    expect(t.button('Check workspace').getAttribute('aria-disabled')).toBe('true');
    t.button('Check workspace').click();
    await flush();
    expect(t.ctx.api.checkWorker.mock.calls).toEqual([['w-02']]);
    expect(t.ctx.toast).toHaveBeenLastCalledWith('w-02: its workspace and its checkouts are in order.');
    expect(t.button('Check workspace').getAttribute('aria-disabled')).toBeNull();

    t.ctx.api.checkWorker.mockResolvedValueOnce(['agents/builder-17/T-188: no usable git directory', 'agents/builder-09/T-201: no usable git directory']);
    t.button('Check workspace').click();
    await flush();
    const d = openDialogEl();
    expect(visibleText($(d, 'h2'))).toBe('w-02 has 2 problems');
    expect($$(d, '.wd-problems li').map((li) => li.textContent)).toEqual(['agents/builder-17/T-188: no usable git directory', 'agents/builder-09/T-201: no usable git directory']);
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();

    t.ctx.api.checkWorker.mockRejectedValueOnce(new ApiError('the worker is not connected', 409));
    t.button('Check workspace').click();
    await flush();
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Could not check w-02: the worker is not connected');
  });

  it('times the sample fleet from the sample run’s clock', () => {
    const t = setup({ demo: true, search: 'worker=w-02' });
    t.page.update(loaded(changed('w-02', {}, true)));
    expect(visibleText($(t.detail, 'dl'))).toMatch(/ Connected not now · last seen just now/);
    expect(visibleText($(t.detail, 'dl'))).toContain('Enrolled Dec 9 11:22 with token proxmox-autoscale');
  });

  const card = (page: HTMLElement): HTMLElement => must($$(page, '.panel').find((p) => p.getAttribute('aria-labelledby') === 'updates-h'));
  const rolling = (rollout: Partial<Rollout>, workers: Rollout['workers']): FleetData => ({
    ...FLEET,
    updates: {
      ...FLEET.updates,
      rollout: { id: '000001', state: 'running', version: '0.1.0', commit: '68313bb', build: 1_797_580_800, sha256: 'ab', started_at: 1, ended_at: null, workers, ...rollout },
    },
  });

  it('updates every worker a newer release is ready for, after a confirmation', async () => {
    const t = setup();
    t.page.update(loaded());
    const box = card(t.page.el);
    expect(visibleText(box)).toMatch(/^Worker updates Update ready 0\.1\.0 \(built .+\) is ready for 6 workers\. w-05: needs a manual update once, with install-worker\.sh/);
    expect(visibleText(t.row('w-05'))).toContain('manual update');
    expect(visibleText(t.row('w-01'))).not.toContain('update');
    t.button('Update all').click();
    const d = openDialogEl();
    expect(visibleText($(d, 'h2'))).toBe('Update 6 workers to 0.1.0?');
    expect(t.ctx.api.updateWorkers).not.toHaveBeenCalled();
    must($$(d, 'button').find((b) => b.textContent === 'Update all')).click();
    await flush();
    expect(t.ctx.api.updateWorkers).toHaveBeenCalledWith(null);
    expect(t.ctx.toast).toHaveBeenCalledWith('The update starts.');
  });

  it('updates one worker, and says why another cannot be', async () => {
    const t = setup({ search: 'worker=w-02' });
    t.page.update(loaded());
    t.button('Update').click();
    const d = openDialogEl();
    expect(visibleText($(d, 'h2'))).toBe('Update w-02 to 0.1.0?');
    must($$(d, 'button').find((b) => b.textContent === 'Update')).click();
    await flush();
    expect(t.ctx.api.updateWorkers).toHaveBeenCalledWith('w-02');

    for (const [id, why] of [
      ['w-01', 'No newer signed release is stored on the controller.'],
      ['w-05', 'This worker needs a manual update once: run install-worker.sh with --release-key on it.'],
    ] as const) {
      const off = setup({ search: `worker=${id}` });
      off.page.update(loaded());
      expect(off.button('Update').getAttribute('aria-disabled')).toBe('true');
      expect(off.button('Update').getAttribute('title')).toBe(why);
      off.button('Update').click();
      expect(off.ctx.toast).toHaveBeenLastCalledWith(why);
      expect(document.querySelector('dialog[open]')).toBeNull();
    }
  });

  it('follows an update worker by worker, and stops it', async () => {
    const t = setup({ search: 'worker=w-03' });
    const workers = [
      { id: 'w-02', state: 'updating', text: 'Downloading: 12 of 98 MB' },
      { id: 'w-03', state: 'waiting', text: 'Waits for its turn' },
    ] as const;
    t.page.update(loaded(rolling({}, workers)));
    const box = card(t.page.el);
    expect($$(box, '.upd').map((r) => visibleText(r))).toEqual(['w-02 Downloading: 12 of 98 MB Updating', 'w-03 Waits for its turn Waiting']);
    expect(isHidden(t.button('Update all'))).toBe(true);
    expect(t.button('Update').getAttribute('title')).toBe('An update is under way.');
    t.button('Stop the update').click();
    await flush();
    expect(t.ctx.api.stopUpdate).toHaveBeenCalledTimes(1);
    t.page.update(loaded(rolling({ state: 'stopping' }, workers)));
    expect(t.button('Stop the update').getAttribute('aria-disabled')).toBe('true');
    t.button('Stop the update').click();
    expect(t.ctx.api.stopUpdate).toHaveBeenCalledTimes(1);

    // An ended one that went well leaves nothing to read.
    t.page.update(loaded(rolling({ state: 'done', ended_at: 2 }, workers)));
    expect($$(box, '.upd')).toEqual([]);
    expect(isHidden(t.button('Stop the update'))).toBe(true);
  });

  it('shows why an update failed, with the worker’s words as text', () => {
    const t = setup();
    const text = 'The new version was undone: <img src=x onerror=alert(1)>';
    t.page.update(loaded(rolling({ state: 'failed', ended_at: 2 }, [{ id: 'w-02', state: 'failed', text }])));
    const box = card(t.page.el);
    expect(visibleText(box)).toMatch(/^Worker updates Failed The last update, to 0\.1\.0 \(built .+\), failed\. .+ is ready for 6 workers\./);
    expect($(box, '.upd-t').textContent).toBe(text);
    expect(box.querySelector('img')).toBeNull();
    expect(isHidden(t.button('Update all'))).toBe(false);
  });

  it('hides the updates while the controller holds no release, and asks for no manual update', () => {
    const t = setup();
    t.page.update(loaded({ ...FLEET, updates: { key: false, releases: [], rollout: null } }));
    expect(isHidden(card(t.page.el))).toBe(true);
    expect(visibleText($(t.page.el, '.wlist'))).not.toContain('update');
  });

  it('says when there is no worker, or no such worker', () => {
    const t = setup();
    t.page.update(loaded({ workers: { enrolled: [], live: [] }, tokens: [], updates: { key: false, releases: [], rollout: null } }));
    expect(isHidden($(t.page.el, '.wlist-empty'))).toBe(false);
    expect(visibleText(t.detail)).toBe('No workers yet. Add one below: it dials out to the controller, so it needs no open port.');
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/no workers yet/);

    const gone = setup({ search: 'worker=w-99' });
    gone.page.update(loaded());
    expect(visibleText(gone.detail)).toBe('There is no worker w-99 in this fleet.');
  });

  it('shows the error banner with Retry when the fleet cannot load', () => {
    const t = setup();
    t.page.update(appState({ fleetError: 'The controller answered 500.' }));
    expect(visibleText($(t.page.el, '.alert'))).toBe('Could not load the fleet. The controller answered 500. Retry');
    expect(visibleText(t.detail)).toBe('The fleet could not load.');
    $(t.page.el, '.alert button').click();
    expect(t.ctx.retry).toHaveBeenCalled();
  });

  it('lists the usable tokens, counts the rest, and says where new ones come from', () => {
    const t = setup({ demo: true });
    t.page.update(appState());
    const tokens = $(t.page.el, '.tokens');
    const listed = (): HTMLElement[] => $$(tokens, '.tok').filter((x) => !isHidden(x));
    expect(listed().map((x) => x.textContent)).toEqual(['a token label0 of 0 usedexpires in 0 days', 'a token label0 of 0 usedexpires in 0 days']);
    t.page.update(loaded());
    expect(listed().map((x) => visibleText(x))).toEqual([
      'compose-lab 2 of 5 used expires in 6 days',
      'proxmox-autoscale 7 of 20 used expires in 29 days',
    ]);
    expect(visibleText($(tokens, 'p.note:not([hidden])'))).toBe('1 token spent, expired or revoked. andaime token list shows them all.');
    const make = $(tokens, '.ph a') as HTMLAnchorElement;
    expect(make.textContent).toBe('Make one in Settings');
    expect(make.getAttribute('href')).toBe(t.ctx.href('/settings'));
    const many = Array.from({ length: 15 }, (_x, i) => ({ ...must(FLEET.tokens[0]), id: `t-${i}`, label: '' }));
    t.page.update(loaded({ ...FLEET, tokens: many }));
    expect(listed()).toHaveLength(12);
    expect(visibleText(listed()[0])).toMatch(/^t-0 /);
    expect(visibleText($(tokens, 'p.note:not([hidden])'))).toBe('3 more usable tokens not listed. andaime token list shows them all.');
    t.page.update(loaded({ ...FLEET, tokens: [] }));
    expect(visibleText($(tokens, 'p.note:not([hidden])'))).toBe('No usable token: every one is spent, expired or revoked.');
  });

  it('switches the install commands by tab, with the arrow keys too, and copies them', async () => {
    const writeText = vi.fn(() => Promise.resolve());
    vi.stubGlobal('navigator', { clipboard: { writeText } });
    const t = setup();
    t.page.update(loaded());
    const tabs = $$(t.page.el, '[role=tab]');
    expect(tabs.map((x) => [x.textContent, x.getAttribute('aria-selected'), x.getAttribute('tabindex')])).toEqual([
      ['Debian or Ubuntu', 'true', '0'],
      ['With agent sandboxes', 'false', '-1'],
      ['By hand', 'false', '-1'],
    ]);
    const panel = $(t.page.el, '[role=tabpanel]');
    expect(panel.getAttribute('aria-labelledby')).toBe(must(tabs[0]).id);
    must(tabs[1]).click();
    expect(visibleText($(panel, 'pre'))).toMatch(/--docker$/);
    t.key('ArrowRight', $(t.page.el, '[role=tablist]'));
    expect(document.activeElement).toBe(tabs[2]);
    expect(visibleText($(panel, 'pre'))).toContain('ANDAIME_TOKEN=');
    t.key('ArrowRight', $(t.page.el, '[role=tablist]'));
    expect(document.activeElement).toBe(tabs[0]);
    t.key('ArrowLeft', $(t.page.el, '[role=tablist]'));
    t.key('Home', $(t.page.el, '[role=tablist]'));
    t.key('End', $(t.page.el, '[role=tablist]'));
    t.key('Tab', $(t.page.el, '[role=tablist]'));
    expect(must(tabs[2]).getAttribute('aria-selected')).toBe('true');
    t.button('Copy').click();
    expect(writeText).toHaveBeenCalledWith(expect.stringContaining('--controller localhost:7301 \\'));
    await flush();
    expect(t.ctx.toast).toHaveBeenCalledWith('Copied the commands.');
  });

  it('says to copy by hand when the clipboard is not there or refuses', async () => {
    vi.stubGlobal('navigator', {});
    const t = setup();
    t.page.update(loaded());
    t.button('Copy').click();
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Could not copy: select the commands and copy them by hand.');
    vi.stubGlobal('navigator', { clipboard: { writeText: () => Promise.reject(new Error('denied')) } });
    t.button('Copy').click();
    await flush();
    expect(t.ctx.toast).toHaveBeenCalledTimes(2);
  });

  it('moves the focus to adding a worker and to the tokens from the header', () => {
    const t = setup();
    t.page.update(loaded());
    t.button('Add worker').click();
    expect(document.activeElement).toBe($(t.page.el, '#add'));
    t.button('Enrollment tokens').click();
    expect(document.activeElement).toBe($(t.page.el, '#tokens'));
  });
});
