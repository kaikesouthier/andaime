import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Api } from './api.ts';
import { createOverview, pickCluster } from './overview.ts';
import type { PageContext } from './page.ts';
import { PAGES } from './routes.ts';
import { INITIAL_STATE } from './store.ts';
import type { AppState } from './store.ts';
import { fakeApi, projectSummary } from './test/api.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO, NOW, OUTCOMES, REAL, withChanges, withoutOutcomes } from './test/fixtures.ts';
import { flush } from './test/page.ts';
import type { DeskCard, Overview, Shot } from './types.ts';

/** Pages made by a test, destroyed after it: the sample run's mesh runs a timer. */
const pages: { destroy(): void }[] = [];
afterEach(() => {
  for (const p of pages.splice(0)) p.destroy();
  localStorage.clear();
});

function setup(over: Partial<PageContext> = {}) {
  const pause = vi.fn<Api['pause']>(() => Promise.resolve());
  const api = fakeApi({ pause });
  const ctx: PageContext = {
    def: PAGES[0] ?? { path: '/', label: 'Overview', icon: [] },
    demo: false,
    api,
    toast: vi.fn(),
    retry: vi.fn(),
    now: () => NOW,
    params: new URLSearchParams(),
    setParam: vi.fn(),
    watch: vi.fn(),
    signOut: vi.fn(),
    openWindow: vi.fn(),
    project: null,
    projectName: null,
    archived: false,
    perms: { demo: false, me: null, project: null, projectName: null, archived: false },
    can: () => true,
    deny: () => '',
    href: (path: string) => path,
    loadSkills: vi.fn(),
    loadMembers: vi.fn(),
    loadProjectInvites: vi.fn(),
    loadUsers: vi.fn(),
    loadUserInvites: vi.fn(),
    loadAccess: vi.fn(),
    loadProjectAudit: vi.fn(),
    loadAudit: vi.fn(),
    loadProjects: vi.fn(),
    deleteProject: vi.fn(),
    refreshMe: vi.fn(),
    openProjectDialog: vi.fn(),
    changePassword: vi.fn(),
    ...over,
  };
  const page = createOverview(ctx);
  pages.push(page);
  document.body.replaceChildren(page.el);
  const $ = (sel: string): Element => {
    const el = page.el.querySelector(sel);
    if (!el) throw new Error(`no ${sel}`);
    return el;
  };
  const $$ = (sel: string): Element[] => Array.from(page.el.querySelectorAll(sel));
  return { page, ctx, pause, $, $$ };
}

const state = (overview: Overview | null, extra: Partial<AppState> = {}): AppState => ({
  ...INITIAL_STATE,
  overview,
  receivedAt: NOW,
  connection: 'open',
  ...extra,
});

/** The text of an element, leaving out hidden parts, with white space collapsed. */
function text(el: Element | undefined): string {
  const walk = (n: Node): string =>
    n instanceof Element ? (n.hasAttribute('hidden') ? '' : Array.from(n.childNodes, walk).join('')) : (n.textContent ?? '');
  return el ? walk(el).replace(/\s+/g, ' ').trim() : '';
}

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

