import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEMO_OFF } from './actions.ts';
import { createTasks } from './tasks.ts';
import { AGENTS, TASKS, taskDetail } from './test/demo.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO } from './test/fixtures.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { TaskRow, TasksPage } from './types.ts';

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx: TestContext = testContext('/tasks', over);
  const page = createTasks(ctx);
  document.body.replaceChildren(page.el);
  const node = (id: string): HTMLButtonElement => $(page.el, `.gnode[data-id="${id}"]`) as HTMLButtonElement;
  const button = (label: string): HTMLButtonElement => {
    const b = $$(page.el, 'button').find((x) => x.textContent === label);
    if (!b) throw new Error(`no button ${label}`);
    return b as HTMLButtonElement;
  };
  return { ctx, page, node, button };
}

const shown = (id = 'T-188', tasks: TasksPage = TASKS) => appState({ tasks, task: taskDetail(id), overview: DEMO, agents: AGENTS });

describe('Tasks page', () => {
  it('shows skeletons while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect($(t.page.el, '.graph-sec').getAttribute('aria-busy')).toBe('true');
    expect(isHidden($(t.page.el, '.graph-sk'))).toBe(false);
    expect(isHidden($(t.page.el, '.queue-sk'))).toBe(false);
    expect(isHidden($(t.page.el, '.skel-rows'))).toBe(false);
    expect($(t.page.el, '.tdetail').getAttribute('aria-busy')).toBe('true');
  });

  it('shows the counts and watches the task that most needs the owner', () => {
    const t = setup();
    t.page.update(appState({ tasks: TASKS }));
    expect(t.ctx.watch).toHaveBeenCalledWith('T-188');
    expect(t.ctx.setParam).not.toHaveBeenCalled();
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/312 tasks: 186 done, 61 running, 18 ready, 9 at the merge gate, 38 waiting on others\.$/);
  });

  it('draws the graph, with the selected task’s edges dark and on top', () => {
    const t = setup();
    t.page.update(shown());
    expect(visibleText($(t.page.el, '#graph-h'))).toBe('Task graph · all clusters');
    expect($$(t.page.el, '.gnode')).toHaveLength(9);
    const sel = t.node('T-188');
    expect(sel.getAttribute('aria-pressed')).toBe('true');
    expect(sel.className).toBe('gnode t-hold');
    expect(t.node('T-150').className).toBe('gnode t-done');
    expect(t.node('T-171').className).toBe('gnode t-run');
    expect(t.node('T-224').className).toBe('gnode t-ready');
    expect(visibleText(sel)).toBe('T-188 · Store Checkout page');
    expect(sel.getAttribute('aria-label')).toBe('T-188 · Store Checkout page, paused, depends on T-150, T-171');
    expect(sel.style.left).toBe('238px');
    const edges = $$(t.page.el, '.gedge');
    expect(edges).toHaveLength(8);
    const on = edges.filter((e) => e.classList.contains('on'));
    expect(on).toHaveLength(4);
    expect(edges.slice(-4)).toEqual(on);
    expect($(t.page.el, '.graph-edges').getAttribute('viewBox')).toBe(`0 0 640 ${$(t.page.el, '.graph-canvas').style.height.replace('px', '')}`);
    expect($$(t.page.el, '.tlegend li').filter((li) => !isHidden(li)).map((li) => visibleText(li))).toEqual([
      'done',
      'running',
      'ready',
      'paused or sent back',
    ]);
  });

  it('shows a task on click, and keeps the nodes on a live update', () => {
    const t = setup();
    t.page.update(shown());
    const before = $$(t.page.el, '.gnode');
    t.node('T-250').click();
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('task', 'T-250');
    expect(t.ctx.watch).toHaveBeenLastCalledWith('T-250');
    expect(t.node('T-250').getAttribute('aria-pressed')).toBe('true');
    const moved: TaskRow[] = TASKS.tasks.map((x) => (x.id === 'T-250' ? { ...x, state: 'running' } : x));
    t.page.update(shown('T-250', { ...TASKS, tasks: moved }));
    expect($$(t.page.el, '.gnode')).toEqual(before);
    expect(t.node('T-250').className).toBe('gnode t-run');
  });

  it('leaves the page untouched when an update changes nothing it shows', () => {
    const t = setup();
    t.page.update(shown());
    const watch = new MutationObserver(() => undefined);
    watch.observe(t.page.el, { subtree: true, childList: true, attributes: true, characterData: true });
    t.page.update(shown('T-188', { ...TASKS, tasks: [...TASKS.tasks] }));
    expect(watch.takeRecords()).toEqual([]);
    watch.disconnect();
  });

  it('moves between nodes with the arrow keys, with one tab stop', () => {
    const t = setup();
    t.page.update(shown());
    expect($$(t.page.el, '.gnode[tabindex="0"]').map((b) => b.dataset['id'])).toEqual(['T-188']);
    t.node('T-188').focus();
    t.node('T-188').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
    const right = must(document.activeElement) as HTMLElement;
    expect(['T-250', 'T-270']).toContain(right.dataset['id']);
    expect(right.getAttribute('tabindex')).toBe('0');
    expect(t.node('T-188').getAttribute('tabindex')).toBe('-1');
    right.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }));
    expect((must(document.activeElement) as HTMLElement).dataset['id']).toBe('T-188');
    t.node('T-188').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true }));
    expect((must(document.activeElement) as HTMLElement).dataset['id']).not.toBe('T-188');
  });

  it('shows one cluster at a time in a large graph, starting with the selected task’s', () => {
    const many: TaskRow[] = Array.from({ length: 45 }, (_, i) => ({
      ...must(TASKS.tasks[0]),
      id: `T-${1000 + i}`,
      cluster: ['Billing', 'Ops', 'Storefront'][i % 3] ?? 'Ops',
      deps: i >= 3 ? [`T-${1000 + i - 3}`] : [],
    }));
    const t = setup({ search: 'task=T-1004' });
    t.page.update(appState({ tasks: { ...TASKS, tasks: many }, task: { ...taskDetail('T-188'), id: 'T-1004' } }));
    const picker = $(t.page.el, '#graph-cluster') as HTMLSelectElement;
    expect(isHidden(picker)).toBe(false);
    expect(picker.value).toBe('Ops');
    expect(Array.from(picker.options, (o) => o.textContent)).toEqual(['All clusters', 'Billing', 'Ops', 'Storefront']);
    expect($$(t.page.el, '.gnode')).toHaveLength(15);
    expect(visibleText($(t.page.el, '#graph-h'))).toBe('Task graph · Ops');
    picker.value = '';
    picker.dispatchEvent(new Event('change'));
    expect($$(t.page.el, '.gnode')).toHaveLength(45);
    expect(visibleText($(t.page.el, '#graph-h'))).toBe('Task graph · all clusters');
    // All clusters are separated into their own bands, in cluster order.
    const lanes = $$(t.page.el, '.graph-lane');
    expect(lanes.map((lane) => visibleText(must(lane.querySelector<HTMLElement>('.graph-lane-t'))))).toEqual([
      'Billing · 15',
      'Ops · 15',
      'Storefront · 15',
    ]);
    const bands = lanes.map((lane) => Number.parseFloat(lane.style.top));
    expect(bands[1]).toBeGreaterThan(bands[0] ?? 0);
    expect(bands[2]).toBeGreaterThan(bands[1] ?? 0);
    expect($$(t.page.el, '.gedge')).toHaveLength(42);

    const small = setup();
    small.page.update(shown());
    expect(isHidden($(small.page.el, '#graph-cluster'))).toBe(true);
    expect($$(small.page.el, '.graph-lane')).toHaveLength(0);
  });

  it('pans and zooms the graph canvas without picking the task it dragged from', () => {
    const t = setup();
    t.page.update(shown());
    const viewport = must(t.page.el.querySelector<HTMLElement>('.graph-viewport'));
    const canvas = must(t.page.el.querySelector<HTMLElement>('.graph-canvas'));
    const zoom = (label: string): HTMLButtonElement =>
      must(t.page.el.querySelector<HTMLButtonElement>(`.gctl[aria-label="${label}"]`));
    const pct = (): string => visibleText(must(t.page.el.querySelector<HTMLElement>('.gzoom')));

    expect(pct()).toBe('100%');
    zoom('Zoom in').click();
    expect(pct()).toBe('118%');
    expect(canvas.style.transform).toContain('scale(1.18)');
    zoom('Zoom in').click();
    zoom('Zoom out').click();
    expect(pct()).toBe('118%');
    t.page.el.querySelector<HTMLButtonElement>('.gctl-t')?.click();
    expect(pct()).toBe('100%');

    const pointer = (type: string, x: number, y: number): MouseEvent =>
      new MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX: x, clientY: y });
    const node = t.node('T-224');
    node.dispatchEvent(pointer('pointerdown', 100, 100));
    window.dispatchEvent(pointer('pointermove', 140, 125));
    expect(viewport.classList.contains('dragging')).toBe(true);
    expect(canvas.style.transform).toContain('40px');
    expect(canvas.style.transform).toContain('25px');
    window.dispatchEvent(pointer('pointerup', 140, 125));
    expect(viewport.classList.contains('dragging')).toBe(false);
    // The click that ends a drag is swallowed; the next click picks again.
    node.click();
    expect(t.ctx.setParam).not.toHaveBeenCalledWith('task', 'T-224');

    viewport.dispatchEvent(new WheelEvent('wheel', { bubbles: true, cancelable: true, deltaY: -100 }));
    expect(pct()).not.toBe('100%');
    const before = canvas.style.transform;
    viewport.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, cancelable: true, button: 0, clientX: 10, clientY: 10 }));
    window.dispatchEvent(pointer('pointermove', 20, 20));
    window.dispatchEvent(pointer('pointerup', 20, 20));
    expect(canvas.style.transform).not.toBe(before);
  });

  it('shows the next turns of the scheduler queue and why they wait', () => {
    const t = setup({ demo: true });
    t.page.update(shown());
    const q = $(t.page.el, '.queue-sec');
    expect(visibleText($(q, '.ph'))).toBe('Scheduler queue 33 turns waiting');
    expect($$(q, '.queue li').map((li) => visibleText(li))).toEqual([
      'P0 control master-build · re-plan Billing 0.4 s',
      'P1 path builder-40 · T-224 unblocks 3 1.8 s',
      'P1 path auditor-07 · T-241 contract tests 2.1 s',
      'P2 builder-52 · T-233 hosting FAQ page 3.0 s',
      'P3 improve improver-02 · mine sent-back merges 9.6 s',
    ]);
    expect($$(q, '.prio').map((p) => p.className)).toEqual(['prio p-control', 'prio p-path', 'prio p-path', 'prio p-normal', 'prio p-improve']);
    expect($(q, '.why').getAttribute('href')).toBe('/providers?demo');
    expect(visibleText($(q, '.why'))).toBe('Why waiting: request rate on bulk (6 of 12 req/s)');

    t.page.update(shown('T-188', { ...TASKS, queue: [], rate: null }));
    expect(visibleText(q)).toContain('No turns waiting');
    expect(isHidden($(q, '.why'))).toBe(true);
  });

  it('shows the merge gate with the configured checks', () => {
    const t = setup({ demo: true });
    t.page.update(shown());
    const g = $(t.page.el, '.gate-sec');
    expect($$(g, 'thead th').map((th) => th.textContent)).toEqual(['Task', 'Build', 'Unit', 'End to end', 'Contract', 'Audit lens', 'Result']);
    expect($$(g, 'thead th')[1]?.style.width).toBe('11.8%');
    const rows = $$(g, 'tbody:not(.skel-rows) tr');
    expect(rows.map((r) => visibleText(r))).toEqual([
      'T-198 File manager uploads pass pass pass pass pass Merged 14:18',
      'T-171 Plan picker pass pass pass running waiting Checking',
      'T-212 Invoice generation pass pass pass fail skipped Sent back 14:02 : Contract test billing/invoice.spec failed on the merged tree.',
      'T-203 DNS zone API queued queued queued queued queued 2nd in line',
      'T-219 Create VPS from template queued queued queued queued queued 3rd in line',
    ]);
    expect($$(must(rows[2]), 'td').map((td) => td.className)).toEqual(['ok', 'ok', 'ok', 'no', 'wait', 'no']);
    expect(visibleText($(g, '.ph'))).toBe('Merge gate 124 merged · 6 sent back today');

    // A project with its own checks: a column more, keyed rows kept.
    const first = rows[0];
    const gate = { ...TASKS.gate, columns: [...TASKS.gate.columns, 'Watchdog vote'], rows: TASKS.gate.rows.map((r) => ({ ...r, checks: [...r.checks, 'pass' as const] })) };
    t.page.update(shown('T-188', { ...TASKS, gate }));
    expect($$(g, 'thead th')).toHaveLength(8);
    expect($$(g, 'tbody:not(.skel-rows) tr')[0]).toBe(first);
    expect($$(must(first), 'td')).toHaveLength(7);

    t.page.update(shown('T-188', { ...TASKS, gate: { ...TASKS.gate, rows: [] } }));
    expect(visibleText(g)).toContain('Nothing has reached the merge gate yet.');
  });

  it('shows the selected task in detail', () => {
    const t = setup({ demo: true });
    t.page.update(shown());
    const d = $(t.page.el, '.tdetail');
    expect(visibleText($(d, '.td-head'))).toBe('T-188 · Store Checkout page Paused');
    expect($(d, '.td-head .badge').className).toBe('badge tb-hold');
    expect(visibleText($(d, 'dl'))).toBe(
      'Owner builder-17 Parent — Helpers — Contract billing.v3 /checkout Done-test e2e/checkout.spec.ts (12 steps) Files apps/web/checkout/** Lease mode serial Reads — Exclusive — Changed files — Worktree task/T-188 on w-02 Priority P1 path',
    );
    expect($$(d, '.hist li').map((li) => visibleText(li))).toEqual([
      '09:12 Created by master-build from the checkout plan',
      '09:15 Claimed by builder-17 on w-02',
      '14:09 Paused by watchdogs, 3 of 3 votes',
      '14:10 Escalated to the overseer: tax rules unclear in contract v3',
    ]);
    expect(t.button('Raise priority').getAttribute('aria-disabled')).toBe('true');
    expect($$(d, '.ad-actions button').map((b) => b.textContent)).toEqual(['Reassign', 'Split', 'Raise priority']);

    t.node('T-224').click();
    t.page.update(shown('T-224'));
    expect(visibleText($(d, 'dl'))).toContain('Owner unclaimed');
    t.node('T-171').click();
    t.page.update(shown('T-171'));
    expect(visibleText($(d, 'dl'))).toContain('Tests 9 passed, 0 failed');
    // A helper parent and a helper child are shown; a helper row lists its state and title.
    t.page.update(
      appState({
        tasks: TASKS,
        task: {
          ...taskDetail('T-171'),
          parent: 'T-150',
          helpers: [{ id: 'T-260', title: 'Staging stack', state: 'running' }],
        },
        overview: DEMO,
        agents: AGENTS,
      }),
    );
    expect(visibleText($(d, 'dl'))).toContain('Parent T-150 Helpers T-260 running — Staging stack');
  });

  it('shows errors and empty states', () => {
    const t = setup({ search: 'task=T-999' });
    t.page.update(appState({ tasks: TASKS, detailError: 'No such task.' }));
    expect(visibleText($(t.page.el, '.tdetail .ad-msg'))).toBe('Could not load T-999: No such task. Retry');
    t.page.update(appState({ tasksError: 'The controller answered 500.' }));
    expect(visibleText(t.page.el)).toContain('Could not load the tasks.');
    const empty = setup();
    empty.page.update(appState({ tasks: { ...TASKS, tasks: [], counts: { ...TASKS.counts, total: 0 } } }));
    expect(visibleText($(empty.page.el, '.graph-sec'))).toContain('No tasks yet.');
    expect(visibleText($(empty.page.el, '.tdetail'))).toContain('No tasks yet.');
  });
});

