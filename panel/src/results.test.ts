import { afterEach, describe, expect, it, vi } from 'vitest';
import axe from 'axe-core';
import contractFindings from '../../contracts/findings.json?raw';
import contractProgress from '../../contracts/progress.json?raw';
import { ApiError, createApi } from './api.ts';
import type { Api } from './api.ts';
import { createFindings } from './findings.ts';
import { createOverview } from './overview.ts';
import { ASK_KEYS, askOf, barText, dayInWords, faultText, fmtAt, fmtValue, follow, goalText, knownCommit, linkText, nearest, parseFindings, parseProgress, rememberVisit, safeLink, seenShort, seenText, spark, withUnit } from './results-model.ts';
import type { Findings, Progress } from './results-model.ts';
import { FINDINGS, PROGRESS, findingsFor } from './test/demo-results.ts';
import { REAL, NOW } from './test/fixtures.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { Overview } from './types.ts';

const HOSTILE = '<img src=x onerror=alert(1)>';
const now = new Date(NOW);
const pages: { destroy(): void }[] = [];

afterEach(() => {
  for (const p of pages.splice(0)) p.destroy();
  document.body.replaceChildren();
  localStorage.clear();
  vi.useRealTimers();
});

const withStamp = (results: Overview['results']): Overview => ({ ...REAL, ...(results ? { results } : {}) });

async function overview(over: { progress?: () => Promise<Progress>; findings?: Api['findings'] } = {}, results: Overview['results'] | null = { progress: 'a', findings: 'b' }) {
  const ctx = testContext('/', {
    project: 'shop',
    api: {
      ...(over.progress ? { progress: vi.fn<Api['progress']>(over.progress) } : {}),
      ...(over.findings ? { findings: vi.fn<Api['findings']>(over.findings) } : {}),
    },
  });
  const page = createOverview(ctx);
  pages.push(page);
  document.body.replaceChildren(page.el);
  const show = async (r: Overview['results']): Promise<void> => {
    page.update(appState({ overview: withStamp(r) }));
    await flush();
    await flush();
  };
  await show(results ?? undefined);
  const card = (id: string): HTMLElement => must($(page.el, `#${id}`).closest('section'));
  return { ctx, page, show, numbers: card('nu-h'), found: card('fo-h') };
}

/** The sample's answer to what the page asked. */
const answer: Api['findings'] = (ask) => {
  const said: Record<string, string> = {};
  for (const [key, value] of Object.entries(ask)) if (value !== '') said[key] = String(value);
  return Promise.resolve(findingsFor(said));
};

async function list(search = '', findings: Api['findings'] = answer) {
  const spy = vi.fn<Api['findings']>(findings);
  const ctx = testContext('/findings', { project: 'shop', search, api: { findings: spy } });
  const page = createFindings(ctx);
  pages.push(page);
  document.body.replaceChildren(page.el);
  const show = async (r: Overview['results']): Promise<void> => {
    page.update(appState({ overview: withStamp(r) }));
    await flush();
    await flush();
  };
  await show({ findings: 'b' });
  const titles = (): string[] => $$(page.el, '.fi-t').map((t) => t.textContent);
  return { ctx, page, spy, show, titles };
}

