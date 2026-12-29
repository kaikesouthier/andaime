import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Api } from './api.ts';
import { pickCluster } from './overview.ts';
import type { AppState } from './store.ts';
import { fakeApi, projectSummary } from './test/api.ts';
import { DEMO, NOW, REAL, withChanges } from './test/fixtures.ts';
import { endPages, setup, state, text } from './test/overview.ts';
import { flush } from './test/page.ts';

afterEach(endPages);

describe('Overview page', () => {
  it('shows a skeleton with the final layout before the first data', () => {
    const { page, $, $$ } = setup();
    page.update(state(null));
    expect(page.el.getAttribute('aria-busy')).toBe('true');
    expect($$('.card')).toHaveLength(6);
    expect($$('.phases li')).toHaveLength(4);
    expect($$('.nr')).toHaveLength(0);
    expect($('.mesh-svg').getAttribute('aria-label')).toBe('The mesh: loading');
    expect($('.chips').children).toHaveLength(0);
    expect($$('.hdr-r button').map((b) => [text(b), b.hasAttribute('hidden')])).toEqual([
      ['', true],
      ['', true],
      ['Pause run', false],
    ]);
    expect($('.hdr-r .btn').getAttribute('aria-disabled')).toBe('true');
  });

  it('renders the sample run as the mockup', () => {
    const { page, $, $$ } = setup({ demo: true });
    page.update(state(DEMO));
    expect(page.el.hasAttribute('aria-busy')).toBe(false);
    expect(text($('.hdr-t'))).toBe('OverviewSample data');
    expect(text($('.ov-now'))).toBe('BuildingPicking a plan opens the checkout with that plan in it');
    expect($('.ov-now').className).toBe('ov-now is-go');
    expect($$('.ov-pill').map(text)).toEqual(['2 things need you', 'Limit right now: request rate']);
    // The mesh is the stage, under it the three cards, and the rest is folded.
    expect($$('.page > *').filter((e) => !e.hasAttribute('hidden')).map((e) => e.className)).toEqual(['hdr', 'mesh', 'ov-row', 'ov-more']);
    expect($$('.ov-row > :not([hidden]) h2').map(text)).toEqual(['What works', 'Needs you']);
    expect($('.ov-more').hasAttribute('open')).toBe(false);
    expect($$('.phases li').map(text)).toEqual(['✓ Discover (done)', 'Build', 'Harden', 'Run and improve']);
    expect(text($('.phases [aria-current="step"]'))).toBe('Build');
    expect(text($('.timer'))).toBe('Run time: 14h 22m');
    expect($$('.card').map((c) => text(c.querySelector('.card-v') ?? undefined))).toEqual([
      '58 / 64',
      '160',
      '412 / 538',
      '9 waiting',
      '341 turns/min',
      '8 online',
    ]);
    expect($$('.card-d').map(text)).toEqual([
      'bulk 55/60 · control lane 3/4',
      '58 thinking · 64 on tools · 33 queued · 5 paused',
      '+38 in the last hour',
      '124 merged today · 6 sent back today',
      '2.1 M tokens/min · 81% prompt-cache hits',
      '1 draining · 31 machine slots free',
    ]);
    expect($('.card-d.up').textContent).toBe('+38 in the last hour');
    expect(text($('.banner'))).toContain('Limit right now: request rate.');
    expect($('.banner a').getAttribute('href')).toBe('/providers?demo');
    // The sample run's mesh: its 154 cluster agents, simulated.
    expect($$('.nr')).toHaveLength(154);
    expect($('.mesh-svg').getAttribute('aria-label')).toMatch(/^The mesh: 154 agents in 9 clusters, /);
    expect($$('.chip').map(text)).toEqual([
      'Research · 18',
      'Storefront · 26',
      'Control panel · 24',
      'Provisioning · 22',
      'Billing · 16',
      'Audit · 18',
      'Ops · 12',
      'Improve · 10',
      'Architecture · 8',
    ]);
    expect($$('.chip[aria-pressed="true"]')).toEqual([]);
    expect($('[aria-label="Selected cluster"]').hasAttribute('hidden')).toBe(true);
    expect($$('.dq')).toHaveLength(1);
    expect(text($('.dq-t'))).toBe('M0 is done. Go on into M1?');
    expect($$('.dq-o .btn').map(text)).toEqual(['Go on into M1, recommended', 'Stop at M0', 'Pause the run']);
    expect($$('.ov-att > .att-list > .att').map((li) => text(li.querySelector('strong') ?? undefined))).toEqual([
      'Profile eu-residential failed its health check',
      "Spend is past today's target",
    ]);
    expect(text($('.machine summary'))).toBe('Handled by the machine (3)');
    expect($('.chart svg').getAttribute('aria-label')).toBe('Tests passing rose from 0 at hour 3 to 412 at hour 14');
    expect($('.chart polyline').getAttribute('points')).toMatch(/^40,150 75\.7,150 .* 540,47\.4$/);
    expect($$('.rv li').map((li) => text(li.querySelector('time') ?? undefined))).toEqual(['14:15', '14:00', '13:45', '13:30']);
  });

  it('remembers that the details are open', () => {
    const first = setup();
    first.page.update(state(DEMO));
    const more = first.$('.ov-more') as HTMLDetailsElement;
    const list = first.$('.outcomes');
    const scrolled = vi.fn();
    list.scrollIntoView = scrolled;
    Array.from(first.$$('button')).find((b) => b.textContent === 'See all 3')?.dispatchEvent(new MouseEvent('click'));
    expect(more.open).toBe(true);
    expect(scrolled).toHaveBeenCalledTimes(1);
    more.dispatchEvent(new Event('toggle'));
    expect((setup().$('.ov-more') as HTMLDetailsElement).open).toBe(true);
    more.open = false;
    more.dispatchEvent(new Event('toggle'));
    expect((setup().$('.ov-more') as HTMLDetailsElement).open).toBe(false);
  });

  it('leads from the top to what needs the owner', () => {
    const { page, $ } = setup();
    page.update(state(DEMO));
    $('.ov-pill').dispatchEvent(new MouseEvent('click'));
    expect(document.activeElement).toBe($('.dq-o .btn'));
    page.update(state(withChanges(DEMO, { attention: [], limit: null, desk: { decisions: [], statuses: [], machine: 0, machine_items: [] } })));
    expect(Array.from(page.el.querySelectorAll('.ov-pill')).every((b) => b.hasAttribute('hidden'))).toBe(true);
    expect(text($('.ov-att .empty'))).toBe('Nothing needs you right now.');
  });

  it('patches live updates in place: same nodes, only changed text and attributes', async () => {
    const { page, $, $$ } = setup();
    page.update(state(DEMO));
    // The project's own numbers and findings are asked for and come a moment later.
    await flush();
    const before = $$('*');
    const firstDot = $('.m-neurons').firstElementChild;
    const records: MutationRecord[] = [];
    const observer = new MutationObserver((r) => records.push(...r));
    observer.observe(page.el, { subtree: true, childList: true, attributes: true, characterData: true });

    // Same data again: nothing at all is touched.
    page.update(state(DEMO));
    await Promise.resolve();
    expect(records).toEqual([]);

    // New numbers, one more agent thinking in Ops, one more test passing.
    const next = withChanges(DEMO, {
      agents: { ...DEMO.agents, total: 161, thinking: 59 },
      tests: { ...DEMO.tests, passing: 413 },
      elapsed_ms: DEMO.elapsed_ms + 60_000,
      clusters: DEMO.clusters.map((c) => (c.id === 'ops' ? { ...c, n: 13, t: 6 } : c)),
    });
    page.update(state(next));
    await Promise.resolve();
    observer.disconnect();

    // Every element is still the same node, in the page; the only new ones are Ops' new neuron:
    // its group with its two circles, and its two links.
    const after = $$('*');
    expect(before.every((el) => el.isConnected)).toBe(true);
    const added = after.filter((el) => !before.includes(el));
    expect(added.map((el) => el.tagName).sort()).toEqual(['circle', 'circle', 'g', 'line', 'line']);
    expect(added.find((el) => el.tagName === 'g')?.getAttribute('class')).toBe('nr n-t');
    expect($('.m-neurons').firstElementChild).toBe(firstDot);

    // Text changed by rewriting text nodes, not by replacing elements.
    const elementsMoved = records.filter(
      (r) => r.type === 'childList' && [...r.addedNodes, ...r.removedNodes].some((n) => n instanceof Element),
    );
    // Appended: the neuron, and a link in each of the two link layers.
    expect(elementsMoved).toHaveLength(3);
    expect(records.some((r) => r.type === 'characterData')).toBe(true);
    expect(text($$('.card-v')[1])).toBe('161');
    expect(text($$('.card-v')[2])).toBe('413 / 538');
    expect(text($('.timer'))).toBe('Run time: 14h 23m');
    expect($$('.chip').map(text)).toContain('Ops · 13');
  });

  it('switches clusters with the chips, keeping the mesh’s nodes', () => {
    const { page, $, $$ } = setup();
    page.update(state(DEMO));
    const dots = $$('.nr');
    const chips = $$('.chip');
    const billing = chips.find((c) => text(c).startsWith('Billing'));
    if (!(billing instanceof HTMLButtonElement)) throw new Error('no Billing chip');
    billing.click();
    expect(billing.getAttribute('aria-pressed')).toBe('true');
    expect($$('.chip[aria-pressed="true"]')).toHaveLength(1);
    expect(text($('[aria-label="Selected cluster"] h2'))).toBe('Billing');
    expect($$('.nr')).toEqual(dots);
    expect($$('.chip')).toEqual(chips);
    // The choice survives live updates.
    page.update(state(withChanges(DEMO, { elapsed_ms: 1 })));
    expect(text($('[aria-label="Selected cluster"] h2'))).toBe('Billing');
    // Picked again, it goes.
    billing.click();
    expect($('[aria-label="Selected cluster"]').hasAttribute('hidden')).toBe(true);
    expect($$('.chip[aria-pressed="true"]')).toHaveLength(0);
  });

  it('counts idle and stopped agents and labels the gate counts as today’s', () => {
    const { page, $, $$ } = setup();
    const o = withChanges(DEMO, {
      agents: { total: 163, thinking: 58, tools: 64, queued: 33, paused: 5 },
      gate: { waiting: 3, merged: 12, sent_back: 1 },
      clusters: DEMO.clusters.map((c, i) => (i === 1 ? { ...c, n: 28 } : c)),
      limit: null,
    });
    page.update(state(o));
    expect(text($$('.card-d')[1])).toBe('58 thinking · 64 on tools · 33 queued · 5 paused · 3 idle/stopped');
    expect(text($$('.card-d')[3])).toBe('12 merged today · 1 sent back today');
    ($$('.chip')[1] as HTMLButtonElement).click();
    expect(text($('.sel-counts'))).toBe('9 thinking · 12 on tools · 5 queued · 0 paused · 2 idle/stopped');
  });

  it('shows empty states for a young real run', () => {
    const { page, $, $$ } = setup();
    page.update(state(REAL));
    expect($('.banner').hasAttribute('hidden')).toBe(true);
    expect(text($$('.card-d')[0])).toBe('no provider configured yet');
    expect(text($$('.card-d')[2])).toBe('no done-tests defined yet');
    expect($$('.att')).toHaveLength(1);
    expect($('.att strong').getAttribute('title')).toBe('14:50');
    expect($('.chart-empty').hasAttribute('hidden')).toBe(false);
    expect($('.rv').hasAttribute('hidden')).toBe(true);
    expect(text($('.reviews .empty'))).toContain('No reviews yet');
    expect(text($('.ov-now'))).toBe('QuietNo agent is at work');
  });

  it('shows the error banner with Retry, and hides it once data comes', () => {
    const { page, ctx, $ } = setup();
    page.update(state(null, { error: 'Could not reach the controller.' }));
    const alert = $('[role="alert"]');
    expect(alert.hasAttribute('hidden')).toBe(false);
    expect(text(alert)).toContain('Could not reach the controller.');
    alert.querySelector('button')?.click();
    expect(ctx.retry).toHaveBeenCalledTimes(1);
    page.update(state(DEMO));
    expect(alert.hasAttribute('hidden')).toBe(true);
  });

  it('pauses the run and shows the new state until the live data confirms it', async () => {
    const { page, pause: pauseApi, ctx } = setup();
    page.update(state(REAL));
    const pause = Array.from(page.el.querySelectorAll('button')).find((b) => b.textContent === 'Pause run');
    if (!pause) throw new Error('no pause button');
    pause.click();
    expect(pause.getAttribute('aria-disabled')).toBe('true');
    await vi.waitFor(() => {
      expect(pause.textContent).toBe('Resume run');
    });
    expect(pauseApi).toHaveBeenCalledWith(true);
    expect(ctx.toast).toHaveBeenCalledWith('Run paused.');
    expect(pause.hasAttribute('aria-disabled')).toBe(false);
    // A push computed before the pause still says "running": the button keeps the new state.
    page.update(state(withChanges(REAL, { elapsed_ms: REAL.elapsed_ms + 1 })));
    expect(pause.textContent).toBe('Resume run');
  });

  it('starts a project that was made and not started, in place of a run to pause', async () => {
    const startProject = vi.fn<Api['startProject']>(() => Promise.resolve());
    const { page, ctx } = setup({ project: 'tea', projectName: 'Tea', api: fakeApi({ startProject }) });
    const made: AppState = { ...state(REAL), selectedProject: 'tea', projects: [projectSummary('tea', 'Tea', { status: 'created' })] };
    page.update(made);
    const start = Array.from(page.el.querySelectorAll('button')).find((b) => b.textContent === 'Start project');
    if (!start) throw new Error('no start button');
    expect(page.el.querySelector('.ov-now')?.textContent).toContain('Not started');
    start.click();
    await vi.waitFor(() => {
      expect(ctx.toast).toHaveBeenCalledWith('Started Tea.');
    });
    expect(startProject).toHaveBeenCalledWith('tea');
    expect(ctx.retry).toHaveBeenCalledTimes(1);
    page.update({ ...made, projects: [projectSummary('tea', 'Tea', { status: 'running' })] });
    expect(start.textContent).toBe('Pause run');
  });

  it('does not pause the sample run', () => {
    const { page, pause: pauseApi, ctx } = setup({ demo: true });
    page.update(state(DEMO));
    const pause = Array.from(page.el.querySelectorAll('button')).find((b) => b.textContent === 'Pause run');
    pause?.click();
    expect(pauseApi).not.toHaveBeenCalled();
    expect(ctx.toast).toHaveBeenCalledWith('Sample data: there is no run to pause.');
  });

  it('stops the timer and disables the run controls on a done run', () => {
    vi.useFakeTimers();
    try {
      let now = NOW;
      const { page, pause: pauseApi, ctx, $ } = setup({ now: () => now });
      page.update(state(REAL));
      now += 10 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($('.timer'))).toBe('Run time: 2h 10m');

      const done = withChanges(REAL, {
        project: { ...REAL.project, done_at: NOW - 3_600_000, done_summary: '2 tests passed' },
        elapsed_ms: 3_600_000,
      });
      page.update(state(done));
      expect(text($('.timer'))).toBe('Run time: 1h 0m');
      now += 10 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($('.timer'))).toBe('Run time: 1h 0m');

      const control = (label: string): HTMLButtonElement => {
        const b = Array.from(page.el.querySelectorAll('button')).find((x) => x.textContent === label);
        if (!b) throw new Error(`no ${label}`);
        return b;
      };
      const pause = control('Pause run');
      expect(pause.getAttribute('aria-disabled')).toBe('true');
      expect(text($('.ov-now'))).toBe('Done2 tests passed');
      pause.click();
      expect(pauseApi).not.toHaveBeenCalled();
      expect(ctx.toast).toHaveBeenCalledWith('The run is done.');
    } finally {
      vi.useRealTimers();
    }
  });

  it('keeps the picked cluster while it exists', () => {
    expect(pickCluster(DEMO, null)).toBeNull();
    expect(pickCluster(DEMO, 'ops')).toBe('ops');
    expect(pickCluster(DEMO, 'gone')).toBeNull();
  });
});