describe('Tasks page actions', () => {
  it('are off in the demo', async () => {
    const t = setup({ demo: true });
    t.page.update(shown('T-250'));
    t.node('T-250').click();
    t.button('Raise priority').click();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
    t.button('Split').click();
    const d = openDialogEl();
    ($(d, 'textarea') as HTMLTextAreaElement).value = 'by country';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.split).not.toHaveBeenCalled();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
  });

  it('raise a task one step, and not past the critical path', async () => {
    const t = setup();
    t.page.update(shown());
    t.node('T-250').click();
    t.page.update(shown('T-250'));
    t.button('Raise priority').click();
    await flush();
    expect(t.ctx.api.setPriority).toHaveBeenCalledWith('T-250', 'path');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('T-250 raised to P1 path.');
    t.node('T-188').click();
    t.page.update(shown('T-188'));
    t.button('Raise priority').click();
    expect(t.ctx.api.setPriority).toHaveBeenCalledTimes(1);
    expect(t.ctx.toast).toHaveBeenLastCalledWith('It is on the critical path already, the highest priority for a task.');
  });

  it('reassign to an agent of the task’s cluster, or any idle one', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Reassign').click();
    const d = openDialogEl();
    const agent = $(d, 'select') as HTMLSelectElement;
    expect(Array.from(agent.options, (o) => o.textContent)).toEqual(['Any idle agent', 'builder-02 · thinking', 'qa-browser-05 · paused']);
    agent.value = 'builder-02';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.reassign).toHaveBeenCalledWith('T-188', 'builder-02');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('T-188 goes to builder-02.');
  });

  it('load the agents for Reassign when the Agents page has not', async () => {
    const t = setup();
    t.page.update(appState({ tasks: TASKS, task: taskDetail('T-188') }));
    t.button('Reassign').click();
    await flush();
    expect(t.ctx.api.agents).toHaveBeenCalled();
    expect(Array.from(($(openDialogEl(), 'select') as HTMLSelectElement).options)).toHaveLength(3);
  });

  it('split a task with instructions', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Split').click();
    const d = openDialogEl();
    ($(d, 'textarea') as HTMLTextAreaElement).value = ' one task per country ';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.split).toHaveBeenCalledWith('T-188', 'one task per country');
  });

  it('add a task and show it', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Add task').click();
    const d = openDialogEl();
    const [title, testInput, deps] = $$(d, 'input') as HTMLInputElement[];
    const [description, files] = $$(d, 'textarea') as HTMLTextAreaElement[];
    if (!title || !testInput || !deps || !description || !files) throw new Error('missing fields');
    title.value = ' Refund flow ';
    description.value = 'Refunds from the panel';
    ($(d, 'select') as HTMLSelectElement).value = 'bill';
    testInput.value = 'e2e/refund.spec.ts';
    files.value = 'apps/web/refund/**\napps/api/refund/**';
    deps.value = 'T-188, T-212';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.addTask).toHaveBeenCalledWith({
      title: 'Refund flow',
      description: 'Refunds from the panel',
      cluster: 'bill',
      done_test: 'e2e/refund.spec.ts',
      files: ['apps/web/refund/**', 'apps/api/refund/**'],
      deps: ['T-188', 'T-212'],
    });
    expect(t.ctx.watch).toHaveBeenLastCalledWith('T-400');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Added T-400.');
  });

  it('report a failed change', async () => {
    const t = setup({ api: { setPriority: vi.fn(() => Promise.reject(new Error('busy'))) } });
    t.page.update(shown());
    t.node('T-250').click();
    t.page.update(shown('T-250'));
    t.button('Raise priority').click();
    await flush();
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Could not raise T-250: busy');
  });
});