describe('numbers and times of a project', () => {
  it('reads what the controller sends', () => {
    const p = parseProgress(JSON.parse(contractProgress));
    expect(p.present?.numbers.map((n) => n.label)).toEqual(['Ready', 'Right']);
    expect(p.history[0]?.values).toEqual([20, null]);
    const f = parseFindings(JSON.parse(contractFindings));
    expect(f.list.map((x) => [x.state, x.claimed])).toEqual([['found', true], ['confirmed', undefined], ['found', undefined]]);
    expect(f.told[0]).toMatchObject({ file: 'docs/findings/a.jsonl', line: 4 });
    expect(() => parseProgress({ file: 'x' })).toThrow();
  });

  it('writes numbers as a person does', () => {
    expect([412, 94.2, 12300, 0.00123, 0, 1.005, -3.5].map(fmtValue)).toEqual(['412', '94.2', '12,300', '0.00123', '0', '1.01', '-3.5']);
    expect([withUnit(94.2, '%'), withUnit(1.8, 's'), withUnit(3, undefined)]).toEqual(['94.2%', '1.8 s', '3']);
    expect(goalText({ label: 'a', value: 1, of: 5, target: 5 })).toBe('goal: all of them');
    expect(goalText({ label: 'a', value: 1, target: 97, unit: '%' })).toBe('goal 97%');
    expect(goalText({ label: 'a', value: 1 })).toBe('');
    expect(barText({ label: 'a', good: 1200, bad: 0, open: 2 })).toBe('1,200 good, 2 open');
    expect(barText({ label: 'a', good: 0, bad: 0, open: 0 })).toBe('none yet');
  });

  it('shows a day as that day in every time zone, and a moment with its time', () => {
    const at = new Date('2026-12-26T12:00:00Z');
    expect(fmtAt('2026-12-24', at, false)).toBe('Dec 24');
    expect(fmtAt('2025-12-24', at, false)).toBe('Dec 24, 2025');
    expect(fmtAt('2026-12-24T09:05:00Z', at, true)).toBe('Dec 24 09:05');
    expect(fmtAt('nonsense', at, true)).toBe('nonsense');
    expect([dayInWords('2026-12-26', at), dayInWords('2025-01-02', at)]).toEqual(['26 December', '2 January 2025']);
  });

  it('says how many can be seen, never that they are affected', () => {
    const seen = { count: 12300, of: 'model', noun: 'devices', query: 'q', at: '2026-12-26' };
    const at = new Date('2026-12-26T12:00:00Z');
    expect(seenText(seen, at)).toBe('12,300 devices of this model seen on 26 December');
    expect(seenShort(seen)).toBe('12,300 devices seen');
    const plain = { count: 7, of: 'version', query: 'q', at: '2026-12-26' };
    expect([seenText(plain, at), seenShort(plain)]).toEqual(['7 of this version seen on 26 December', '7 seen']);
    expect(seenText({ ...seen, count: 1 }, at)).toBe('1 of this model seen on 26 December');
  });

  it('opens only addresses of the web', () => {
    expect(safeLink('https://example.org/a?b=c')).toBe('https://example.org/a?b=c');
    for (const bad of ['javascript:alert(1)', 'data:text/html,x', '//example.org', '/x', 'https://a b', '']) expect(safeLink(bad)).toBeNull();
    expect(linkText('https://www.example.org/')).toBe('example.org');
    expect(linkText(`https://example.org/${'a'.repeat(99)}`)).toHaveLength(60);
  });

  it('draws a line of what was measured more than once', () => {
    const s = must(spark(PROGRESS, 0, 40));
    expect(s.points).toHaveLength(12);
    expect(s.line.startsWith('M2 ')).toBe(true);
    expect(s.end[0]).toBe(98);
    expect(must(s.goal)).toBeLessThan(s.end[1]);
    expect(must(spark(PROGRESS, 2, 40)).points).toHaveLength(10);
    expect(spark(PROGRESS, 9, 40)).toBeNull();
    const same = { ...PROGRESS, history: [{ at: 5, values: [3] }, { at: 5, values: [3] }] };
    const flat = must(spark({ ...same, present: undefined } as unknown as Progress, 0, 40));
    expect(flat.line).toBe('M2 20L98 20');
    expect(nearest(s.points, 100)?.value).toBe(412);
    expect(nearest([], 5)).toBeNull();
  });

  it('reads the question from the address and forgets what it does not know', () => {
    const ask = askOf(new URLSearchParams('state=sure&group=Mail&sort=random&q=a%20b'));
    expect(ask).toEqual({ state: '', group: 'Mail', result: '', q: 'a b', question: '', sort: '' });
    expect(Object.keys(ask).sort()).toEqual([...ASK_KEYS].sort());
  });
});

