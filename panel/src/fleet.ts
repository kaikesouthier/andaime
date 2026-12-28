// The Fleet page: the controller and every worker, their updates, the selected worker in detail with
// update, drain and revoke, how to add a worker, and the enrollment tokens. The data is the
// controller's workers, tokens and releases (`GET /api/workers`, `/api/tokens` and `/api/updates`,
// then live `fleet` pushes); the selected worker is in the address (`?worker=w-02`), so a reload
// keeps it.

import { DEMO_OFF, act, dialogAct } from './actions.ts';
import { UnauthorizedError } from './api.ts';
import { openDialog } from './dialog.ts';
import { h } from './dom.ts';
import {
  controllerAddress,
  defaultWorker,
  fleetLead,
  fleetTotals,
  fleetWorkers,
  newerRelease,
  updateBlocked,
  updatesSummary,
} from './fleet-model.ts';
import type { FleetWorker } from './fleet-model.ts';
import { DEMO_NOW, fmtDate, plural } from './format.ts';
import type { Page, PageContext } from './page.ts';
import type { AppState } from './store.ts';
import type { FleetData } from './types.ts';
import { createAddWorker } from './views/add-worker.ts';
import { createErrorBanner } from './views/banners.ts';
import { createControllerStrip } from './views/controller-strip.ts';
import { createTokens } from './views/enroll-tokens.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createWorkerDetail } from './views/worker-detail.ts';
import type { WorkerButton, WorkerDetailState } from './views/worker-detail.ts';
import { createWorkerList } from './views/worker-list.ts';
import { createUpdates } from './views/worker-updates.ts';
import type { UpdatesButton } from './views/worker-updates.ts';

const NO_WORKERS = 'No workers yet. Add one below: it dials out to the controller, so it needs no open port.';

