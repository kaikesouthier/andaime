import { afterEach, describe, expect, it, vi } from 'vitest';
import { DEMO } from '../test/fixtures.ts';
import { $, $$, must, visibleText } from '../test/page.ts';
import type { AgentState, Mesh, MeshHandoff } from '../types.ts';
import { FLASH_MS, POP_MS, SPIKE_POOL, createMeshView } from './mesh-view.ts';
import type { MeshInput, MeshViewOptions } from './mesh-view.ts';

type FakeMotion = MediaQueryList & { matches: boolean };

function fakeMotion(matches: boolean): FakeMotion {
  return Object.assign(new EventTarget(), {
    matches,
    media: '(prefers-reduced-motion: reduce)',
    onchange: null,
    addListener: () => undefined,
    removeListener: () => undefined,
  });
}

const input = (patch: Partial<MeshInput> = {}): MeshInput => ({
  clusters: DEMO.clusters,
  mesh: undefined,
  review: null,
  selected: 'store',
  loading: false,
  ...patch,
});

/** A run of `[id, cluster, state]` agents on w-01 and w-02. */
function mesh(agents: readonly (readonly [string, string, AgentState])[], handoffs?: readonly MeshHandoff[]): Mesh {
  return {
    agents: agents.map(([id, cluster_id, state], i) => ({ id, cluster_id, state, worker: i % 2 ? 'w-02' : 'w-01', task: 'T-1' })),
    workers: ['w-01', 'w-02'],
    ...(handoffs ? { handoffs } : {}),
  };
}

const RUN = [
  ['builder-1', 'store', 'thinking'],
  ['builder-2', 'store', 'tool'],
  ['builder-3', 'store', 'queued'],
  ['research-1', 'research', 'paused'],
  ['research-2', 'research', 'idle'],
  ['audit-1', 'audit', 'thinking'],
] as const;

const FRAME_ORDER = ['research-1', 'research-2', 'builder-1', 'builder-2', 'builder-3', 'audit-1'];

function setup(over: Partial<MeshViewOptions> = {}) {
  const onSelect = vi.fn<(id: string) => void>();
  const view = createMeshView({ onSelect, demo: false, demoAgents: null, motion: fakeMotion(false), ...over });
  document.body.replaceChildren(view.el);
  const svg = $(view.el, 'svg');
  const neuron = (id: string): SVGGElement => {
    const all = $$(view.el, '.m-neurons > g') as unknown as SVGGElement[];
    // Neurons are created in frame order: cluster by cluster, then by id.
    const index = FRAME_ORDER.indexOf(id);
    return must(all[index], `neuron ${id}`);
  };
  const active = (): Element[] => Array.from(view.el.querySelectorAll('.m-sa, .m-sb'));
  return { view, onSelect, svg, neuron, active };
}

afterEach(() => {
  vi.useRealTimers();
});