describe('what is new since the last visit', () => {
  const MIN = 60_000;
  it('compares with what was shown before a pause, and with nothing at first', () => {
    expect(knownCommit(localStorage, 'shop', 0)).toBeNull();
    rememberVisit(localStorage, 'shop', null, 'c1', 0);
    expect(knownCommit(localStorage, 'shop', 5 * MIN)).toBe('c1');
    rememberVisit(localStorage, 'shop', 'c1', 'c2', 5 * MIN);
    expect(knownCommit(localStorage, 'shop', 10 * MIN), 'the same visit').toBe('c1');
    expect(knownCommit(localStorage, 'shop', 50 * MIN), 'the next one').toBe('c2');
    expect(knownCommit(localStorage, 'other', 50 * MIN)).toBeNull();
  });

  it('does without a storage and forgets the oldest', () => {
    expect(knownCommit(null, 'shop', 0)).toBeNull();
    rememberVisit(null, 'shop', null, 'c', 0);
    localStorage.setItem('andaime-findings', '{"shop": 5, "x"');
    expect(knownCommit(localStorage, 'shop', 0)).toBeNull();
    for (let i = 0; i < 40; i++) rememberVisit(localStorage, `p${String(i)}`, null, 'c', i);
    expect(knownCommit(localStorage, 'p0', 40)).toBeNull();
    expect(knownCommit(localStorage, 'p39', 40)).toBe('c');
  });
});

describe('following a stamp', () => {
  it('loads again only when it changed, also while it loads, and tries again after a while', async () => {
    let at = 0;
    const answers: ((ok: boolean) => void)[] = [];
    const load = vi.fn(() => new Promise<number>((ok, no) => answers.push((good) => {
      if (good) ok(answers.length);
      else no(new Error('x'));
    })));
    const show = vi.fn();
    const failed = vi.fn();
    const f = follow<number>({ load, show, failed, now: () => at });
    f.update(undefined);
    expect(show).not.toHaveBeenCalled();
    f.update('a');
    f.update('a');
    f.update('b');
    expect(load).toHaveBeenCalledTimes(1);
    answers[0]?.(true);
    await flush();
    expect(load).toHaveBeenCalledTimes(2);
    answers[1]?.(false);
    await flush();
    expect(failed).toHaveBeenCalledTimes(1);
    f.update('b');
    expect(load).toHaveBeenCalledTimes(2);
    at = 20_000;
    f.update('b');
    expect(load).toHaveBeenCalledTimes(3);
    f.update(undefined);
    expect(show).toHaveBeenLastCalledWith(null);
    answers[2]?.(true);
    await flush();
    expect(show).toHaveBeenLastCalledWith(null);
  });
});

