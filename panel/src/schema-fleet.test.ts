// The Fleet and Providers pages' messages: the schemas match the types, the demo files pass, and
// anything off is refused with the path to it.

import { describe, expect, expectTypeOf, it } from 'vitest';
import fleetJson from '../demo/fleet.json?raw';
import providersJson from '../demo/providers.json?raw';
import { ProtocolError, parseFleetData, parseLiveMessage, parseProvidersPage, parseTokens, parseUpdates, parseWorkers } from './schema.ts';
import type { FLEET_SCHEMA, Infer, PROVIDERS_PAGE_SCHEMA, TOKENS_SCHEMA, UPDATES_SCHEMA, WORKERS_SCHEMA } from './schema.ts';
import { FLEET, PROVIDERS } from './test/demo.ts';
import { must } from './test/page.ts';
import type { FleetData, ProvidersPage, TokenRow, UpdatesResponse, WorkersResponse } from './types.ts';

const fleetFile = JSON.parse(fleetJson) as { workers: { enrolled: Record<string, unknown>[]; live: unknown[] }; tokens: unknown[]; updates: Record<string, unknown> };
const providersFile = JSON.parse(providersJson) as Record<string, unknown>;

describe('Fleet and Providers schemas', () => {
  it('describe the types exactly', () => {
    expectTypeOf<Infer<typeof WORKERS_SCHEMA>>().toEqualTypeOf<WorkersResponse>();
    expectTypeOf<Infer<typeof TOKENS_SCHEMA>>().toEqualTypeOf<readonly TokenRow[]>();
    expectTypeOf<Infer<typeof UPDATES_SCHEMA>>().toEqualTypeOf<UpdatesResponse>();
    expectTypeOf<Infer<typeof FLEET_SCHEMA>>().toEqualTypeOf<FleetData>();
    expectTypeOf<Infer<typeof PROVIDERS_PAGE_SCHEMA>>().toEqualTypeOf<ProvidersPage>();
  });

  it('pass the demo files, which match the mockup’s fleet and accounts', () => {
    expect(FLEET.workers.enrolled.map((w) => w.id)).toEqual(['w-01', 'w-02', 'w-03', 'w-04', 'w-05', 'w-06', 'w-07', 'w-08']);
    expect(FLEET.workers.live.map((w) => w.id)).toEqual(FLEET.workers.enrolled.map((w) => w.id));
    expect(FLEET.tokens).toHaveLength(3);
    expect(PROVIDERS.accounts.map((a) => a.id)).toEqual(['deepseek', 'driftwood']);
    expect(PROVIDERS.roles.map((r) => r.role)).toEqual(['overseer', 'master', 'watchdog', 'worker']);
    for (const a of PROVIDERS.accounts) expect(a.history).toHaveLength(30);
    expect(PROVIDERS.bad_turns.kinds.reduce((n, k) => n + k.n, 0)).toBe(PROVIDERS.bad_turns.today);
    const deepseek = must(PROVIDERS.providers.find((p) => p.id === 'deepseek'));
    expect([deepseek.send_reasoning, deepseek.sends_reasoning, deepseek.keys]).toEqual([false, true, undefined]);
    const driftwood = must(PROVIDERS.providers.find((p) => p.id === 'driftwood'));
    expect([driftwood.host, driftwood.api_key_env, driftwood.send_reasoning, driftwood.sends_reasoning]).toEqual(['', null, false, false]);
    expect(driftwood.keys?.map((k) => [k.id, k.api_key_env, k.host, k.enabled, k.ready, k.quarantined, k.sends_reasoning])).toEqual([
      ['k1', 'DRIFTWOOD_API_KEY', 'api.driftwood.example', true, true, false, false],
      ['k2', 'DRIFTWOOD_API_KEY_2', 'eu.driftwood.example', true, true, true, false],
    ]);
    const driftwoodAccount = must(PROVIDERS.accounts.find((a) => a.id === 'driftwood'));
    const keyLimiters = (driftwood.keys ?? []).flatMap((k) => (k.limiter ? [k.limiter] : []));
    expect(driftwoodAccount.limiter).toMatchObject({ in_use: 24, max_concurrency: 64, reserve_for_control: 8, rps: 3.6, max_rps: 4 });
    expect(driftwoodAccount.limiter?.max_concurrency).toBe(keyLimiters.reduce((n, l) => n + l.max_concurrency, 0));
    expect(driftwoodAccount.limiter?.rps).toBeCloseTo(keyLimiters.reduce((n, l) => n + l.rps, 0));
    expect(driftwoodAccount.limiter?.rate_limited).toBe(keyLimiters.reduce((n, l) => n + l.rate_limited, 0));
    expect(driftwoodAccount.history.reduce((n, p) => n + p.rate_limited, 0)).toBe(13);
  });

  it('read the controller’s workers and tokens as they are sent apart', () => {
    expect(parseWorkers(fleetFile.workers)).toEqual(FLEET.workers);
    expect(parseTokens(fleetFile.tokens)).toEqual(FLEET.tokens);
    expect(parseUpdates(fleetFile.updates)).toEqual(FLEET.updates);
  });

  it('accept a row stored before sandboxes, updates and its first heartbeat', () => {
    const row = structuredClone(must(fleetFile.workers.enrolled[0])) as { capabilities: Record<string, unknown>; load: unknown };
    delete row.capabilities['sandbox'];
    delete row.capabilities['build'];
    row.load = {};
    const parsed = parseWorkers({ enrolled: [row], live: [] });
    expect(parsed.enrolled[0]?.capabilities.sandbox).toBeUndefined();
    expect(parsed.enrolled[0]?.capabilities.build).toBeUndefined();
    expect(parsed.enrolled[0]?.load).toEqual({});
  });

  it('refuse a wrong field, naming where it is', () => {
    const bad = structuredClone(fleetFile);
    const first = must(bad.workers.enrolled[0]);
    first['state'] = 'asleep';
    expect(() => parseFleetData(bad)).toThrow(/\$\.workers\.enrolled\[0\]\.state/);
    expect(() => parseUpdates({ ...fleetFile.updates, rollout: { state: 'lost' } })).toThrow(/rollout/);
    expect(() => parseTokens([{ ...(fleetFile.tokens[0] as object), uses: '1' }])).toThrow(/\$\[0\]\.uses/);
    expect(() => parseProvidersPage({ ...providersFile, roles: [{ role: 'boss', main: null, fallback: null, rescue: null, state: 'ok' }] })).toThrow(/roles\[0\]\.role/);
    expect(() => parseProvidersPage({ ...providersFile, spend: [{ ...(PROVIDERS.spend[0] as object), state: 'broke' }] })).toThrow(/spend\[0\]\.state/);
    expect(() => parseProvidersPage({ ...providersFile, oversight: null })).toThrow(ProtocolError);
    const providers = providersFile['providers'] as Record<string, unknown>[];
    const providerFirst = must(providers[0]);
    const providerSecond = must(providers[1]);
    const keys = providerSecond['keys'] as Record<string, unknown>[];
    const withKey = (patch: Record<string, unknown>): unknown => ({
      ...providersFile,
      providers: [providerFirst, { ...providerSecond, keys: [{ ...must(keys[0]), ...patch }] }],
    });
    expect(() => parseProvidersPage(withKey({ rate_scope: 'pool' }))).toThrow(/providers\[1\]\.keys\[0\]\.rate_scope/);
    expect(() => parseProvidersPage(withKey({ sends_reasoning: 'yes' }))).toThrow(/keys\[0\]\.sends_reasoning/);
    expect(() => parseProvidersPage({ ...providersFile, providers: [{ ...providerFirst, sends_reasoning: 'yes' }] })).toThrow(
      /providers\[0\]\.sends_reasoning/,
    );
  });
});

describe('live messages of the Fleet and Providers pages', () => {
  it('parse fleet and providers', () => {
    const msg = (type: string, data: unknown): string => JSON.stringify({ type, data });
    expect(parseLiveMessage(msg('fleet', fleetFile))).toEqual({ type: 'fleet', data: FLEET });
    expect(parseLiveMessage(msg('providers', providersFile))).toEqual({ type: 'providers', data: PROVIDERS });
    expect(() => parseLiveMessage(msg('fleet', { workers: fleetFile.workers }))).toThrow(/tokens/);
  });
});