describe('What works on the Overview', () => {
  it('is not there for a project without outcomes', () => {
    const { page, $ } = setup();
    for (const o of [null, withoutOutcomes(DEMO), REAL]) {
      page.update(state(o));
      expect($('.outcomes').hasAttribute('hidden')).toBe(true);
      expect($('[aria-labelledby="pg-h"]').hasAttribute('hidden')).toBe(true);
    }
  });

  it('shows how many work, and the one it is about with its steps and its task', () => {
    const { page, $ } = setup({ href: (path, params) => `${path}?task=${params?.['task'] ?? ''}` });
    page.update(state(DEMO));
    const card = $('[aria-labelledby="pg-h"]');
    expect(text(card)).toBe(
      'What works1 of 3A customer orders a plan and gets a website that answers2 of 6 steps work · builder-02 is working on itSee all 3',
    );
    const segs = (sel: string): string[] => Array.from($(sel).children, (s) => s.className);
    expect(segs('.pg-all')).toEqual(['oc-seg sg-ok', 'oc-seg sg-at', 'oc-seg sg-rest']);
    expect($('.pg-all').getAttribute('aria-label')).toBe('1 of 3 work');
    expect(segs('.pg-steps')).toHaveLength(6);
    expect(card.querySelector('a')?.getAttribute('href')).toBe('/tasks?task=T-171');
    // While it is tried there is no one to link to.
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, running: { id: 'A3', since: NOW } } })));
    expect(text($('.pg-now'))).toBe('A customer asks for help and reads the answer0 of 3 steps work · being tried now');
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, list: OUTCOMES.list.filter((o) => o.id !== 'A2') } })));
    expect(text($('.pg-now'))).toBe('A customer asks for help and reads the answerNot tried yet · research-01 writes its test');
    // Nothing left to do: only the bar stays.
    const works = OUTCOMES.list.map((x) => ({ ...x, state: 'works' }));
    page.update(state(withChanges(DEMO, { outcomes: { ...OUTCOMES, works: 3, list: works } })));
    expect(text(card)).toBe('What works3 of 3See all 3');
  });

  it('links its task in the project, and keeps "12 min ago" true while no news comes', () => {
    vi.useFakeTimers();
    try {
      let now = NOW;
      const { page, $ } = setup({ now: () => now, href: (path, params) => `/p/shop${path}?task=${params?.['task'] ?? ''}` });
      const list = OUTCOMES.list.map((o) => ({ ...o, at: o.at === null ? null : NOW - 60_000 }));
      page.update(state(withChanges(REAL, { outcomes: { ...OUTCOMES, list } })));
      expect($('.oc-do:not([hidden]) a').getAttribute('href')).toBe('/p/shop/tasks?task=T-171');
      expect(text($('.oc-line:not([hidden])'))).toBe('Works, tried 1 min ago');
      now += 5 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($('.oc-line:not([hidden])'))).toBe('Works, tried 6 min ago');
    } finally {
      vi.useRealTimers();
    }
  });

  it('bursts good news once, and none that is older than the page', () => {
    const { page, $$ } = setup();
    const news = (seq: number): Partial<AppState> => ({
      pops: {
        seq,
        list: [{ key: 'outcome:A1', tone: 'good', title: 'Works now', detail: '', agent: null, target: { kind: 'page', path: '/', params: {} }, outcome: { id: 'A1', steps: [3], works: true } }],
      },
    });
    page.update(state(DEMO, news(1)));
    expect($$('.oc-pop')).toHaveLength(0);
    page.update(state(DEMO, news(2)));
    // Folded, the full list bursts nothing: the segment of the card does.
    expect($$('.oc-pop')).toHaveLength(1);
    expect($$('.pg-all > :first-child .oc-pop')).toHaveLength(1);
    ($$('.ov-more')[0] as HTMLDetailsElement).open = true;
    page.update(state(DEMO, news(3)));
    expect($$('.oc-pop').length).toBeGreaterThan(2);
    const rings = $$('.oc-pop');
    page.update(state(DEMO, news(3)));
    expect($$('.oc-pop')).toEqual(rings);
  });
});

describe('Who works', () => {
  const seats = { total: 30, working: 8, free: 22, why: '2 goals are being built, nothing else is left to do', fault: false };

  it('is said in one line under the title, and stands out once it is a fault', () => {
    const { page, $ } = setup();
    page.update(state(withChanges(DEMO, { demo: false, seats })));
    expect(text($('.ov-seats'))).toBe('8 agents work, 22 are free: 2 goals are being built, nothing else is left to do');
    expect($('.ov-seats').classList.contains('is-fault')).toBe(false);
    page.update(state(withChanges(DEMO, { demo: false, seats: { ...seats, fault: true } })));
    expect($('.ov-seats').classList.contains('is-fault')).toBe(true);
    // A controller that does not say it leaves no empty line.
    page.update(state(withChanges(DEMO, { demo: false })));
    expect($('.ov-seats').hasAttribute('hidden')).toBe(true);
  });
});