describe('the cards on the Overview', () => {
  it('are not there for a project without the files, and nothing is asked', async () => {
    const t = await overview({}, null);
    expect([isHidden(t.numbers), isHidden(t.found)]).toEqual([true, true]);
    expect(t.ctx.api.progress).not.toHaveBeenCalled();
    expect(t.ctx.api.findings).not.toHaveBeenCalled();
  });

  it('show the numbers with their goal, their line and where they come from', async () => {
    const t = await overview();
    const says = visibleText(t.numbers);
    for (const part of ['Security checks of the control panel', 'Cases ready goal: all of them 412 of 500', 'Judged right goal 97% 94.2 %', '71 good, 9 bad, 5 open', 'Mail is behind']) expect(says).toContain(part);
    const link = $(t.numbers, '.nu-from a');
    expect([link.textContent, link.getAttribute('href')]).toEqual(['T-219', '/p/shop/tasks?task=T-219']);
    expect($(t.numbers, 'svg').getAttribute('aria-label')).toMatch(/^Over 12 landings: from 24 on .* to 412 on /);
    expect($$(t.numbers, '.nb-bar')[3]?.querySelector('.nb-open')?.hasAttribute('hidden'), 'none is open').toBe(true);
  });

  it('ask again only when main has another content, and go when the files go', async () => {
    const t = await overview();
    await t.show({ progress: 'a', findings: 'b' });
    expect(t.ctx.api.progress).toHaveBeenCalledTimes(1);
    await t.show({ progress: 'a2', findings: 'b' });
    expect(t.ctx.api.progress).toHaveBeenCalledTimes(2);
    expect(t.ctx.api.findings).toHaveBeenCalledTimes(1);
    await t.show({ findings: 'b' });
    expect([isHidden(t.numbers), isHidden(t.found)]).toEqual([true, false]);
  });

  it('keep the last good numbers and say since when the file cannot be read', async () => {
    const since = { commit: 'c'.repeat(40), at: NOW - 60_000, title: 'x', task: 'T-9' };
    const why = `unknown field \`${HOSTILE}\``;
    let p: Progress = { ...PROGRESS, unread: { why, since } };
    const t = await overview({ progress: () => Promise.resolve(p) });
    expect($(t.numbers, '.rs-fault').textContent).toMatch(/^docs\/progress\.json cannot be read since .* \(T-9\): unknown field `<img src=x onerror=alert\(1\)>`\. Below are the last numbers/);
    expect(visibleText(t.numbers)).toContain('412');
    expect(t.numbers.querySelector('img')).toBeNull();
    p = { file: PROGRESS.file, history: [], unread: { why, since } };
    await t.show({ progress: 'never good' });
    expect(visibleText(t.numbers)).toContain('No numbers could be read before.');
    expect(isHidden($(t.numbers, '.nu-body'))).toBe(true);
  });

  it('say when they could not be loaded, and keep what was shown', async () => {
    let fail = true;
    const t = await overview({ progress: () => (fail ? Promise.reject(new ApiError('Server error.', 500)) : Promise.resolve(PROGRESS)) });
    expect(visibleText(t.numbers)).toBe('Progress The numbers could not be loaded: Server error. They are asked for again.');
    fail = false;
    await t.show({ progress: 'a2', findings: 'b' });
    expect(isHidden($(t.numbers, '.rs-fault'))).toBe(true);
    fail = true;
    await t.show({ progress: 'a3', findings: 'b' });
    expect(visibleText(t.numbers)).toContain('412');
  });

  it('show the newest findings, how one was confirmed, and where the rest is', async () => {
    const t = await overview({ findings: () => Promise.resolve({ ...FINDINGS, list: FINDINGS.list.slice(0, 10), news: 2 }) });
    expect(t.ctx.api.findings).toHaveBeenCalledWith({ limit: 10, since: '' });
    expect($$(t.found, '.fo-c').map(visibleText)).toEqual(['8 confirmed', '3 found', '1 disputed', '1 withdrawn']);
    expect($(t.found, '.fo-c').getAttribute('href')).toBe('/p/shop/findings?state=confirmed');
    expect(visibleText(t.found)).toContain('2 new or changed since your last visit');
    expect($$(t.found, '.fi')).toHaveLength(10);
    const row = must($$(t.found, '.fi').find((r) => r.textContent.includes('starts a new header')));
    const button = $(row, 'button');
    expect(isHidden($(row, '.fi-d'))).toBe(true);
    button.click();
    expect(button.getAttribute('aria-expanded')).toBe('true');
    const says = visibleText($(row, '.fi-d'));
    for (const part of ['How it was confirmed', 'two judges agreed', 'package release 4', '12,300 servers of this version seen on 17 December', 'All 2 findings of this question', 'mail/2.3/header-split · docs/findings/checks.jsonl, line 4']) expect(says).toContain(part);
    expect(says).not.toMatch(/affected|vulnerable/i);
    const out = $$(row, '.fi-d a[target]');
    expect(out).toHaveLength(3);
    for (const a of out) expect([a.getAttribute('target'), a.getAttribute('rel')]).toEqual(['_blank', 'noopener noreferrer']);
    button.click();
    expect(isHidden($(row, '.fi-d'))).toBe(true);
    expect($(t.found, '.btn.self-start').getAttribute('href')).toBe('/p/shop/findings');
  });

  it('set every text as text and open no other address', async () => {
    const f = must(FINDINGS.list[0]);
    const bad: Findings = {
      ...FINDINGS,
      faults: 21,
      told: [{ file: `docs/findings/${HOSTILE}.jsonl`, line: 3, why: HOSTILE }],
      list: [{ ...f, id: HOSTILE, title: HOSTILE, group: HOSTILE, result: HOSTILE, state: 'found', claimed: true, how: [HOSTILE], proof: HOSTILE, links: ['javascript:alert(1)', 'https://example.org/"><script>'], seen: { count: 3, of: HOSTILE, noun: HOSTILE, query: HOSTILE, at: '2026-12-01', link: 'javascript:alert(2)' } }],
    };
    const t = await overview({ findings: () => Promise.resolve(bad) });
    $(t.found, '.fi-b').click();
    expect(t.found.querySelector('img, script')).toBeNull();
    expect($$(t.found, '.fi-d a').map((a) => a.getAttribute('href'))).toEqual(['https://example.org/"><script>']);
    expect(visibleText(t.found)).toContain('It was written down as confirmed, but not how. So it counts as found.');
    expect(faultText(bad)).toBe('21 entries cannot be read and are left out');
    expect($$(t.found, '.fi-faults li').map((l) => l.textContent)).toEqual([`docs/findings/${HOSTILE}.jsonl, line 3: ${HOSTILE}`, 'and 20 more']);
  });

  it('copy the question', async () => {
    const writeText = vi.fn(() => Promise.resolve());
    vi.stubGlobal('navigator', { clipboard: { writeText } });
    const t = await overview();
    const row = must($$(t.found, '.fi').find((r) => r.textContent.includes('Updates are installed')));
    $(row, 'button').click();
    $(row, '.fi-copy').click();
    await flush();
    expect(writeText).toHaveBeenCalledWith('title:"Example Panel" port:8443');
    expect(t.ctx.toast).toHaveBeenCalledWith('Copied.');
    vi.unstubAllGlobals();
  });
});

