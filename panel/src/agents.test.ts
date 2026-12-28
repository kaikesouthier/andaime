import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEMO_OFF } from './actions.ts';
import { createAgents } from './agents.ts';
import { AGENTS, agentDetail } from './test/demo.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO } from './test/fixtures.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { AgentRow, AgentsPage } from './types.ts';
import { ROW_H, rowId } from './views/agent-list.ts';

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}, rowsInView = 14) {
  const ctx: TestContext = testContext('/agents', over);
  const page = createAgents(ctx);
  document.body.replaceChildren(page.el);
  // jsdom does no layout: give the list a height, so the virtual list renders this many rows.
  const scroller = $(page.el, '.alist');
  Object.defineProperty(scroller, 'clientHeight', { configurable: true, value: rowsInView * ROW_H });
  let top = 0;
  Object.defineProperty(scroller, 'scrollTop', {
    configurable: true,
    get: () => top,
    set: (v: number) => {
      top = v;
    },
  });
  const rows = (): HTMLElement[] => $$(scroller, '.arow').sort((a, b) => Number(a.dataset['index']) - Number(b.dataset['index']));
  const ids = (): string[] => rows().map((r) => r.dataset['key'] ?? '');
  const row = (id: string): HTMLElement => $(scroller, `#${rowId(id)}`);
  const button = (label: string): HTMLButtonElement => {
    const b = $$(page.el, 'button').find((x) => x.textContent === label);
    if (!b) throw new Error(`no button ${label}`);
    return b as HTMLButtonElement;
  };
  return { ctx, page, scroller, rows, ids, row, button };
}

const shown = (id = 'builder-17', agents: AgentsPage = AGENTS) => appState({ agents, agent: agentDetail(id), overview: DEMO });