export function createFleet(ctx: PageContext): Page {
  let state: AppState | null = null;
  let selected = ctx.params.get('worker');
  const busy = new Set<WorkerButton | UpdatesButton>();
  const now = (): number => (ctx.demo ? DEMO_NOW : ctx.now());
  /** The fleet data the workers were worked out from, so a render without a push reuses them. */
  let merged: { readonly from: FleetData; readonly workers: FleetWorker[] } | null = null;

  const header = createLeadHeader('Fleet', ctx.demo);
  const addBtn = h('button', { class: 'btn btn-ink', type: 'button' }, 'Add worker');
  const tokensBtn = h('button', { class: 'btn', type: 'button' }, 'Enrollment tokens');
  header.right.append(addBtn, tokensBtn);
  const errorBanner = createErrorBanner('Could not load the fleet.', ctx.retry);
  const strip = createControllerStrip();
  const updates = createUpdates((b) => {
    onUpdates(b);
  });

  const pick = (id: string): void => {
    selected = id;
    ctx.setParam('worker', id);
    render();
  };
  const list = createWorkerList((id) => {
    pick(id);
    ctx.openWindow('worker', id);
  });
  const detail = createWorkerDetail(
    (b) => {
      onAction(b);
    },
    {
      allowed: () => ctx.can('controller.manage'),
      reason: () => ctx.deny('controller.manage'),
      describedBy: 'ro-note',
    },
  );

  const copy = (text: string): void => {
    const clip = (navigator as Partial<Navigator>).clipboard;
    const byHand = 'Could not copy: select the commands and copy them by hand.';
    if (!clip) {
      ctx.toast(byHand);
      return;
    }
    clip.writeText(text).then(
      () => {
        ctx.toast('Copied the commands.');
      },
      () => {
        ctx.toast(byHand);
      },
    );
  };
  const add = createAddWorker(controllerAddress(document.location.hostname), copy);
  const tokens = createTokens(ctx.href('/settings'));
  const el = h(
    'div',
    { class: 'page page-fleet' },
    header.el,
    errorBanner.el,
    strip.el,
    updates.el,
    h('div', { class: 'row' }, list.el, detail.el),
    h('div', { class: 'row' }, add.el, h('div', { class: 'fl-col' }, tokens.el)),
  );

  const jump = (target: HTMLElement): void => {
    target.focus();
  };
  addBtn.addEventListener('click', () => {
    jump(add.el);
  });
  tokensBtn.addEventListener('click', () => {
    jump(tokens.el);
  });

  const workers = (s: AppState): FleetWorker[] | null => {
    if (!s.fleet) return null;
    if (merged?.from !== s.fleet) merged = { from: s.fleet, workers: fleetWorkers(s.fleet.workers) };
    return merged.workers;
  };

  const tokenLabel = (s: AppState, w: FleetWorker): string | null => {
    const t = s.fleet?.tokens.find((x) => x.id === w.row.token_id);
    return t ? t.label || t.id : null;
  };

  const when = (t: number): string => fmtDate(t, new Date(now()), ctx.demo);
  const summary = (s: AppState, rows: readonly FleetWorker[] | null): ReturnType<typeof updatesSummary> =>
    s.fleet && rows ? updatesSummary(rows, s.fleet.updates, when) : null;

  const detailState = (s: AppState, rows: readonly FleetWorker[] | null): WorkerDetailState => {
    if (!rows) return s.fleetError === null ? { kind: 'loading' } : { kind: 'empty', text: 'The fleet could not load.' };
    if (rows.length === 0) return { kind: 'empty', text: NO_WORKERS };
    const w = rows.find((x) => x.id === selected);
    if (!w) return { kind: 'empty', text: `There is no worker ${selected ?? ''} in this fleet.` };
    return { kind: 'ok', worker: w, now: now(), token: tokenLabel(s, w), when, noUpdate: updateBlocked(w, s.fleet?.updates ?? null) };
  };

  function render(): void {
    if (!state) return;
    const s = state;
    const rows = workers(s);
    if (selected === null && rows) selected = defaultWorker(rows);
    const at = now();
    errorBanner.update(s.fleetError);
    header.setLead(rows ? fleetLead(rows) : '', rows === null);
    strip.update(s.overview?.controller ?? null, rows ? fleetTotals(rows) : null);
    updates.update(summary(s, rows), busy, ctx.can('controller.manage') ? null : ctx.deny('controller.manage'));
    list.update(rows, selected, at, s.fleet?.updates ?? null);
    detail.update(detailState(s, rows), busy);
    tokens.update(s.fleet?.tokens ?? null, at);
  }

  const shown = (): FleetWorker | null => (state ? (workers(state)?.find((w) => w.id === selected) ?? null) : null);

  const run = (b: WorkerButton | UpdatesButton, call: () => Promise<unknown>, done: string, failed: string): void => {
    busy.add(b);
    render();
    void act(ctx, call, done, failed).finally(() => {
      busy.delete(b);
      render();
    });
  };

  /** Asks first, as an update restarts workers. */
  const askUpdate = (title: string, text: string, label: string, id: string | null): void => {
    openDialog(document, {
      title,
      text,
      submit: {
        label,
        kind: 'ink',
        run: () =>
          dialogAct(ctx, async () => {
            await ctx.api.updateWorkers(id);
            return 'The update starts.';
          }),
      },
    });
  };

  function onUpdates(b: UpdatesButton): void {
    if (!state || busy.has(b)) return;
    if (!ctx.can('controller.manage')) {
      ctx.toast(ctx.deny('controller.manage'));
      return;
    }
    const s = summary(state, workers(state));
    if (b === 'stop') {
      if (!s || s.stopping) return;
      run(b, () => ctx.api.stopUpdate(), 'No other worker starts.', 'Could not stop the update');
      return;
    }
    if (!s?.release) return;
    askUpdate(
      `Update ${plural(s.ready, 'worker')} to ${s.release.version}?`,
      'One worker goes first. If the version works there, the others follow, several at a time: at least half stay at work. Each finishes its calls, its agents move to other workers, and it restarts with the new version. If one does not come back, its update is undone, and no other worker starts.',
      'Update all',
      null,
    );
  }

  /** The worker looks at its checkouts now, and what is wrong with them is listed. */
  function check(id: string): void {
    if (ctx.demo) {
      ctx.toast(DEMO_OFF);
      return;
    }
    busy.add('check');
    render();
    ctx.api
      .checkWorker(id)
      .then(
        (problems) => {
          if (problems.length === 0) {
            ctx.toast(`${id}: its workspace and its checkouts are in order.`);
            return;
          }
          openDialog(document, {
            title: `${id} has ${plural(problems.length, 'problem')}`,
            text: 'What its check found in its workspace.',
            fields: [h('ul', { class: 'wd-problems' }, problems.map((p) => h('li', null, p)))],
            submit: { label: 'Close', kind: 'ink', run: () => Promise.resolve() },
          });
        },
        (e: unknown) => {
          if (!(e instanceof UnauthorizedError)) ctx.toast(`Could not check ${id}: ${e instanceof Error ? e.message : String(e)}`);
        },
      )
      .finally(() => {
        busy.delete('check');
        render();
      });
  }

  function onAction(b: WorkerButton): void {
    const w = shown();
    if (!w || busy.has(b)) return;
    const id = w.id;
    if (!ctx.can('controller.manage')) {
      ctx.toast(ctx.deny('controller.manage'));
      return;
    }
    if (w.state === 'revoked') return;
    if (b === 'update') {
      const u = state?.fleet?.updates ?? null;
      const blocked = updateBlocked(w, u);
      if (blocked !== null) {
        ctx.toast(blocked);
        return;
      }
      const release = u && newerRelease(w.caps, u.releases);
      askUpdate(
        `Update ${id} to ${release?.version ?? 'the newest release'}?`,
        'It finishes its calls, its agents move to other workers, and it restarts with the new version. If that does not come back, it is undone.',
        'Update',
        id,
      );
      return;
    }
    if (b === 'check') {
      check(id);
      return;
    }
    if (b === 'drain') {
      const on = !w.row.draining;
      run(b, () => ctx.api.drainWorker(id, on), on ? `${id} drains: its agents go on elsewhere.` : `${id} takes work again.`, `Could not ${on ? 'drain' : 'end the drain of'} ${id}`);
      return;
    }
    openDialog(document, {
      title: `Revoke ${id}?`,
      text: `Its connection is dropped now and its certificate is refused from then on. Calls it is running fail, and may have run in part. To use ${w.name} again, enroll it anew with a new token.`,
      submit: {
        label: 'Revoke worker',
        kind: 'bad',
        run: () =>
          dialogAct(ctx, async () => {
            await ctx.api.revokeWorker(id);
            return `${id} revoked.`;
          }),
      },
    });
  }

  return {
    el,
    heading: header.heading,
    update(next) {
      state = next;
      render();
    },
    destroy() {
      list.destroy();
    },
  };
}