describe('the mesh view', () => {
  it('draws a real run’s agents as neurons, with their numbers, summary and table', () => {
    const { view, svg } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    expect($$(view.el, '.nr').map((g) => g.getAttribute('class'))).toEqual([
      'nr n-p',
      'nr n-i',
      'nr n-t',
      'nr n-w',
      'nr n-q',
      'nr n-t',
    ]);
    expect($$(view.el, '.ml')).toHaveLength(6);
    expect($$(view.el, '.wl.n-w')).toHaveLength(1);
    expect($$(view.el, '.band')).toHaveLength(9);
    expect($(view.el, '.band.sel').getAttribute('data-id')).toBe('store');
    // The numbers are the legend, one to a colour.
    expect(visibleText($(view.el, '.legend'))).toBe('2 thinking 1 on a tool 1 waiting for a model 1 paused 1 resting');
    view.update(input({ mesh: mesh(RUN.slice(0, 1)) }));
    expect(visibleText($(view.el, '.legend'))).toBe('1 thinking');
    view.update(input({ mesh: mesh(RUN) }));
    expect(svg.getAttribute('aria-label')).toBe(
      'The mesh: 6 agents in 9 clusters, 2 thinking, 1 on a tool, 1 queued, 1 paused, 1 idle; 2 workers and the merge gate. The table after it lists each cluster.',
    );
    const rows = $$(view.el, 'table tbody tr').map((tr) => visibleText(tr));
    expect(rows[0]).toBe('Research Research 2 0 0 0 1');
    expect(rows[1]).toBe('Storefront Build 3 1 1 1 0');
    expect($$(view.el, '.chip').map((c) => c.textContent).slice(0, 3)).toEqual(['Research · 2', 'Storefront · 3', 'Control panel · 0']);
    expect($$(view.el, 'table thead th').map((th) => th.textContent)).toEqual(['Cluster', 'Master', 'Agents', 'Thinking', 'On a tool', 'Queued', 'Paused']);
    // The busy worker is marked.
    expect($$(view.el, '.wk').map((w) => w.getAttribute('class'))).toEqual(['wk', 'wk wk-busy']);
    expect($$(view.el, '.m-wtxt').map((t) => t.textContent)).toEqual(['w-01', 'w-02', 'gate']);
  });

  it('patches only what changed: one class per element for a state, nothing for the same data', async () => {
    const { view, neuron } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    const before = $$(view.el, '*');
    const records: MutationRecord[] = [];
    const observer = new MutationObserver((r) => records.push(...r));
    observer.observe(view.el, { subtree: true, childList: true, attributes: true, characterData: true });

    view.update(input({ mesh: mesh(RUN) }));
    await Promise.resolve();
    expect(records).toEqual([]);

    // builder-1 calls a tool.
    const next = RUN.map((r) => (r[0] === 'builder-1' ? ([r[0], r[1], 'tool'] as const) : r));
    view.update(input({ mesh: mesh(next) }));
    await Promise.resolve();
    observer.disconnect();
    expect(records.filter((r) => r.type === 'childList')).toEqual([]);
    expect($$(view.el, '*')).toEqual(before);
    const g = neuron('builder-1');
    expect(g.getAttribute('class')).toBe('nr n-w');
    const targets = new Set(records.map((r) => r.target));
    const spike = $(view.el, '.m-sa');
    // The neuron, its two links, the worker now busy, the spike, the summary and the numbers.
    expect(targets.has(g)).toBe(true);
    expect(targets.has(spike)).toBe(true);
    const svg = $(view.el, 'svg');
    const touched = [...targets].filter((t): t is Element => t instanceof Element && svg.contains(t)).map((t) => t.getAttribute('class'));
    // (The drawing itself: its summary's counts.)
    expect(touched.sort()).toEqual(['m-sp mk-t m-sa', 'mesh-svg', 'ml n-w', 'nr n-w', 'wk wk-busy', 'wl n-w']);
    expect(records.filter((r) => r.target === svg).map((r) => r.attributeName)).toEqual(['aria-label']);
  });

  it('fires a spike along the link a hand-off travels', () => {
    const { view, active } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    expect(active()).toEqual([]);
    const next = RUN.map((r) => (r[0] === 'builder-1' ? ([r[0], r[1], 'tool'] as const) : r));
    view.update(input({ mesh: mesh(next) }));
    const [spike] = active();
    expect(spike?.getAttribute('class')).toBe('m-sp mk-t m-sa');
    const g = $$(view.el, '.nr')[2];
    expect(g?.getAttribute('transform')).toBe(`translate(${spike?.getAttribute('x1') ?? ''} ${spike?.getAttribute('y1') ?? ''})`);
    const w01 = $$(view.el, '.wk rect')[0];
    const cx = Number(w01?.getAttribute('x')) + Number(w01?.getAttribute('width')) / 2;
    expect(Number(spike?.getAttribute('x2'))).toBeCloseTo(cx);
  });

  it('shows the controller’s hand-offs once each, from a fixed pool that alternates two animations', () => {
    const { view, active } = setup();
    const h = (seq: number): MeshHandoff => ({ seq, kind: 'dispatch', agent: 'builder-3', master: null, worker: null, at: seq });
    view.update(input({ mesh: mesh(RUN, [h(1), h(2)]) }));
    // What came before the first frame is not replayed.
    expect(active()).toEqual([]);
    const many = Array.from({ length: SPIKE_POOL + 6 }, (_, i) => h(i + 3));
    view.update(input({ mesh: mesh(RUN, many) }));
    expect($$(view.el, '.m-sp')).toHaveLength(SPIKE_POOL);
    expect($$(view.el, '.m-sa')).toHaveLength(SPIKE_POOL);
    expect($(view.el, '.m-sa').getAttribute('class')).toBe('m-sp mk-d m-sa');
    // The same again: nothing new.
    view.update(input({ mesh: mesh(RUN, many) }));
    expect($$(view.el, '.m-sb')).toHaveLength(0);
    // One more: the oldest line restarts with the other animation.
    view.update(input({ mesh: mesh(RUN, [...many, h(SPIKE_POOL + 9)]) }));
    expect($$(view.el, '.m-sb')).toHaveLength(1);
    expect($$(view.el, '.m-sp')).toHaveLength(SPIKE_POOL);
  });

  it('plays nothing late: hand-offs from while the tab was hidden fire no spike', () => {
    let hidden = false;
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });
    const show = (on: boolean): void => {
      hidden = !on;
      document.dispatchEvent(new Event('visibilitychange'));
    };
    try {
      const { view, active } = setup();
      const h = (seq: number): MeshHandoff => ({ seq, kind: 'dispatch', agent: 'builder-3', master: null, worker: null, at: seq });
      view.update(input({ mesh: mesh(RUN, [h(1)]) }));
      const size = $$(view.el, '*').length;
      show(false);
      for (let seq = 2; seq < 400; seq++) view.update(input({ mesh: mesh(RUN, [h(seq)]) }));
      expect(active()).toEqual([]);
      expect($$(view.el, '*')).toHaveLength(size);
      show(true);
      view.update(input({ mesh: mesh(RUN, [h(399), h(400), h(401)]) }));
      expect(active()).toEqual([]);
      view.update(input({ mesh: mesh(RUN, [h(401), h(402)]) }));
      expect(active()).toHaveLength(1);

      // Hidden and shown again with no frame in between: a hidden tab is sent few.
      show(false);
      show(true);
      view.update(input({ mesh: mesh(RUN, [h(403), h(404), h(405)]) }));
      expect(active()).toHaveLength(1);
      view.destroy();
    } finally {
      Reflect.deleteProperty(document, 'hidden');
    }
  });

  it('sends the overseer’s spikes to the five masters on a new review', () => {
    const { view } = setup();
    view.update(input({ review: '14:00 old' }));
    expect($$(view.el, '.mk-v')).toHaveLength(0);
    view.update(input({ review: '14:15 new' }));
    expect($$(view.el, '.mk-v')).toHaveLength(5);
  });

  it('draws no spike under reduced motion, only the new state', () => {
    const { view, active } = setup({ motion: fakeMotion(true) });
    view.update(input({ mesh: mesh(RUN) }));
    const next = RUN.map((r) => (r[0] === 'builder-1' ? ([r[0], r[1], 'tool'] as const) : r));
    view.update(input({ mesh: mesh(next) }));
    expect(active()).toEqual([]);
    expect($$(view.el, '.nr')[2]?.getAttribute('class')).toBe('nr n-w');
  });

  it('bursts a green ring from an agent that finished and a red one from an agent that failed', () => {
    vi.useFakeTimers();
    const { view, neuron } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    view.pulse([
      { agent: 'builder-1', tone: 'good' },
      { agent: 'research-1', tone: 'bad' },
      { agent: 'gone', tone: 'bad' },
      { agent: null, tone: 'info' },
    ]);
    expect($$(view.el, '.m-pop').map((g) => g.getAttribute('class'))).toEqual(['m-pop m-pop-bad', 'm-pop m-pop-good']);
    expect(neuron('builder-1').querySelectorAll('.m-pop-good circle')).toHaveLength(2);
    // Again on the same agent: one burst, the newest.
    view.pulse([{ agent: 'builder-1', tone: 'bad' }]);
    expect(neuron('builder-1').querySelectorAll('.m-pop')).toHaveLength(1);
    vi.advanceTimersByTime(POP_MS);
    expect($$(view.el, '.m-pop')).toHaveLength(0);
  });

  it('only flashes the ring under reduced motion', () => {
    vi.useFakeTimers();
    const { view } = setup({ motion: fakeMotion(true) });
    view.update(input({ mesh: mesh(RUN) }));
    view.pulse([{ agent: 'builder-2', tone: 'bad' }]);
    expect($(view.el, '.m-pop').getAttribute('class')).toBe('m-pop m-pop-bad still');
    vi.advanceTimersByTime(FLASH_MS);
    expect($$(view.el, '.m-pop')).toHaveLength(0);
  });

  it('draws the clusters’ counts when the controller sends no agents', () => {
    const { view } = setup();
    view.update(input());
    expect($$(view.el, '.nr')).toHaveLength(154);
    expect($$(view.el, '.nr.n-t')).toHaveLength(55);
    expect($$(view.el, '.nr.n-w')).toHaveLength(64);
    expect($(view.el, 'svg').getAttribute('class')).toBe('mesh-svg dense');
    expect($$(view.el, '.chip').map((c) => c.textContent)).toContain('Storefront · 26');
  });

  it('simulates the sample run, sized by ?agents, and stands still under reduced motion', () => {
    vi.useFakeTimers();
    const motion = fakeMotion(true);
    const { view, active } = setup({ demo: true, demoAgents: 64, motion });
    view.update(input());
    expect($$(view.el, '.nr')).toHaveLength(64);
    expect($(view.el, 'svg').getAttribute('class')).toBe('mesh-svg');
    // The chips count the agents drawn, as the bands do, not the clusters' own numbers.
    const firstNumber = (el: Element): string => /\d+/.exec(visibleText(el))?.[0] ?? '';
    const chipCounts = $$(view.el, '.chip').map((c) => Number(/\d+$/.exec(visibleText(c))?.[0]));
    expect(chipCounts.reduce((a, b) => a + b, 0)).toBe(64);
    expect(chipCounts.map(String)).toEqual($$(view.el, '.m-ctxt').map(firstNumber));
    const states = (): string => $$(view.el, '.nr').map((g) => g.getAttribute('class')).join();
    const start = states();
    vi.advanceTimersByTime(3000);
    expect(states()).toBe(start);
    // Motion allowed again: it runs, and its hand-offs fire spikes.
    motion.matches = false;
    motion.dispatchEvent(new Event('change'));
    vi.advanceTimersByTime(3000);
    expect(states()).not.toBe(start);
    expect(active().length).toBeGreaterThan(0);
    // Gone with the page.
    view.destroy();
    const stopped = states();
    vi.advanceTimersByTime(3000);
    expect(states()).toBe(stopped);
  });

  it('prefers the controller’s agents to the simulation, even on the sample run', () => {
    const { view } = setup({ demo: true, demoAgents: 64 });
    view.update(input({ mesh: mesh(RUN) }));
    expect($$(view.el, '.nr')).toHaveLength(6);
    view.destroy();
  });

  it('lays out for the width it has, narrow below 560 px', () => {
    let resized: ResizeObserverCallback | null = null;
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(cb: ResizeObserverCallback) {
          resized = cb;
        }
        observe = vi.fn();
        disconnect = vi.fn();
      },
    );
    const { view, svg } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    expect(svg.getAttribute('viewBox')).toMatch(/^0 0 720 /);
    const g = $$(view.el, '.nr')[0];
    const before = g?.getAttribute('transform');
    must<ResizeObserverCallback>(resized)([{ contentRect: { width: 340 } } as ResizeObserverEntry], {} as ResizeObserver);
    expect(svg.getAttribute('viewBox')).toMatch(/^0 0 340 /);
    expect(svg.getAttribute('class')).toBe('mesh-svg narrow');
    // The same neuron, moved.
    expect($$(view.el, '.nr')[0]).toBe(g);
    expect(g?.getAttribute('transform')).not.toBe(before);
    view.destroy();
  });

  it('selects a cluster by its chip (keyboard) or its band', () => {
    const { view, onSelect } = setup();
    view.update(input({ mesh: mesh(RUN) }));
    const chips = $$(view.el, '.chip');
    expect(chips.map((c) => c.getAttribute('aria-pressed'))).toEqual(['false', 'true', 'false', 'false', 'false', 'false', 'false', 'false', 'false']);
    expect(chips.every((c) => c.tagName === 'BUTTON')).toBe(true);
    chips[5]?.click();
    expect(onSelect).toHaveBeenLastCalledWith('audit');
    $$(view.el, '.band rect')[0]?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    expect(onSelect).toHaveBeenLastCalledWith('research');
    view.update(input({ mesh: mesh(RUN), selected: 'audit' }));
    expect($(view.el, '.band.sel').getAttribute('data-id')).toBe('audit');
    expect($(view.el, '.blab.sel').getAttribute('data-id')).toBe('audit');
  });

  it('opens the window of a clicked agent, master, overseer or worker', () => {
    const onAgent = vi.fn<(id: string) => void>();
    const onWorker = vi.fn<(id: string) => void>();
    const { view, onSelect, neuron } = setup({ onAgent, onWorker });
    view.update(input({ mesh: mesh(RUN) }));
    const click = (el: Element | undefined): void => {
      must(el).dispatchEvent(new MouseEvent('click', { bubbles: true }));
    };
    click(neuron('builder-2').querySelector('circle') ?? undefined);
    expect(onAgent).toHaveBeenLastCalledWith('builder-2');
    click($(view.el, '.ov'));
    expect(onAgent).toHaveBeenLastCalledWith('overseer');
    click($$(view.el, '.mn')[0]);
    expect(onAgent).toHaveBeenLastCalledWith('master-plan');
    click($(view.el, '.wk[data-worker="w-02"] rect'));
    expect(onWorker).toHaveBeenLastCalledWith('w-02');
    expect(onSelect).not.toHaveBeenCalled();
  });

  it('says when it is loading and when there are no clusters', () => {
    const { view, svg } = setup();
    view.update(input({ loading: true, clusters: [] }));
    expect(svg.getAttribute('aria-label')).toBe('The mesh: loading');
    expect($$(view.el, '.nr')).toHaveLength(0);
    expect($(view.el, '.mesh-empty').hidden).toBe(true);
    view.update(input({ clusters: [] }));
    expect(svg.getAttribute('aria-label')).toBe('The mesh: no clusters yet');
    expect($(view.el, '.mesh-empty').hidden).toBe(false);
    // Agents leave with their cluster.
    view.update(input({ mesh: mesh(RUN) }));
    expect($$(view.el, '.nr')).toHaveLength(6);
    view.update(input({ mesh: mesh(RUN.filter((r) => r[1] !== 'store')) }));
    expect($$(view.el, '.nr')).toHaveLength(3);
    expect($$(view.el, '.ml')).toHaveLength(3);
  });
});