describe('the page of all findings', () => {
  it('narrows down, keeps it in the address and says how many fit', async () => {
    const t = await list();
    expect(t.titles()).toHaveLength(13);
    $$(t.page.el, '.pill').find((b) => b.textContent.startsWith('Confirmed'))?.click();
    await flush();
    expect(t.ctx.setParam).toHaveBeenCalledWith('state', 'confirmed');
    expect($(t.page.el, '.fd-count').textContent).toBe('8 of 13 findings');
    const [group] = $$(t.page.el, 'select') as HTMLSelectElement[];
    must(group).value = 'Mail';
    must(group).dispatchEvent(new Event('change'));
    await flush();
    expect(t.titles()).toEqual(['A line break in the subject starts a new header', 'The mail server sends for anybody']);
    expect(Array.from(must(group).options, (o) => o.textContent)).toContain('Mail (4)');
  });

  it('starts with what the address says, and searches after the last key', async () => {
    const t = await list('state=confirmed&sort=seen');
    expect(t.spy).toHaveBeenLastCalledWith(expect.objectContaining({ state: 'confirmed', sort: 'seen', offset: 0, limit: 50 }));
    expect(t.titles()[0]).toBe('A line break in the subject starts a new header');
    vi.useFakeTimers();
    const input = $(t.page.el, 'input[type=search]') as HTMLInputElement;
    for (const v of ['c', 'co', 'cookie ']) {
      input.value = v;
      input.dispatchEvent(new Event('input'));
    }
    expect(t.spy).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(300);
    expect(t.spy).toHaveBeenCalledTimes(2);
    expect(t.spy).toHaveBeenLastCalledWith(expect.objectContaining({ q: 'cookie' }));
    expect(t.titles()).toEqual(['An old session cookie works after signing out']);
    expect(input.value, 'what is typed stays').toBe('cookie ');
  });

  it('shows all findings of one question and takes it back', async () => {
    const t = await list('state=found');
    const row = must($$(t.page.el, '.fi').find((r) => r.textContent.includes('very long line')));
    $(row, 'button').click();
    must($$(row, 'a').find((a) => a.textContent === 'All 2 findings of this question')).click();
    await flush();
    expect(t.titles()).toHaveLength(2);
    expect(visibleText($(t.page.el, '.fd-question'))).toContain('product:"Example Mail" version:"2.3" -tag:trap');
    expect($$(t.page.el, 'a').some((a) => a.textContent.startsWith('All 2')), 'they are shown already').toBe(false);
    $(t.page.el, '.fd-question button').click();
    await flush();
    expect(t.titles()).toHaveLength(13);
    expect(isHidden($(t.page.el, '.fd-question'))).toBe(true);
  });

  it('shows more, and reads as many again when main changed', async () => {
    const many = Array.from({ length: 120 }, (_, i) => ({ ...must(FINDINGS.list[0]), id: `f${String(i)}`, title: `Finding ${String(i)}` }));
    const page = (ask: Readonly<Record<string, string | number>>): Findings => ({ ...FINDINGS, total: 120, matching: 120, offset: Number(ask['offset']), list: many.slice(Number(ask['offset']), Number(ask['offset']) + Number(ask['limit'])) });
    const t = await list('', (ask) => Promise.resolve(page(ask)));
    const more = must($$(t.page.el, 'button').find((b) => b.textContent === 'Show 50 more'));
    more.click();
    await flush();
    expect(t.titles()).toHaveLength(100);
    expect(more.textContent).toBe('Show 20 more');
    await t.show({ findings: 'another' });
    expect(t.spy).toHaveBeenLastCalledWith(expect.objectContaining({ offset: 0, limit: 100 }));
    expect(t.titles()).toHaveLength(100);
  });

  it('does not show an answer to an older question', async () => {
    const waiting: (() => void)[] = [];
    const t = await list('', (ask) => {
      const got = findingsFor({ state: String(ask['state']) });
      return ask['state'] === 'found' ? new Promise((ok) => waiting.push(() => { ok(got); })) : Promise.resolve(got);
    });
    const pill = (label: string): void => {
      $$(t.page.el, '.pill').find((b) => b.textContent.startsWith(label))?.click();
    };
    pill('Found');
    pill('Disputed');
    await flush();
    waiting[0]?.();
    await flush();
    expect(t.titles()).toEqual(['Two lengths in one request are read differently']);
  });

  it('says when nothing fits, when it failed, and when there is none', async () => {
    let fail = false;
    const t = await list('q=nowhere', (ask) => (fail ? Promise.reject(new ApiError('Server error.', 500)) : Promise.resolve(findingsFor({ q: String(ask['q']) }))));
    expect(visibleText($(t.page.el, '.panel'))).toBe('0 of 13 findings No finding fits that. Take a filter back or search for less.');
    fail = true;
    await t.show({ findings: 'c' });
    expect(visibleText($(t.page.el, '.alert'))).toContain('Could not load the findings. Server error.');
    await t.show(undefined);
    expect(visibleText($(t.page.el, '.lead'))).toBe('This project keeps no findings in docs/findings on main.');
    expect(isHidden($(t.page.el, '.panel'))).toBe(true);
  });

  it('marks what is new since the last visit', async () => {
    rememberVisit(localStorage, 'shop', null, 'before', NOW - 3_600_000);
    const t = await list('', () => Promise.resolve({ ...FINDINGS, news: 2, list: FINDINGS.list.map((f, i) => (i === 0 ? { ...f, news: 'new' as const } : i === 1 ? { ...f, news: 'changed' as const } : f)) }));
    expect(t.spy).toHaveBeenCalledWith(expect.objectContaining({ since: 'before' }));
    expect($$(t.page.el, '.fi-new').filter((n) => !isHidden(n)).map((n) => n.textContent)).toEqual(['New', 'Changed']);
    expect($(t.page.el, '.fd-count').textContent).toBe('13 findings · 2 new or changed since your last visit');
    expect(knownCommit(localStorage, 'shop', NOW)).toBe('before');
  });
});