describe('Agents page', () => {
  it('shows skeletons with the final layout while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect(isHidden($(t.page.el, '.alist-sk'))).toBe(false);
    expect(isHidden(t.scroller)).toBe(true);
    expect($(t.page.el, '.agents-sec').getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.adetail').getAttribute('aria-busy')).toBe('true');
    expect(t.ctx.watch).not.toHaveBeenCalled();
  });

  it('shows the list with counts, and watches the first paused agent without writing it in the address', () => {
    const t = setup();
    t.page.update(appState({ agents: AGENTS }));
    expect(t.ctx.watch).toHaveBeenCalledWith('builder-17');
    expect(t.ctx.setParam).not.toHaveBeenCalled();
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/^160 agents share 58 API streams and 8 workers\./);
    expect($$(t.page.el, '.pill').map((p) => visibleText(p))).toEqual(['All 160', 'Thinking 58', 'On a tool 64', 'Queued 33', 'Paused 5']);
    expect(t.ids()).toEqual(AGENTS.agents.map((a) => a.id));
    expect(visibleText(t.row('builder-17'))).toBe('builder-17 Builder Storefront paused e2e/checkout.spec.ts keeps failing w-02 builders-allowlist 412');
    expect(t.row('builder-17').getAttribute('aria-selected')).toBe('true');
    expect(t.row('overseer').getAttribute('aria-selected')).toBe('false');
    expect(t.row('builder-23').querySelector('.badge')?.className).toBe('badge b-tool');
    expect(visibleText($(t.page.el, '.tfoot'))).toBe('Showing 14 of 160 · sorted by state, then cluster');
    // The detail waits for the watched agent.
    expect($(t.page.el, '.adetail').getAttribute('aria-busy')).toBe('true');
  });

  it('shows the selected agent in detail', () => {
    const t = setup();
    t.page.update(shown());
    const d = $(t.page.el, '.adetail');
    expect(d.getAttribute('aria-busy')).toBeNull();
    expect(visibleText($(d, '.ad-title'))).toBe('builder-17 paused');
    expect(visibleText($(d, '.ad-meta'))).toBe('Builder · Storefront · worker w-02 · task T-188 · qwen-3.8-max');
    expect(visibleText($(d, '.flag'))).toMatch(/^Paused by the watchdogs, 3 of 3 votes/);
    expect($$(d, '.ad-actions button').map((b) => b.textContent)).toEqual([
      'Resume',
      'Restart from checkpoint',
      'Message',
      'Stop',
    ]);
    expect(t.button('Resume').getAttribute('aria-disabled')).toBeNull();
    expect(visibleText($(d, 'dl.status'))).toBe(
      'Goal Checkout page passes e2e/checkout.spec.ts Done Form, validation, 11 of 12 steps green Next Find why the order total differs by tax Blockers Tax rules unclear in billing contract v3 Confidence Low',
    );
    const layers = $$(d, '.layer');
    expect(layers).toHaveLength(5);
    expect(visibleText(layers[0])).toBe('1 Machine charter same for all 160 · cached 3.1k');
    expect($$(d, '.lfill').map((f) => f.style.width)).toEqual(['9.5%', '4.3%', '17.7%', '6.7%', '68.6%']);
    expect($(d, '.callbox').textContent).toBe(
      '$ pnpm playwright test e2e/checkout.spec.ts\n  11 passed, 1 failed (41.2 s)\n  ✗ order total includes VAT\n    expected 23.99, received 19.99\nexit 1 · w-02 · ' +
        $(d, '.call-tail').textContent.slice(-5),
    );
    expect($(d, '.ad-sec a').getAttribute('href')).toBe('/network');
    expect(visibleText(d)).toContain('4 today, all fixed by a retry: 2 blocked by the content filter, 1 dropped stream, 1 asked instead of acting. Nothing lost.');
  });

  it('shows only the part of the agent’s network line that is not the profile’s name', () => {
    const t = setup();
    const base = agentDetail('builder-17');
    const networkLine = (): string => {
      const sec = $$(t.page.el, '.adetail .ad-sec').find((s) => s.querySelector('h3')?.textContent === 'Network');
      return visibleText(sec?.querySelector('.ad-text'));
    };
    t.page.update(appState({ agents: AGENTS, agent: { ...base, network: 'direct', network_detail: '' }, overview: DEMO }));
    expect(networkLine()).toBe('Profile direct');
    t.page.update(
      appState({ agents: AGENTS, agent: { ...base, network: 'builders', network_detail: 'allows only pypi.org' }, overview: DEMO }),
    );
    expect(networkLine()).toBe('Profile builders · allows only pypi.org');
  });

  it('says when an agent has no status block or tool call yet', () => {
    const t = setup();
    const overseer = agentDetail('overseer');
    t.page.update(appState({ agents: AGENTS, agent: { ...overseer, status: null } }));
    t.row('overseer').click();
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('agent', 'overseer');
    expect(t.ctx.watch).toHaveBeenLastCalledWith('overseer');
    // The row opens the agent's window too, the overseer's as any other.
    expect(t.ctx.openWindow).toHaveBeenLastCalledWith('agent', 'overseer');
    const d = $(t.page.el, '.adetail');
    expect(visibleText(d)).toContain('No status block yet');
    expect(visibleText(d)).toContain('No tool call yet.');
    expect(isHidden($(d, '.callbox'))).toBe(true);
    expect(t.button('Pause').classList.contains('btn-ink')).toBe(true);
  });

  it('filters by state and searches, with an empty state', () => {
    const t = setup();
    t.page.update(shown());
    t.button('Paused 5').click();
    expect(t.ids()).toEqual(['builder-17', 'research-12', 'qa-browser-05']);
    expect(t.button('Paused 5').getAttribute('aria-pressed')).toBe('true');
    expect(t.button('All 160').getAttribute('aria-pressed')).toBe('false');
    t.button('All 160').click();
    const search = $(t.page.el, 'input[type=search]') as HTMLInputElement;
    search.value = 'w-08';
    search.dispatchEvent(new Event('input'));
    expect(t.ids()).toEqual(['auditor-03', 'auditor-07']);
    expect(visibleText($(t.page.el, '.tfoot'))).toBe('Showing 2 of 160 · sorted by state, then cluster');
    search.value = 'zzz';
    search.dispatchEvent(new Event('input'));
    expect(t.ids()).toEqual([]);
    expect(isHidden(t.scroller)).toBe(true);
    expect(visibleText($(t.page.el, '.alist-empty'))).toBe('No agent matches “zzz”.');
  });

  it('patches rows in place on a live update', () => {
    const t = setup();
    t.page.update(shown());
    const before = new Map(t.rows().map((r) => [r.dataset['key'], r]));
    const turns = $(t.row('builder-02'), '.c-t');
    const textNode = $(t.row('overseer'), '.c-doing').firstChild;
    const changed: AgentRow[] = AGENTS.agents.map((a) => (a.id === 'builder-02' ? { ...a, turns: 234, state: 'tool' } : a));
    // builder-02 moves to the end, as the controller sorts by state.
    const reordered = [...changed.filter((a) => a.id !== 'builder-02'), ...changed.filter((a) => a.id === 'builder-02')];
    t.page.update(shown('builder-17', { ...AGENTS, agents: reordered }));
    for (const r of t.rows()) expect(before.get(r.dataset['key'])).toBe(r);
    expect(t.ids().at(-1)).toBe('builder-02');
    expect($(t.row('builder-02'), '.c-t')).toBe(turns);
    expect(turns.textContent).toBe('234');
    expect(t.row('builder-02').style.transform).toBe(`translateY(${13 * ROW_H}px)`);
    expect($(t.row('overseer'), '.c-doing').firstChild).toBe(textNode);
  });

  it('leaves the page untouched when an update changes nothing it shows', () => {
    const t = setup();
    t.page.update(shown());
    const watch = new MutationObserver(() => undefined);
    watch.observe(t.page.el, { subtree: true, childList: true, attributes: true, characterData: true });
    // Another page's push re-renders with the same list, and a fresh copy of the same detail.
    t.page.update(shown());
    expect(watch.takeRecords()).toEqual([]);
    watch.disconnect();
  });

  it('measures the list for its scroll bar only when the number of rows changes', () => {
    const t = setup();
    let reads = 0;
    Object.defineProperty(t.scroller, 'offsetWidth', {
      configurable: true,
      get: () => {
        reads += 1;
        return 0;
      },
    });
    t.page.update(shown());
    const first = reads;
    expect(first).toBeGreaterThan(0);
    const busier = AGENTS.agents.map((a) => ({ ...a, turns: a.turns + 1 }));
    t.page.update(shown('builder-17', { ...AGENTS, agents: busier }));
    expect(reads).toBe(first);
    t.page.update(shown('builder-17', { ...AGENTS, agents: busier.slice(1) }));
    expect(reads).toBeGreaterThan(first);
  });

  it('renders only the rows in view of a long list', () => {
    const t = setup({}, 8);
    const many: AgentRow[] = Array.from({ length: 600 }, (_, i) => ({ ...must(AGENTS.agents[2]), id: `builder-${i}` }));
    t.page.update(appState({ agents: { ...AGENTS, agents: many } }));
    expect(t.rows().length).toBeLessThan(30);
    expect($(t.scroller, '.vlist').style.height).toBe(`${600 * ROW_H}px`);
    expect(t.row('builder-0').getAttribute('aria-setsize')).toBe('600');
  });

  it('moves through the rows with the keyboard and shows one with Enter', () => {
    const t = setup({}, 4);
    t.page.update(shown());
    t.scroller.dispatchEvent(new FocusEvent('focus'));
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(rowId('builder-17'));
    const key = (k: string): void => {
      t.scroller.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true }));
    };
    key('ArrowDown');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(rowId('builder-23'));
    expect(t.row('builder-23').classList.contains('is-active')).toBe(true);
    key('End');
    expect(t.scroller.getAttribute('aria-activedescendant')).toBe(rowId('qa-browser-05'));
    expect(t.scroller.scrollTop).toBe(14 * ROW_H - 4 * ROW_H);
    key('Home');
    key('Enter');
    expect(t.ctx.watch).toHaveBeenLastCalledWith('overseer');
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('agent', 'overseer');
  });

  it('keeps the agent from the address', () => {
    const t = setup({ search: 'agent=research-04' });
    expect(t.ctx.watch).toHaveBeenCalledWith('research-04');
    t.page.update(appState({ agents: AGENTS }));
    expect(t.ctx.watch).toHaveBeenCalledTimes(1);
    expect(t.row('research-04').getAttribute('aria-selected')).toBe('true');
  });

  it('shows errors and empty states', () => {
    const t = setup({ search: 'agent=ghost' });
    t.page.update(appState({ agents: AGENTS, detailError: 'No such agent.' }));
    expect(visibleText($(t.page.el, '.ad-msg'))).toBe('Could not load ghost: No such agent. Retry');
    t.button('Retry').click();
    expect(t.ctx.retry).toHaveBeenCalled();
    t.page.update(appState({ agentsError: 'The controller answered 500.' }));
    expect(visibleText(t.page.el)).toContain('Could not load the agents.');

    const empty = setup();
    empty.page.update(appState({ agents: { ...AGENTS, agents: [], counts: { ...AGENTS.counts, all: 0 } } }));
    expect(visibleText($(empty.page.el, '.alist-empty'))).toMatch(/^No agents yet/);
    expect(visibleText($(empty.page.el, '.ad-msg'))).toMatch(/^No agents yet/);
  });
});

