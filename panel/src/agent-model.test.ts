import { describe, expect, it } from 'vitest';
import {
  agentLabel,
  agentMeta,
  agentsLead,
  badTurnsText,
  confidenceText,
  defaultAgent,
  filterAgents,
  filterPills,
  lastCallLines,
  layerBars,
} from './agent-model.ts';
import { AGENTS, agentDetail } from './test/demo.ts';
import { must } from './test/page.ts';
import type { LastCall } from './types.ts';

const rows = AGENTS.agents;

describe('filter pills', () => {
  it('count every state, and show Idle only when some agent is idle', () => {
    expect(filterPills(AGENTS.counts).map((p) => `${p.label} ${p.n}`)).toEqual([
      'All 160',
      'Thinking 58',
      'On a tool 64',
      'Queued 33',
      'Paused 5',
    ]);
    expect(filterPills({ ...AGENTS.counts, idle: 3 }).at(-1)).toEqual({ id: 'idle', label: 'Idle', n: 3 });
  });
});

describe('filterAgents', () => {
  it('keeps the agents in a state', () => {
    expect(filterAgents(rows, 'paused', '').map((a) => a.id)).toEqual(['builder-17', 'research-12', 'qa-browser-05']);
    expect(filterAgents(rows, 'tool', '')).toHaveLength(5);
    expect(filterAgents(rows, 'all', '')).toBe(rows);
  });

  it('searches the id, role, cluster, task and worker, ignoring case and spaces around', () => {
    expect(filterAgents(rows, 'all', 'T-188').map((a) => a.id)).toEqual(['builder-17']);
    expect(filterAgents(rows, 'all', ' W-08 ').map((a) => a.id)).toEqual(['auditor-03', 'auditor-07']);
    expect(filterAgents(rows, 'all', 'researcher').map((a) => a.id)).toEqual(['research-04', 'research-12']);
    expect(filterAgents(rows, 'all', 'storefront')).toHaveLength(3);
    expect(filterAgents(rows, 'paused', 'storefront').map((a) => a.id)).toEqual(['builder-17', 'qa-browser-05']);
    expect(filterAgents(rows, 'all', 'nobody')).toEqual([]);
  });
});

describe('defaultAgent', () => {
  it('is the first paused agent, else the first', () => {
    expect(defaultAgent(rows)).toBe('builder-17');
    expect(defaultAgent(rows.filter((a) => a.state !== 'paused'))).toBe('overseer');
    expect(defaultAgent([])).toBeNull();
  });
});

describe('texts', () => {
  it('the lead sentence uses the counts', () => {
    expect(agentsLead(AGENTS)).toMatch(/^160 agents share 58 API streams and 8 workers\. An agent is a record/);
    expect(agentsLead({ ...AGENTS, counts: { ...AGENTS.counts, all: 1 }, streams: { in_use: 0, total: 1 }, workers: 1 })).toMatch(
      /^1 agent shares 1 API stream and 1 worker\./,
    );
  });

  it('the meta line leaves out what the agent lacks', () => {
    expect(agentMeta(agentDetail('builder-17'))).toBe('Builder · Storefront · worker w-02 · task T-188 · qwen-3.8-max');
    const overseer = agentDetail('overseer');
    expect(agentMeta({ ...overseer, task: null, worker: null, model: '' })).toBe('Overseer · Center');
  });

  it('a row reads as one sentence', () => {
    const a = must(rows.find((r) => r.id === 'builder-17'));
    expect(agentLabel(a)).toBe('builder-17, Builder, Storefront, paused, e2e/checkout.spec.ts keeps failing, worker w-02, network builders-allowlist, 412 turns');
  });

  it('confidence is capitalized, or a dash', () => {
    expect(confidenceText('low')).toBe('Low');
    expect(confidenceText(null)).toBe('—');
  });
});

describe('layerBars', () => {
  it('numbers the layers and sizes the bars by the context window', () => {
    const a = agentDetail('builder-17');
    const bars = layerBars({ ...a, context_window: 10_000, layers: [{ name: 'Machine charter', note: 'cached', tokens: 3100 }] });
    expect(bars).toEqual([{ name: '1 Machine charter', note: 'cached', size: '3.1k', pct: 31 }]);
    expect(layerBars(a).map((b) => b.name.slice(0, 2))).toEqual(['1 ', '2 ', '3 ', '4 ', '5 ']);
    expect(layerBars({ ...a, context_window: 0 }).every((b) => b.pct === 0)).toBe(true);
  });
});

describe('lastCallLines', () => {
  const call: LastCall = {
    tool: 'shell',
    command: 'cargo test',
    output: 'running 84 tests',
    exit_code: null,
    is_error: false,
    running: true,
    worker: 'w-06',
    at: 0,
  };

  it('shows a shell command as a prompt, and how it ended', () => {
    expect(lastCallLines(call, '14:20')).toEqual({ body: '$ cargo test\n  running 84 tests', tail: 'still running · w-06' });
    expect(lastCallLines({ ...call, running: false, exit_code: 1, is_error: true }, '14:20').tail).toBe('exit 1 · w-06 · 14:20');
    expect(lastCallLines({ ...call, running: false, is_error: true }, '14:20').tail).toBe('failed · w-06 · 14:20');
    expect(lastCallLines({ ...call, running: false }, '14:20').tail).toBe('done · w-06 · 14:20');
  });

  it('names other tools, and keeps the last lines of long output', () => {
    const long = Array.from({ length: 30 }, (_, i) => `line ${i}`).join('\n');
    const lines = lastCallLines({ ...call, tool: 'webfetch', command: 'https://x', output: long }, '').body.split('\n');
    expect(lines[0]).toBe('webfetch https://x');
    expect(lines).toHaveLength(13);
    expect(lines.at(-1)).toBe('  line 29');
    expect(lastCallLines({ ...call, output: '' }, '').body).toBe('$ cargo test');
  });
});

describe('badTurnsText', () => {
  it('reads as the design’s sentence', () => {
    expect(badTurnsText(agentDetail('builder-17').bad_turns)).toBe(
      '4 today, all fixed by a retry: 2 blocked by the content filter, 1 dropped stream, 1 asked instead of acting. Nothing lost.',
    );
    expect(badTurnsText(agentDetail('research-04').bad_turns)).toBe('1 today, fixed by a retry: 1 dropped stream. Nothing lost.');
    expect(badTurnsText({ today: 0, kinds: [], fixed: 0, parked: 0 })).toBe('None today.');
  });

  it('says what was not fixed', () => {
    const kinds = [{ label: 'dropped stream', n: 3 }];
    expect(badTurnsText({ today: 3, kinds, fixed: 1, parked: 1 })).toBe('3 today: 3 dropped stream. 1 fixed by a retry, 1 parked the agent, 1 still being retried.');
    expect(badTurnsText({ today: 2, kinds: [], fixed: 0, parked: 2 })).toBe('2 today. 2 parked the agent.');
  });
});