describe('both, as a whole', () => {
  it('have no accessibility fault', async () => {
    const check = async (): Promise<string[]> => {
      const result = await axe.run(document.body, { resultTypes: ['violations'], rules: { 'color-contrast': { enabled: false }, region: { enabled: false } } });
      return result.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(', ')}`);
    };
    const o = await overview();
    $$(o.found, '.fi-b')[1]?.click();
    expect(await check()).toEqual([]);
    const l = await list('question=x', () => Promise.resolve({ ...FINDINGS, faults: 1, told: [{ file: 'a', why: 'b' }] }));
    $$(l.page.el, '.fi-b')[1]?.click();
    expect(await check()).toEqual([]);
  });

  it('are asked for with what was said and nothing else', async () => {
    const fetch = vi.fn((url: string) => Promise.resolve(new Response(JSON.stringify(url.startsWith('/api/progress') ? PROGRESS : FINDINGS), { status: 200 })));
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    api.setProject('shop');
    await api.progress();
    await api.findings({ state: '', q: 'a&b=c', offset: 0, limit: 10 });
    const demo = createApi({ fetch, demo: true, onUnauthorized: vi.fn() });
    await demo.findings({ limit: 10 });
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/api/progress', '/api/findings?q=a%26b%3Dc&limit=10', '/api/findings?demo=1&limit=10']);
  });

  it('say the time of the numbers in the sample as the sample has it', () => {
    expect(fmtAt(must(PROGRESS.present).measured, new Date(Date.UTC(2026, 11, 18, 14, 22)), true)).toBe('13:40');
    expect(now.getTime()).toBe(NOW);
  });
});