describe('Agents page actions', () => {
  it('are off in the demo, with a toast', () => {
    const t = setup({ demo: true });
    t.page.update(shown());
    t.button('Resume').click();
    t.button('Restart from checkpoint').click();
    expect(t.ctx.toast).toHaveBeenCalledWith(DEMO_OFF);
    expect(t.ctx.api.agentAction).not.toHaveBeenCalled();
    t.button('Message').click();
    const d = openDialogEl();
    $(d, 'textarea').textContent = 'hi';
    ($(d, 'textarea') as HTMLTextAreaElement).value = 'hi';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    expect(t.ctx.api.messageAgent).not.toHaveBeenCalled();
    expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
  });

  it('resume, pause and restart the agent, with a toast for the outcome', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Resume').click();
    expect(t.button('Resume').getAttribute('aria-disabled')).toBe('true');
    await flush();
    expect(t.ctx.api.agentAction).toHaveBeenCalledWith('builder-17', 'resume');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('builder-17 resumed.');
    expect(t.button('Resume').getAttribute('aria-disabled')).toBeNull();

    t.row('builder-23').click();
    t.page.update(shown('builder-23'));
    t.button('Pause').click();
    await flush();
    expect(t.ctx.api.agentAction).toHaveBeenLastCalledWith('builder-23', 'pause');

    const failing = setup({ api: { agentAction: vi.fn(() => Promise.reject(new Error('boom'))) } });
    failing.page.update(shown());
    failing.button('Restart from checkpoint').click();
    await flush();
    expect(failing.ctx.toast).toHaveBeenLastCalledWith('Could not restart builder-17: boom');
  });

  it('send a message, and stop only after a confirmation', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Message').click();
    let d = openDialogEl();
    expect(visibleText($(d, 'h2'))).toBe('Message builder-17');
    ($(d, 'textarea') as HTMLTextAreaElement).value = '  check the VAT rules ';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.messageAgent).toHaveBeenCalledWith('builder-17', 'check the VAT rules');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Message sent to builder-17.');
    expect(document.querySelector('dialog')).toBeNull();

    t.button('Stop').click();
    d = openDialogEl();
    expect(t.ctx.api.agentAction).not.toHaveBeenCalled();
    expect($(d, 'button[type=submit]').className).toBe('btn btn-bad');
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.agentAction).toHaveBeenCalledWith('builder-17', 'stop');
  });

  it('keep a dialog open with the error when the change fails', async () => {
    const t = setup({ api: { messageAgent: vi.fn(() => Promise.reject(new Error('The agent is gone.'))) } });
    t.page.update(shown());
    t.button('Message').click();
    const d = openDialogEl();
    ($(d, 'textarea') as HTMLTextAreaElement).value = 'hi';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(d.open).toBe(true);
    expect(visibleText($(d, '.dlg-err'))).toBe('The agent is gone.');
    $$(d, 'button').find((b) => b.textContent === 'Cancel')?.click();
    expect(document.querySelector('dialog')).toBeNull();
  });

  it('start an agent in a cluster and show it', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('New agent').click();
    const d = openDialogEl();
    const cluster = $(d, 'select') as HTMLSelectElement;
    expect(Array.from(cluster.options, (o) => o.value)).toEqual(DEMO.clusters.map((c) => c.id));
    expect(cluster.value).toBe('store');
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.newAgent).toHaveBeenCalledWith('store');
    expect(t.ctx.watch).toHaveBeenLastCalledWith('builder-99');
    expect(t.ctx.setParam).toHaveBeenLastCalledWith('agent', 'builder-99');
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Started builder-99.');
  });

  it('pause or resume a cluster', async () => {
    const t = setup();
    t.page.update(shown());
    t.button('Pause a cluster').click();
    let d = openDialogEl();
    ($(d, 'select') as HTMLSelectElement).value = 'bill';
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(t.ctx.api.pauseCluster).toHaveBeenCalledWith('bill', true);
    expect(t.ctx.toast).toHaveBeenLastCalledWith('Billing paused.');
    t.button('Pause a cluster').click();
    d = openDialogEl();
    $$(d, 'button').find((b) => b.textContent === 'Resume')?.click();
    await flush();
    expect(t.ctx.api.pauseCluster).toHaveBeenLastCalledWith('store', false);
  });

  it('take the clusters from the agents when the overview is not loaded', () => {
    const t = setup();
    t.page.update(appState({ agents: AGENTS }));
    t.button('New agent').click();
    const options = Array.from(($(openDialogEl(), 'select') as HTMLSelectElement).options, (o) => o.textContent);
    expect(options).toEqual(['Storefront', 'Control panel', 'Provisioning', 'Billing', 'Research', 'Audit', 'Ops', 'Improve']);
  });
});
