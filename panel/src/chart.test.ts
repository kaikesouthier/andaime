import { describe, expect, it } from 'vitest';
import { DESIGN_W, chartGeometry, chartWidthFor, tickStep } from './chart.ts';
import { DEMO } from './test/fixtures.ts';

describe('chart geometry', () => {
  const g = chartGeometry(DEMO.chart);

  it('draws the mockup’s line and area for the sample run', () => {
    const line =
      '40,150 75.7,150 111.4,150 147.1,148.5 182.9,144.5 218.6,138 254.3,128.8 290,117.6 325.7,106.2 361.4,94.7 397.1,83.2 432.9,71.5 468.6,62.8 504.3,54.1 540,47.4';
    expect(g.line).toBe(line);
    expect(g.area).toBe(`40,150 ${line} 540,150`);
  });

  it('marks the last point, the defined line, the Discover band and the hour labels as the mockup', () => {
    expect(g.last).toEqual({ cx: 540, cy: 47.4, label: '412', lx: 532, ly: 64 });
    expect(g.defined).toEqual({ y: 16, labelX: 540, label: '538 defined' });
    expect(g.bands).toEqual([{ key: '0:Discover', x: 40, width: 107, label: 'Discover', labelX: 46 }]);
    expect(g.ticks.map((t) => [t.x, t.label])).toEqual([
      [40, '0h'],
      [183, '4h'],
      [326, '8h'],
      [469, '12h'],
    ]);
    expect(g.summary).toBe('Tests passing rose from 0 at hour 3 to 412 at hour 14');
  });

  it('has no line without points, and scales to the highest point without a defined count', () => {
    const empty = chartGeometry({ defined: 0, hours: 0.2, points: [], bands: [] });
    expect(empty).toMatchObject({ line: null, area: null, last: null, defined: null, summary: 'No tests have run yet' });
    expect(empty.ticks.map((t) => t.label)).toEqual(['0h']);
    const flat = chartGeometry({ defined: 0, hours: 2, points: [[1, 0], [2, 10]], bands: [] });
    expect(flat.last).toMatchObject({ cx: 540, cy: 16 });
  });

  it('keeps one unit per pixel on narrow screens and limits the scale on wide ones', () => {
    expect(chartWidthFor(305)).toBe(320);
    expect(chartWidthFor(480)).toBe(480);
    expect(chartWidthFor(676)).toBe(DESIGN_W);
    expect(chartWidthFor(1000)).toBe(800);
    expect(chartWidthFor(0)).toBe(DESIGN_W);
    const narrow = chartGeometry(DEMO.chart, 320);
    expect(narrow.x1).toBe(300);
    expect(narrow.last?.cx).toBe(300);
    expect(narrow.ticks.map((t) => t.label)).toEqual(['0h', '12h']);
  });

  it('picks nice hour steps', () => {
    expect(tickStep(14, 500)).toBe(4);
    expect(tickStep(1, 500)).toBe(1);
    expect(tickStep(100, 500)).toBe(48);
    expect(tickStep(10_000, 500)).toBe(168);
  });
});
