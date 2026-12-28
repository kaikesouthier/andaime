// "Tests passing over the run": the SVG drawn from `chart.ts`. The chart follows its container's
// width (see `chartWidthFor`), so its labels stay readable from phones to wide screens.

import { chartGeometry, chartWidthFor, CHART_H, DESIGN_W } from '../chart.ts';
import type { BandGeom, TickGeom } from '../chart.ts';
import { KeyedList, h, s, setAttr, setAttrs, setHidden, setText } from '../dom.ts';
import type { Chart } from '../types.ts';

export interface ChartView {
  readonly el: HTMLElement;
  update(chart: Chart, loading: boolean): void;
  destroy(): void;
}

export function createChartView(): ChartView {
  const bandParts = new WeakMap<SVGGElement, { readonly rect: SVGRectElement; readonly text: SVGTextElement }>();
  const bandsG = s('g');
  const bands = new KeyedList<BandGeom, SVGGElement>(bandsG, {
    key: (b) => b.key,
    create: () => {
      const rect = s('rect', { class: 'c-band' });
      const text = s('text', { 'font-size': 10, class: 'c-muted', y: 30 });
      const g = s('g', null, rect, text);
      bandParts.set(g, { rect, text });
      return g;
    },
    update: (g, b) => {
      const e = bandParts.get(g);
      if (!e) return;
      setAttrs(e.rect, { x: b.x, y: 16, width: b.width, height: 134 });
      setAttr(e.text, 'x', b.labelX);
      setText(e.text, b.label);
    },
  });
  const definedLine = s('line', { stroke: '#a9b8b0', 'stroke-dasharray': '4 4' });
  const definedText = s('text', { 'text-anchor': 'end', 'font-size': 10, class: 'c-muted', y: 12 });
  const axis = s('line', { class: 'c-axis' });
  const area = s('polygon', { class: 'c-area' });
  const line = s('polyline', { fill: 'none', stroke: '#00a86b', 'stroke-width': 2.5 });
  const dot = s('circle', { r: 4, class: 'c-acc' });
  const lastText = s('text', { 'text-anchor': 'end', 'font-size': 11, 'font-weight': 700, class: 'c-acc' });
  const ticksG = s('g');
  const ticks = new KeyedList<TickGeom, SVGTextElement>(ticksG, {
    key: (t) => String(t.hour),
    create: () => s('text', { 'font-size': 10, class: 'c-muted', y: 168 }),
    update: (el, t) => {
      setAttr(el, 'x', t.x);
      setText(el, t.label);
    },
  });
  const svg = s(
    'svg',
    { viewBox: `0 0 ${DESIGN_W} ${CHART_H}`, role: 'img' },
    bandsG,
    definedLine,
    definedText,
    axis,
    area,
    line,
    dot,
    lastText,
    ticksG,
  );
  const emptyText = h('p', { class: 'chart-empty' }, 'No test results yet: the plan master defines the run’s done-tests in Discover.');
  const box = h('div', { class: 'chart' }, svg, emptyText);
  const note = h('span', { class: 'note sk' });
  const el = h(
    'section',
    { class: 'panel progress', 'aria-labelledby': 'chart-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'chart-h' }, 'Tests passing over the run'), note),
    box,
  );

  let data: Chart | null = null;
  let isLoading = true;
  let width = DESIGN_W;

  const render = (): void => {
    if (!data) return;
    const g = chartGeometry(data, width);
    setAttr(svg, 'viewBox', `0 0 ${g.width} ${g.height}`);
    setAttr(svg, 'aria-label', isLoading ? 'Tests passing: loading' : g.summary);
    bands.update(g.bands);
    setHidden(definedLine, g.defined === null);
    setHidden(definedText, g.defined === null);
    if (g.defined) {
      setAttrs(definedLine, { x1: g.x0, y1: g.defined.y, x2: g.x1, y2: g.defined.y });
      setAttr(definedText, 'x', g.defined.labelX);
      setText(definedText, g.defined.label);
    }
    setAttrs(axis, { x1: g.x0, y1: g.y1, x2: g.x1, y2: g.y1 });
    for (const shape of [area, line, dot, lastText]) setHidden(shape, g.last === null);
    if (g.line !== null && g.area !== null && g.last !== null) {
      setAttr(area, 'points', g.area);
      setAttr(line, 'points', g.line);
      setAttrs(dot, { cx: g.last.cx, cy: g.last.cy });
      setAttrs(lastText, { x: g.last.lx, y: g.last.ly });
      setText(lastText, g.last.label);
    }
    ticks.update(g.ticks);
    setHidden(emptyText, g.last !== null);
    emptyText.classList.toggle('sk', isLoading);
  };

  const observer =
    typeof ResizeObserver === 'undefined'
      ? null
      : new ResizeObserver((entries) => {
          const px = entries[0]?.contentRect.width ?? 0;
          const next = chartWidthFor(px);
          if (next === width) return;
          width = next;
          render();
        });
  observer?.observe(box);

  let last = '';
  return {
    el,
    update(chart, loading) {
      const key = JSON.stringify([chart, loading]);
      if (key === last) return;
      last = key;
      data = chart;
      isLoading = loading;
      setText(
        note,
        chart.defined > 0
          ? `the done-test for the whole project: ${chart.defined} end-to-end tests`
          : 'the done-test for the whole project: none defined yet',
      );
      render();
    },
    destroy() {
      observer?.disconnect();
    },
  };
}