describe('Newest pages', () => {
  const shot = (page: string, at: number, ...labels: string[]): Shot => ({
    page,
    at,
    agent: 'builder-02',
    task: 'T-171',
    pictures: labels.map((label) => ({ file: `${page.replace(/\W+/g, '')}${label.length}.jpg`, label })),
  });

  it('shows each page as it looked last, and opens it large among the others', () => {
    vi.useFakeTimers();
    try {
      let now = NOW;
      const { page, $, $$ } = setup({ project: 'shop', now: () => now });
      page.update(state(DEMO));
      expect($('.ov-shots').hasAttribute('hidden')).toBe(true);
      const shots = [
        shot('/', NOW - 60_000, '/en at 1440 px, light, in 2 columns to read from left to right', '/en at 375 px, light'),
        shot('/web-hosting', NOW - 3_600_000, '/en/web-hosting at 1440 px, light'),
      ];
      page.update(state(withChanges(DEMO, { demo: false, shots })));
      expect($$('.ov-row h2').map(text)).toEqual(['What works', 'Needs you', 'Newest pages']);
      expect($$('.shot').map(text)).toEqual(['Home1 min ago', 'Web hosting1 h ago']);
      const imgs = $$('.shot img') as HTMLImageElement[];
      // The top of a long page, which its picture lays out in columns.
      expect(imgs.map((i) => i.style.width)).toEqual(['200%', '100%']);
      expect(imgs[1]?.getAttribute('src')).toMatch(/^\/api\/pictures\/webhosting\d+\.jpg\?project=shop$/);
      now += 5 * 60_000;
      vi.advanceTimersByTime(10_000);
      expect(text($$('.shot')[0])).toBe('Home6 min ago');
      // One the controller no longer keeps leaves no hole.
      imgs[0]?.dispatchEvent(new Event('error'));
      expect($$('.shots > li').map((li) => li.hasAttribute('hidden'))).toEqual([true, false]);
      polyfillDialog();
      $$('.shot')[1]?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      expect(openDialogEl().querySelector('.pv-t')?.textContent).toBe('/en/web-hosting at 1440 px, light (3 of 3)');
      openDialogEl().close();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('An outcome that waits for the owner', () => {
  const asking = withChanges(DEMO, {
    demo: false,
    attention: [],
    desk: { decisions: [], statuses: [], machine: 0, machine_items: [] },
    outcomes: {
      ...OUTCOMES,
      list: OUTCOMES.list.map((o) => (o.id === 'A3' ? { ...o, says: 'Prices are yours', state: 'waits', why: 'It needs your prices in euro', asks: true } : o)),
    },
  });
  const press = (el: Element, label: string): void => {
    const b = Array.from(el.querySelectorAll('button')).find((x) => x.textContent === label);
    if (!b) throw new Error(`no ${label}`);
    b.click();
  };
  const submit = (el: Element): boolean => el.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

  it('takes the answer in the owner’s own words', async () => {
    let fail = true;
    const answerOutcome = vi.fn<Api['answerOutcome']>(() => (fail ? Promise.reject(new Error('it no longer waits')) : Promise.resolve()));
    const { page, ctx, $ } = setup({ api: fakeApi({ answerOutcome }) });
    page.update(state(asking));
    expect(text($('.ov-pill'))).toBe('1 thing needs you');
    expect(text($('.dq'))).toBe('Prices are yoursIt needs your prices in euroAnswer');
    press($('.dq'), 'Answer');
    const field = $('.dq textarea') as HTMLTextAreaElement;
    expect(document.activeElement).toBe(field);
    // Nothing said is nothing sent; what was typed stays while live data comes in.
    submit($('.dq form'));
    expect(answerOutcome).not.toHaveBeenCalled();
    field.value = ' 3 euro a month ';
    page.update(state(withChanges(asking, { elapsed_ms: 1 })));
    expect(field.value).toBe(' 3 euro a month ');
    submit($('.dq form'));
    expect(answerOutcome).toHaveBeenCalledWith('A3', '3 euro a month');
    submit($('.dq form'));
    expect(answerOutcome).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => {
      expect(text($('.dq-err'))).toBe('Could not send the answer: it no longer waits');
    });
    fail = false;
    await vi.waitFor(() => {
      submit($('.dq form'));
      expect(answerOutcome).toHaveBeenCalledTimes(2);
    });
    await vi.waitFor(() => {
      expect($('.dq').hasAttribute('hidden')).toBe(true);
    });
    expect(ctx.toast).toHaveBeenCalledWith('Got it. The machine works with your answer when it gets there.');
  });

  it('closes again without an answer, and tells a viewer why it cannot take one', () => {
    const { page, ctx, $ } = setup();
    page.update(state(asking));
    press($('.dq'), 'Answer');
    press($('.dq'), 'Cancel');
    expect($('.dq form').hasAttribute('hidden')).toBe(true);
    expect(document.activeElement).toBe($('.dq > button'));
    const viewer = setup({ can: () => false, deny: () => 'Answering needs the Operator role.' });
    viewer.page.update(state(asking));
    const button = viewer.$('.dq > button');
    expect(button.getAttribute('aria-disabled')).toBe('true');
    expect(button.getAttribute('title')).toBe('Answering needs the Operator role.');
    press(viewer.$('.dq'), 'Answer');
    expect(viewer.ctx.toast).toHaveBeenCalledWith('Answering needs the Operator role.');
    expect(viewer.$('.dq form').hasAttribute('hidden')).toBe(true);
    expect(ctx.toast).not.toHaveBeenCalled();
  });
});

describe("The owner's desk", () => {
  const desk = DEMO.desk;
  if (!desk) throw new Error('the sample run has a desk');
  const live = withChanges(DEMO, { demo: false });
  const buttons = (all: Element[]): HTMLButtonElement[] => all.filter((b) => b instanceof HTMLButtonElement);

  it('puts the question first, the recommended answer primary, each with its consequence', () => {
    const { page, $, $$ } = setup();
    page.update(state(live));
    expect($('.dq').getAttribute('aria-labelledby')).toBe('dq-7-q');
    expect(text($('#dq-7-q'))).toBe('M0 is done. Go on into M1?');
    const answers = buttons($$('.dq-o button'));
    expect(answers.map((b) => b.getAttribute('class'))).toEqual(['btn btn-ink', 'btn', 'btn']);
    expect(answers.map(text)).toEqual(['Go on into M1, recommended', 'Stop at M0', 'Pause the run']);
    // Heard with each button, and read once unfolded: what it leads to and what it does.
    const said = answers.map((b) => text($(`#${b.getAttribute('aria-describedby') ?? ''}`)));
    expect(said).toEqual([
      "Planning starts on M1's 40 tasks; spend stays under the cap. Tells the overseer: Go on into M1.",
      "The run winds down once M0's last checks pass. Tells the overseer: Stop at M0.",
      'Nothing new starts until you resume. Pauses the run',
    ]);
    const fold = $('.dq details');
    expect(fold.hasAttribute('open')).toBe(false);
    expect(text(fold.querySelector('summary') ?? undefined)).toBe('What each answer does');
    expect(text(fold)).toContain("Waiting on this: Planning M1 waits; M0's hardening goes on.");
    expect(text($('.dq-m'))).toBe('Scope');
    // What is only good to know is a line, with the rest under it.
    const status = $$('.ov-att > .att-list > .att').at(-1);
    expect(text(status?.querySelector('summary') ?? undefined)).toBe("Note: Spend is past today's target");
    expect(text(status?.querySelector('.d') ?? undefined)).toBe('$2.40 of the $5.00 cap; on pace to stay under it.');
  });

  it('marks an aged decision card as open for that long', () => {
    const { page, $ } = setup();
    const aged = withChanges(DEMO, {
      demo: false,
      desk: { ...desk, decisions: desk.decisions.map((c) => ({ ...c, at: NOW - 3 * 3_600_000 })) },
    });
    page.update(state(aged));
    expect(text($('.dq-m'))).toBe('Scope · open 3 h');
    expect($('.dq-m').getAttribute('title')).toBe('12:00');
  });

  it('answers with one click, holding the answers while it sends', async () => {
    let sent: () => void = () => undefined;
    const decide = vi.fn<Api['decide']>(
      () =>
        new Promise<void>((resolve) => {
          sent = resolve;
        }),
    );
    const { page, $, $$ } = setup({ api: fakeApi({ decide }) });
    page.update(state(live));
    const answers = buttons($$('.dq-o button'));
    answers[1]?.click();
    expect(decide).toHaveBeenCalledWith(7, 'b');
    expect(answers.map((b) => b.getAttribute('aria-disabled'))).toEqual(['true', 'true', 'true']);
    expect($('.dq').getAttribute('aria-busy')).toBe('true');
    answers[0]?.click();
    expect(decide).toHaveBeenCalledTimes(1);
    sent();
    await vi.waitFor(() => {
      expect(text($('.dq-done'))).toBe('Answered: Stop at M0.');
    });
    expect($('.dq-o').hasAttribute('hidden')).toBe(true);
    expect($('.dq').hasAttribute('aria-busy')).toBe(false);
    // The next live data no longer has the card.
    page.update(state(withChanges(live, { desk: { ...desk, decisions: [] } })));
    expect($$('.dq')).toHaveLength(0);
  });

  it('says inline why an answer failed, and lets the owner answer again', async () => {
    const decide = vi.fn<Api['decide']>(() => Promise.reject(new Error('this decision is already answered')));
    const { page, $, $$ } = setup({ api: fakeApi({ decide }) });
    page.update(state(live));
    buttons($$('.dq-o button'))[0]?.click();
    await vi.waitFor(() => {
      expect(text($('.dq-err'))).toBe('Could not send the answer: this decision is already answered');
    });
    expect($('.dq-err').getAttribute('role')).toBe('alert');
    expect(buttons($$('.dq-o button')).map((b) => b.getAttribute('aria-disabled'))).toEqual([null, null, null]);
    buttons($$('.dq-o button'))[2]?.click();
    expect(decide).toHaveBeenLastCalledWith(7, 'c');
  });

  describe('that asks how pages look', () => {
    const pricing: Shot = {
      page: '/pricing',
      at: NOW - 60_000,
      agent: 'builder-02',
      task: 'T-171',
      pictures: [
        { file: 'wide.jpg', label: '/pricing at 1440 px, light' },
        { file: 'phone.jpg', label: '/pricing at 390 px, light, in 2 columns to read from left to right' },
      ],
    };
    const card: DeskCard = {
      id: 9,
      kind: 'decision',
      matter: 'scope',
      from: 'desk',
      at: NOW,
      title: 'Have a look: home and pricing look finished',
      line: 'It is built. Nothing waits for your answer.',
      details: '1. Open the home page\n2. Open the pricing page',
      options: [
        { key: 'a', label: 'Looks good', consequence: 'It counts as done.', recommended: true, does: 'Marks it as working' },
        { key: 'b', label: 'Change this', consequence: 'It is changed and shown again.', recommended: false, does: 'Makes it work to do', words: true },
      ],
      shots: [pricing],
    };
    const looking = (c: DeskCard): Overview => withChanges(live, { attention: [], desk: { ...desk, decisions: [c], statuses: [] } });
    const button = (el: Element, label: string): HTMLButtonElement => {
      const b = buttons(Array.from(el.querySelectorAll('button'))).find((x) => text(x).startsWith(label));
      if (!b) throw new Error(`no ${label}`);
      return b;
    };

    it('shows them wide and on a phone, and opens them large', () => {
      const { page, $, $$ } = setup({ project: 'shop' });
      page.update(state(looking(card)));
      expect(text($('.dq > .dq-w'))).toBe('It is built. Nothing waits for your answer.');
      const imgs = $$('.dq .shot img') as HTMLImageElement[];
      expect(imgs.map((i) => i.getAttribute('src'))).toEqual(['/api/pictures/wide.jpg?project=shop', '/api/pictures/phone.jpg?project=shop']);
      expect(imgs.map((i) => i.style.width)).toEqual(['100%', '200%']);
      expect($('.dq .shot-p').hasAttribute('hidden')).toBe(false);
      expect($('.dq-steps').hasAttribute('hidden')).toBe(true);
      expect(text($('.dq details'))).toContain('Open the home page');
      polyfillDialog();
      button($('.dq'), 'Pricing').click();
      expect(openDialogEl().querySelector('.pv-t')?.textContent).toBe('/pricing at 1440 px, light (1 of 2)');
      openDialogEl().close();
      // Seen only wide, there is no empty frame for a phone.
      page.update(state(looking({ ...card, shots: [{ ...pricing, pictures: pricing.pictures.slice(0, 1) }] })));
      expect($('.dq .shot-p').hasAttribute('hidden')).toBe(true);
    });

    it('says what to look at where there are no pictures', () => {
      const { page, $ } = setup();
      page.update(state(looking({ ...card, shots: [] })));
      expect($('.dq .shots').hasAttribute('hidden')).toBe(true);
      expect($('.dq-steps').hasAttribute('hidden')).toBe(false);
      expect($('.dq-steps').textContent).toBe('1. Open the home page\n2. Open the pricing page');
    });

    it('takes a yes with one click, and a change with the words for it', async () => {
      const decide = vi.fn<Api['decide']>(() => Promise.reject(new Error('no connection')));
      const { page, $ } = setup({ api: fakeApi({ decide }) });
      page.update(state(looking(card)));
      button($('.dq'), 'Change this').click();
      expect(decide).not.toHaveBeenCalled();
      const area = $('.dq form textarea') as HTMLTextAreaElement;
      expect(document.activeElement).toBe(area);
      expect($('.dq > .dq-o').hasAttribute('hidden')).toBe(true);
      // Nothing is sent without words, and live data neither closes the field nor empties it.
      button($('.dq form'), 'Send').click();
      expect(decide).not.toHaveBeenCalled();
      area.value = '  A larger headline  ';
      page.update(state(looking(card)));
      expect($('.dq form').hasAttribute('hidden')).toBe(false);
      button($('.dq form'), 'Send').click();
      expect(decide).toHaveBeenCalledWith(9, 'b', 'A larger headline');
      await vi.waitFor(() => {
        expect(text($('.dq-err'))).toBe('Could not send the answer: no connection');
      });
      expect(area.value).toBe('  A larger headline  ');
      button($('.dq form'), 'Cancel').click();
      expect($('.dq form').hasAttribute('hidden')).toBe(true);
      button($('.dq'), 'Looks good').click();
      expect(decide).toHaveBeenLastCalledWith(9, 'a');
    });
  });

  it('sends nothing from the sample run', () => {
    const decide = vi.fn<Api['decide']>(() => Promise.resolve());
    const { page, ctx, $$ } = setup({ demo: true, api: fakeApi({ decide }) });
    page.update(state(DEMO));
    buttons($$('.dq-o button'))[0]?.click();
    expect(decide).not.toHaveBeenCalled();
    expect(ctx.toast).toHaveBeenCalledWith('Sample data: "Go on into M1" would answer "M0 is done. Go on into M1?".');
  });

  it('folds what the machine handles, and shows no card for it', () => {
    const { page, $, $$ } = setup();
    page.update(state(live));
    const machine = $('.machine');
    expect(machine.tagName).toBe('DETAILS');
    expect(machine.hasAttribute('open')).toBe(false);
    expect($$('.machine .att').map((li) => text(li.querySelector('strong')?.parentElement ?? undefined))).toEqual([
      'Warning: builder-17 paused by the watchdogs ×2',
      'Note: The merge gate sent back T-212',
    ]);
    page.update(state(withChanges(live, { desk: { ...desk, machine: 0, machine_items: [] } })));
    expect($('.machine').hasAttribute('hidden')).toBe(true);
    const nothing = { decisions: [], statuses: [], machine: 0, machine_items: [] };
    page.update(state(withChanges(live, { attention: [], desk: nothing })));
    expect(text($('.ov-att .empty'))).toBe('Nothing needs you right now.');
  });
});
