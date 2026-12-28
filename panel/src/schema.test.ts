import { describe, expect, expectTypeOf, it } from 'vitest';
import { ProtocolError, check, parseLiveMessage, parseOverviewResponse } from './schema.ts';
import type { Infer, OVERVIEW_SCHEMA } from './schema.ts';
import { DEMO, OUTCOMES, REAL, withoutOutcomes } from './test/fixtures.ts';
import { TRANSCRIPT, WORKER_WINDOWS } from './test/demo.ts';
import type { Overview } from './types.ts';

describe('schema', () => {
  it('describes exactly the Overview type', () => {
    expectTypeOf<Infer<typeof OVERVIEW_SCHEMA>>().toEqualTypeOf<Overview>();
    // The comparison is strict about optional, readonly and nullable fields.
    type Small = Infer<{ object: { a: { optional: 'number' }; b: { nullable: 'string' } } }>;
    expectTypeOf<Small>().toEqualTypeOf<{ readonly a?: number; readonly b: string | null }>();
    expectTypeOf<Small>().not.toEqualTypeOf<{ readonly a: number | undefined; readonly b: string | null }>();
    expectTypeOf<Small>().not.toEqualTypeOf<{ a?: number; b: string | null }>();
  });

  it('accepts the demo and a real snapshot', () => {
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(DEMO)))).toEqual(DEMO);
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(REAL)))).toEqual(REAL);
    expect(parseOverviewResponse({ error: 'boom' })).toEqual({ error: 'boom' });
  });

  it('names the first field that does not match', () => {
    const bad = (patch: object, path: string) => {
      expect(() => parseOverviewResponse({ ...DEMO, ...patch })).toThrow(new RegExp(path.replace(/[[\].$]/g, '\\$&')));
    };
    bad({ clusters: [{ ...DEMO.clusters[0], n: '18' }] }, '$.clusters[0].n: expected a finite number, got string');
    bad({ phases: [{ id: 'x', label: 'X', state: 'later' }] }, '$.phases[0].state: expected one of done, current, next');
    bad({ limit: 'none' }, '$.limit: expected an object, got string');
    bad({ chart: { ...DEMO.chart, points: [[1]] } }, '$.chart.points[0]: expected an array of 2');
    bad({ reviews: [{ at: true, text: '' }] }, '$.reviews[0].at: expected number or string');
    bad({ elapsed_ms: Number.NaN }, '$.elapsed_ms: expected a finite number');
    expect(() => parseOverviewResponse('<html>')).toThrow(ProtocolError);
  });

  it('accepts the live mesh’s agents and hand-offs, and names a bad one', () => {
    const mesh = {
      agents: [{ id: 'builder-17', cluster_id: 'store', state: 'tool', worker: 'w-02', task: 'T-188' }],
      workers: ['w-02'],
      handoffs: [{ seq: 4, kind: 'tool', agent: 'builder-17', master: null, worker: 'w-02', at: 1 }],
    };
    const withMesh = { ...DEMO, mesh };
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(withMesh)))).toEqual(withMesh);
    // Hand-offs are optional: a controller may send the agents first.
    const noHandoffs = { ...DEMO, mesh: { agents: mesh.agents, workers: mesh.workers } };
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(noHandoffs)))).toEqual(noHandoffs);
    expect(() => parseOverviewResponse({ ...DEMO, mesh: { ...mesh, agents: [{ ...mesh.agents[0], state: 'asleep' }] } })).toThrow(
      '$.mesh.agents[0].state: expected one of thinking, tool, queued, paused, idle, stopped',
    );
    expect(() => parseOverviewResponse({ ...DEMO, mesh: { ...mesh, handoffs: [{ ...mesh.handoffs[0], kind: 'wave' }] } })).toThrow(
      '$.mesh.handoffs[0].kind: expected one of dispatch, tool, result, finish, escalate, review',
    );
  });

  it('accepts outcomes in states it does not know, none at all, and names a bad one', () => {
    const [first, ...rest] = OUTCOMES.list;
    const later = { ...DEMO, outcomes: { ...OUTCOMES, running: { id: 'A1', since: 1 }, list: [{ ...first, state: 'dreaming', result: 'odd' }, ...rest] } };
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(later)))).toEqual(later);
    const none = withoutOutcomes(DEMO);
    expect(none).not.toHaveProperty('outcomes');
    expect(parseOverviewResponse(JSON.parse(JSON.stringify(none)))).toEqual(none);
    expect(() => parseOverviewResponse({ ...DEMO, outcomes: { ...OUTCOMES, list: [{ ...first, steps: [{ says: 'x', ok: 'yes' }] }] } })).toThrow(
      '$.outcomes.list[0].steps[0].ok: expected a boolean, got string',
    );
    expect(() => parseOverviewResponse({ ...DEMO, outcomes: null })).toThrow('$.outcomes: expected an object, got null');
  });

  it('allows the optional fields to be absent but not mistyped', () => {
    expect(() => {
      check({ at: undefined, x: 1 }, { object: { at: { optional: 'number' }, x: 'number' } });
    }).not.toThrow();
    expect(() => {
      check({ at: 'x' }, { object: { at: { optional: 'number' } } });
    }).toThrow('$.at: expected a finite number');
  });

  it('parses live messages', () => {
    expect(parseLiveMessage('{"type":"overview","data":{"error":"locked"}}')).toEqual({ type: 'overview', data: { error: 'locked' } });
    expect(parseLiveMessage('{"type":"later"}')).toBeNull();
    expect(() => parseLiveMessage('nope')).toThrow(ProtocolError);
    expect(() => parseLiveMessage('[]')).toThrow(ProtocolError);
    expect(() => parseLiveMessage('{"type":"subscription_error","id":1}')).toThrow(ProtocolError);
  });

  it('parses why a page or its detail did not come', () => {
    const page = { type: 'page_error', project: 'hostforge', page: 'tasks', detail: null, error: 'busy', status: 500 };
    expect(parseLiveMessage(JSON.stringify(page))).toEqual(page);
    expect(parseLiveMessage(JSON.stringify({ ...page, detail: 'T-9' }))).toEqual({ ...page, detail: 'T-9' });
    for (const bad of [{ page: 1 }, { detail: 5 }, { error: null }, { status: 'x' }]) {
      expect(() => parseLiveMessage(JSON.stringify({ ...page, ...bad }))).toThrow(ProtocolError);
    }
  });

  it('parses window pushes, subscription errors and responses', () => {
    const transcript = { type: 'transcript', id: 'agent:builder-23', data: TRANSCRIPT };
    expect(parseLiveMessage(JSON.stringify(transcript))).toEqual(transcript);
    const worker = { type: 'worker_window', id: 'worker:w-06', data: WORKER_WINDOWS['w-06'] };
    expect(parseLiveMessage(JSON.stringify(worker))).toEqual(worker);
    expect(parseLiveMessage(JSON.stringify({ type: 'subscription_error', id: 'agent:x', error: 'Not found', status: 404 }))).toEqual({
      type: 'subscription_error',
      id: 'agent:x',
      error: 'Not found',
      status: 404,
    });
    expect(parseLiveMessage(JSON.stringify({ type: 'response', id: 'r1', ok: true, data: { text: 'hi' } }))).toEqual({
      type: 'response',
      id: 'r1',
      ok: true,
      data: { text: 'hi' },
    });
    expect(parseLiveMessage(JSON.stringify({ type: 'response', id: 'r2', ok: false, error: 'No such agent.', status: 404 }))).toEqual({
      type: 'response',
      id: 'r2',
      ok: false,
      error: 'No such agent.',
      status: 404,
    });
    expect(() => parseLiveMessage(JSON.stringify({ type: 'transcript', id: 'agent:x', data: { ...TRANSCRIPT, state: 'dancing' } }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'transcript', id: 7, data: TRANSCRIPT }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'worker_window', id: 'worker:x', data: { id: 'x' } }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'subscription_error', id: 'agent:x', error: 5, status: 404 }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'subscription_error', id: 'agent:x', error: 'no', status: '404' }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'response', id: 'r1', ok: 'yes', data: null }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'response', id: 'r1', ok: false, error: 'no', status: 500 }))).not.toThrow();
    expect(() => parseLiveMessage(JSON.stringify({ type: 'response', id: 'r1', ok: false, error: 'no' }))).toThrow(ProtocolError);
  });
});
