import { describe, expect, it } from 'vitest';
import {
  CHART,
  accountCard,
  accountRoles,
  accountSettings,
  badTurnAction,
  breakerRule,
  breakerState,
  chartSummary,
  defaultAccount,
  ladderSteps,
  lanes,
  liveText,
  oversightToday,
  providersLead,
  rateChart,
  reasoningSetting,
  recent429s,
  roleLines,
  spendBanner,
  spendView,
  tiers,
} from './provider-model.ts';
import { PROVIDERS } from './test/demo.ts';
import { must } from './test/page.ts';
import type { Account, KeyView, LimiterSnapshot, ProviderView, ProvidersPage, RatePoint, Spend } from './types.ts';

const account = (id: string, page: ProvidersPage = PROVIDERS): Account => must(page.accounts.find((a) => a.id === id), id);
const limiter = (id: string): LimiterSnapshot => must(account(id).limiter);
const withLimiter = (id: string, patch: Partial<LimiterSnapshot>, history?: readonly RatePoint[]): Account => ({
  ...account(id),
  limiter: { ...limiter(id), ...patch },
  history: history ?? account(id).history,
});
const spend = (patch: Partial<Spend>): Spend => ({ ...must(PROVIDERS.spend[0]), ...patch });

describe('provider accounts', () => {
  it('shows first an account paused or with 429s, else the first', () => {
    expect(defaultAccount(PROVIDERS.accounts)).toBe('driftwood');
    const calm = PROVIDERS.accounts.map((a) => ({ ...a, history: a.history.map((p) => ({ ...p, rate_limited: 0 })) }));
    expect(defaultAccount(calm)).toBe('deepseek');
    expect(defaultAccount([{ ...must(calm[1]), limiter: { ...must(calm[1]?.limiter), paused_ms: 900 } }, ...calm])).toBe('driftwood');
    expect(defaultAccount([])).toBeNull();
  });

  it('names the roles whose models run on an account', () => {
    expect(accountRoles(PROVIDERS, 'deepseek')).toBe('overseer, masters and watchdogs');
    expect(accountRoles(PROVIDERS, 'driftwood')).toBe('workers');
    expect(accountRoles({ ...PROVIDERS, roles: PROVIDERS.roles.slice(0, 2) }, 'deepseek')).toBe('overseer and masters');
    expect(accountRoles(PROVIDERS, 'other')).toBe('no role');
  });

  it('cards each account with its streams, rate and how its last 30 minutes went', () => {
    expect(recent429s(account('driftwood'))).toBe(13);
    expect(accountCard(PROVIDERS, account('deepseek'))).toEqual({
      id: 'deepseek',
      env: 'DEEPSEEK_API_KEY',
      roles: 'overseer, masters and watchdogs',
      streams: 'streams 3 / 8',
      rate: '2 of 2 req/s',
      share: 38,
      note: 'No 429 in 30 min.',
      level: 'ok',
    });
    const dg = accountCard(PROVIDERS, account('driftwood'));
    expect([dg.streams, dg.rate, dg.share, dg.level]).toEqual(['streams 24 / 64', '3.6 of 4 req/s', 38, 'warn']);
    expect(dg.note).toBe('13 429s in 30 min, rate cut to 1.6/s 2 min ago.');
    const quiet = account('driftwood').history.map((p) => ({ ...p, rate_limited: 0 }));
    expect(accountCard(PROVIDERS, withLimiter('driftwood', {}, quiet)).note).toBe('Climbing back to 4/s after a 429.');
    expect(accountCard(PROVIDERS, withLimiter('driftwood', { paused_ms: 2500 })).note).toBe('Paused after a 429 for 2.5 s more.');
    expect(accountCard(PROVIDERS, withLimiter('driftwood', { last_cut: null })).note).toBe('13 429s in 30 min.');
    const off = accountCard({ ...PROVIDERS, providers: [] }, { ...account('deepseek'), limiter: null });
    expect([off.env, off.streams, off.rate, off.level, off.note]).toEqual([
      'no API key set',
      'streams —',
      'not in use',
      'off',
      'Not configured: it needs an endpoint and an API key.',
    ]);
  });

  it('says what an account does now and what its first waiting call waits for', () => {
    expect(liveText(account('driftwood'))).toBe('Now 24 streams open, 6 calls waiting to start: the first waits on the request rate.');
    expect(liveText(account('deepseek'))).toBe(
      'Now 3 streams open (3 for the control lane), 1 call waiting to start: the first waits for a free stream.',
    );
    expect(liveText(withLimiter('deepseek', { queued_control: 0, bound: null, in_use_control: 0 }))).toBe('Now 3 streams open, none waiting to start.');
    expect(liveText({ ...account('deepseek'), limiter: null })).toBe('Not in use: none of its providers has an endpoint and an API key.');
  });

  it('lists the settings, naming the key’s variable and never a value', () => {
    const set = accountSettings(PROVIDERS, account('driftwood'));
    expect(set.map((x) => [x.key, x.value])).toEqual([
      ['Endpoint', 'api.driftwood.example, eu.driftwood.example'],
      ['API key', 'DRIFTWOOD_API_KEY, DRIFTWOOD_API_KEY_2'],
      ['Models', 'qwen-3.8-max'],
      ['Context', '50,000 tokens in, 8,192 out'],
      ['Lane', 'Bulk: worker turns, after the control lane'],
      ['Reasoning', 'Off: reasoning is not sent back'],
      ['Key k1', 'DRIFTWOOD_API_KEY · api.driftwood.example'],
      ['Key k2', 'DRIFTWOOD_API_KEY_2 · eu.driftwood.example'],
      ['Max concurrency', '64 streams at once, 8 kept for the control lane'],
      ['Max request rate', '4 starts a second, burst 1'],
      ['Tokens per minute', 'no budget'],
      ['On a 429', 'The account pauses for the Retry-After, its start rate is cut a little, then climbs back once no 429 has come for a few seconds.'],
      ['Network profile', 'None: the controller calls the provider itself. The profiles are for what the agents reach.'],
    ]);
    expect(set.find((x) => x.key === 'API key')).toEqual({
      key: 'API key',
      value: 'DRIFTWOOD_API_KEY, DRIFTWOOD_API_KEY_2',
      mono: true,
      note: 'read from the controller’s environment; the panel never sees them',
    });
    expect(set.find((x) => x.key === 'Key k1')).toEqual({
      key: 'Key k1',
      value: 'DRIFTWOOD_API_KEY · api.driftwood.example',
      mono: true,
      note: 'ready · bills to driftwood · its own limiter · 24 in flight · 16 streams, weight 1 · limiter 24 of 48 streams, 1.6 of 2 req/s · does not send reasoning back',
    });
    expect(set.find((x) => x.key === 'Key k2')?.note).toBe(
      'quarantined after a refusal · bills to driftwood · its own limiter · 0 in flight · 8 streams, weight 2 · limiter 0 of 16 streams, 2 of 2 req/s · does not send reasoning back',
    );
    expect(accountSettings(PROVIDERS, account('deepseek')).find((x) => x.key === 'Reasoning')).toEqual({
      key: 'Reasoning',
      value: 'On automatically for DeepSeek’s API',
      note: 'DeepSeek’s own API (deepseek.com) needs it whenever tools are offered; send_reasoning is off in andaime.toml',
    });
    const shared: ProvidersPage = {
      ...PROVIDERS,
      providers: [
        must(PROVIDERS.providers[0]),
        {
          ...must(PROVIDERS.providers[0]),
          id: 'deepseek-b',
          host: '',
          api_key_env: null,
          ready: false,
          fast_model: 'ds-fast',
          sends_reasoning: false,
        },
        must(PROVIDERS.providers[1]),
      ],
    };
    const two = accountSettings(shared, { ...withLimiter('deepseek', { max_tpm: 100_000, tpm_available: 40_000 }), burst: 0 });
    expect(two.map((x) => x.key).slice(0, 7)).toEqual([
      'deepseek: Endpoint',
      'deepseek: API key',
      'deepseek: Models',
      'deepseek: Context',
      'deepseek: Lane',
      'deepseek: Reasoning',
      'deepseek-b: Endpoint',
    ]);
    expect(two.find((x) => x.key === 'deepseek-b: Endpoint')).toEqual({ key: 'deepseek-b: Endpoint', value: 'not set', mono: false });
    expect(two.find((x) => x.key === 'deepseek-b: API key')?.value).toBe('not set');
    expect(two.find((x) => x.key === 'deepseek-b: Models')?.value).toBe('deepseek-flash · fast: ds-fast');
    expect(two.find((x) => x.key === 'Max request rate')?.value).toBe('2 starts a second, burst rounded up from the rate');
    expect(two.find((x) => x.key === 'Tokens per minute')?.value).toBe('100,000 (40,000 free now)');
    expect(two.find((x) => x.key === 'Max concurrency')?.value).toBe('8 streams at once');
    const unset = accountSettings({ ...PROVIDERS, providers: [{ ...must(PROVIDERS.providers[0]), ready: false }] }, { ...account('deepseek'), limiter: null });
    expect(unset.find((x) => x.key === 'API key')?.note).toBe('not set in the controller’s environment');
    expect(unset.some((x) => x.key === 'Max concurrency')).toBe(false);
  });
});

const keyView = (over: Partial<KeyView>): KeyView => ({
  id: 'k1',
  api_key_env: 'P_KEY_1',
  host: 'api.p.example',
  rate_scope: 'key',
  billing_account: 'p',
  streams: 8,
  weight: 1,
  enabled: true,
  ready: true,
  quarantined: false,
  in_use: 0,
  limiter: null,
  sends_reasoning: false,
  ...over,
});

const providerView = (over: Partial<ProviderView> = {}): ProviderView => ({
  id: 'p',
  account: 'p',
  host: '',
  api_key_env: null,
  ready: true,
  lane: 'bulk',
  model: 'model-p',
  fast_model: null,
  context_window: 8000,
  max_tokens: 1000,
  breaker: { provider: 'p', open: false, turns: 0, bad: 0 },
  send_reasoning: false,
  sends_reasoning: false,
  keys: [],
  ...over,
});

const pooledPage = (over: Partial<ProviderView> = {}): ProvidersPage => ({
  ...PROVIDERS,
  accounts: [{ id: 'p', providers: ['p'], burst: 1, limiter: null, pool: null, history: [] }],
  providers: [providerView(over)],
  roles: [],
  spend: [],
});

describe('provider keys and reasoning', () => {
  it('derives the endpoint and API key variables from the key slots instead of showing not set', () => {
    const baseLimiter = must(PROVIDERS.accounts[0]?.limiter);
    const keys = [
      keyView({
        id: 'k1',
        api_key_env: 'P_KEY_1',
        host: 'api.p.example',
        in_use: 3,
        limiter: { ...baseLimiter, provider: 'p/k1', in_use: 3, max_concurrency: 8, rps: 1.5 },
      }),
      keyView({ id: 'k2', api_key_env: 'P_KEY_2', host: 'eu.p.example', streams: 4, weight: 2, rate_scope: 'account', quarantined: true }),
      keyView({ id: 'k3', api_key_env: 'P_KEY_3', host: 'api.p.example', streams: 2, enabled: false, ready: false }),
      keyView({ id: 'k4', api_key_env: 'P_KEY_4', host: '', ready: false }),
    ];
    const page = pooledPage({ keys });
    const a = must(page.accounts[0]);
    expect(accountCard(page, a).env).toBe('P_KEY_1, P_KEY_2, P_KEY_3, P_KEY_4');
    expect(accountCard(page, { ...a, limiter: null }).note).toBe('Not configured: none of its provider keys has an endpoint and an API key.');
    const set = accountSettings(page, a);
    expect(set.find((x) => x.key === 'Endpoint')).toEqual({
      key: 'Endpoint',
      value: 'api.p.example, eu.p.example',
      mono: true,
    });
    expect(set.find((x) => x.key === 'API key')).toEqual({
      key: 'API key',
      value: 'P_KEY_1, P_KEY_2, P_KEY_3, P_KEY_4',
      mono: true,
      note: 'read from the controller’s environment; the panel never sees them',
    });
    expect(set.some((x) => x.value === 'not set')).toBe(false);
    expect(set.find((x) => x.key === 'Key k1')?.note).toBe(
      'ready · bills to p · its own limiter · 3 in flight · 8 streams, weight 1 · limiter 3 of 8 streams, 1.5 of 2 req/s · does not send reasoning back',
    );
    expect(set.find((x) => x.key === 'Key k2')).toEqual({
      key: 'Key k2',
      value: 'P_KEY_2 · eu.p.example',
      mono: true,
      note: 'quarantined after a refusal · bills to p · shared account limiter · 0 in flight · 4 streams, weight 2 · no limiter · does not send reasoning back',
    });
    expect(set.find((x) => x.key === 'Key k3')?.note).toBe(
      'disabled · bills to p · its own limiter · 0 in flight · 2 streams, weight 1 · no limiter · does not send reasoning back',
    );
    expect(set.find((x) => x.key === 'Key k4')).toEqual({
      key: 'Key k4',
      value: 'P_KEY_4 · no endpoint',
      mono: true,
      note: 'not ready: endpoint or key variable not set · bills to p · its own limiter · 0 in flight · 8 streams, weight 1 · no limiter · does not send reasoning back',
    });
  });

  it('shows the effective reasoning pass-back, configured or automatic on deepseek.com', () => {
    expect(reasoningSetting(providerView({ send_reasoning: true, sends_reasoning: true }))).toEqual({
      key: 'Reasoning',
      value: 'On: reasoning goes back as reasoning_content',
      note: 'send_reasoning = true in andaime.toml',
    });
    expect(reasoningSetting(providerView({ send_reasoning: false, sends_reasoning: true }))).toEqual({
      key: 'Reasoning',
      value: 'On automatically for DeepSeek’s API',
      note: 'DeepSeek’s own API (deepseek.com) needs it whenever tools are offered; send_reasoning is off in andaime.toml',
    });
    expect(reasoningSetting(providerView())).toEqual({
      key: 'Reasoning',
      value: 'Off: reasoning is not sent back',
      note: 'Most providers reject the field; set send_reasoning = true in andaime.toml if this server needs it',
    });
    const deepseekKey = keyView({ id: 'd1', host: 'api.deepseek.com', sends_reasoning: true });
    const otherKey = keyView({ id: 'o1', host: 'api.other.example' });
    expect(reasoningSetting(providerView({ keys: [deepseekKey, keyView({ ...deepseekKey, id: 'd2', host: 'deepseek.com' })] })).value).toBe(
      'On automatically for DeepSeek’s API',
    );
    expect(reasoningSetting(providerView({ keys: [deepseekKey, otherKey] }))).toEqual({
      key: 'Reasoning',
      value: 'On for keys on deepseek.com, off for the others',
      note: 'Set send_reasoning = true in andaime.toml to send reasoning back to every key',
    });
    expect(reasoningSetting(providerView({ keys: [{ ...deepseekKey, enabled: false }, otherKey] })).value).toBe('Off: reasoning is not sent back');
    // Explicit keys exist but all are disabled: the controller sends no reasoning, so say Off.
    expect(reasoningSetting(providerView({ keys: [{ ...deepseekKey, enabled: false }] }))).toEqual({
      key: 'Reasoning',
      value: 'Off: reasoning is not sent back',
      note: 'Most providers reject the field; set send_reasoning = true in andaime.toml if this server needs it',
    });
    const set = accountSettings(pooledPage({ keys: [deepseekKey] }), must(pooledPage().accounts[0]));
    expect(set.find((x) => x.key === 'Key d1')?.note).toContain('sends reasoning back');
  });

  it('finds a provider under the account its keys bill to', () => {
    const keys = [
      keyView({ id: 'k1', api_key_env: 'P_MAIN', host: 'api.p.example', billing_account: 'p' }),
      keyView({ id: 'k2', api_key_env: 'P_SECOND', host: 'eu.p.example', billing_account: 'second', sends_reasoning: true }),
    ];
    const page = pooledPage({ keys });
    const main = must(page.accounts[0]);
    const second = { ...main, id: 'second', providers: ['p'] };
    const split: ProvidersPage = { ...page, accounts: [main, second] };
    expect(accountCard(split, second).env).toBe('P_SECOND');
    const set = accountSettings(split, second);
    expect(set.find((x) => x.key === 'Endpoint')).toEqual({ key: 'Endpoint', value: 'eu.p.example', mono: true });
    expect(set.find((x) => x.key === 'API key')?.value).toBe('P_SECOND');
    expect(set.find((x) => x.key === 'Key k1')).toBeUndefined();
    expect(set.find((x) => x.key === 'Key k2')?.note).toContain('sends reasoning back');
  });
});

describe('the rate chart', () => {
  it('draws the allowed rate as steps, the used rate as a line, and marks the minutes with 429s', () => {
    const g = must(rateChart(account('driftwood').history, 4));
    expect(g.yMax).toBeCloseTo(4.6);
    expect(g.top).toBe(31.2);
    expect(g.allowed.startsWith(`M${CHART.left} 31.2H28.1V31.2`)).toBe(true);
    // The cut to 3.6 at the 18th minute.
    expect(g.allowed).toContain('H350.3V42.7');
    expect(g.used.split(' ')).toHaveLength(30);
    expect(g.used.split(' ')[0]).toBe('8,94.3');
    expect(g.cuts).toEqual([350.3, 451, 551.7]);
    expect(rateChart(account('driftwood').history.slice(0, 1), 2)).toBeNull();
    const idle = must(rateChart([{ at: 0, rps: 0, used_rps: 0, rate_limited: 0 }, { at: 1, rps: 0, used_rps: 0, rate_limited: 0 }], 0));
    expect(idle.top).toBe(CHART.bottom);
  });

  it('puts the chart in words', () => {
    expect(chartSummary(account('driftwood'))).toBe(
      'Over the last 30 minutes the allowed rate was between 3.6 and 4 requests a second, 1.9 used on average, with 429s in 3 minutes. Now 3.6.',
    );
    expect(chartSummary(account('deepseek'))).toBe('Over the last 30 minutes the allowed rate was 2 requests a second, 0.6 used on average, with no 429. Now 2.');
    expect(chartSummary({ ...account('deepseek'), history: [] })).toBe('Not enough history yet.');
  });
});

describe('lanes and models', () => {
  it('shows each account’s pool as a lane, the control lane first', () => {
    expect(lanes(PROVIDERS)).toEqual([
      {
        account: 'deepseek',
        lane: 'control',
        title: 'Control lane · deepseek',
        text: '4 of 4 streams in use',
        share: 100,
        reserve: null,
        waiting: '1 turn waiting: 1 control; the longest for 1.2 s.',
      },
      {
        account: 'driftwood',
        lane: 'bulk',
        title: 'Bulk lane · driftwood',
        text: '24 of 24 streams in use',
        share: 100,
        reserve: { n: 8, used: 0 },
        waiting: '14 turns waiting: 3 on the critical path, 9 normal, 2 improvement; the longest for 42 s.',
      },
    ]);
    const idle = PROVIDERS.accounts.map((a) => ({ ...a, pool: a.pool && { ...a.pool, waiting: { control: 0, path: 0, normal: 0, improve: 0 }, longest_wait_ms: 0 } }));
    expect(lanes({ ...PROVIDERS, accounts: idle }).map((l) => l.waiting)).toEqual(['No turn waiting for a stream.', 'No turn waiting for a stream.']);
    expect(lanes({ ...PROVIDERS, providers: PROVIDERS.providers.map((p) => ({ ...p, ready: false })) })).toEqual([]);
  });

  it('says who calls which model, with fallbacks and what changed today', () => {
    expect(roleLines(PROVIDERS.roles)).toEqual([
      { role: 'Overseer', model: 'deepseek-flash on deepseek', more: '', state: 'ok', note: '' },
      { role: 'Masters', model: 'deepseek-flash on deepseek', more: '', state: 'ok', note: '' },
      { role: 'Watchdogs', model: 'deepseek-flash on deepseek', more: '', state: 'ok', note: '' },
      { role: 'Workers', model: 'qwen-3.8-max on driftwood', more: 'fallback qwen-4-max on driftwood', state: 'ok', note: '' },
    ]);
    const changed = roleLines([
      { role: 'master', main: { provider: 'deepseek', model: 'deepseek-flash' }, fallback: null, rescue: { provider: 'x', model: 'big' }, state: 'moved' },
      { role: 'watchdog', main: null, fallback: null, rescue: null, state: 'not_configured' },
    ]);
    expect(changed[0]?.more).toBe('rescue big on x');
    expect(changed[0]?.note).toBe('moved to the worker model: its provider is past the day’s cap');
    expect(changed[1]?.model).toBe('none');
    expect(changed[1]?.note).toBe('not configured in andaime.toml');
  });
});

describe('spend', () => {
  it('shows the day against its target and cap, and the balance', () => {
    expect(spendView(must(PROVIDERS.spend[0]), () => '00:00')).toEqual({
      provider: 'deepseek',
      title: '$2.31 of a $2.00 target',
      cap: 'cap $5.00',
      share: 46,
      targetAt: 40,
      state: 'warn',
      balance: '$31.20 left at the last check, 00:00.',
    });
    expect(spendView(spend({ balance: null }), () => '').balance).toBe('The provider reports no balance.');
    expect(spendView(spend({ balance_checked_at: null }), () => 'never').balance).toBe('$31.20 left at the last check.');
    const over = spendView(spend({ dollars: 7, cap: 0 }), () => '');
    expect([over.share, over.targetAt]).toEqual([100, 100]);
  });

  it('warns past the target, and more at the cap', () => {
    expect(spendBanner(PROVIDERS.spend)).toEqual({
      title: 'deepseek is past today’s target.',
      detail: '$2.31 of a $2.00 target; at $5.00 this account is skipped and the role keeps its other pool routes.',
    });
    expect(spendBanner([spend({ state: 'warn' }), spend({ provider: 'b', dollars: 5, state: 'capped' })])).toEqual({
      title: 'b is at today’s cap.',
      detail: '$5.00 of $5.00: this account is skipped until 00:00 UTC and the role keeps its other pool routes. With no route left, masters use the worker model, watchdogs use rules only, and the overseer waits.',
    });
    expect(spendBanner([spend({ state: 'normal' })])).toBeNull();
  });
});

describe('bad turns and the ladder', () => {
  it('says what the agent loop does about each kind', () => {
    const ladder = PROVIDERS.ladder;
    const kinds = [
      'failed request',
      'refused request',
      'context overflow',
      'dropped stream',
      'empty reply',
      'asked instead of acting',
      'blocked by the content filter',
      'cut off by the output limit',
      'runaway reply',
      'model over its usage limit',
      'something new',
    ];
    expect(kinds.map((k) => badTurnAction(k, ladder))).toEqual([
      'Retried at once, then one second later per attempt.',
      'The history is compacted and the turn tried again; then the rescue model.',
      'The history is compacted and the turn tried again; then the rescue model.',
      'Retried at once, then one second later per attempt.',
      'Retried at once, then one second later per attempt.',
      'Retried with a tool call required; the second time also with a reminder to go on.',
      'Retried; after 3 in a row, the rescue model.',
      'Retried with more room to answer and a request for smaller steps.',
      'Retried at once, then one second later per attempt.',
      'The role’s fallback model at once; without one, it waits as the provider asks.',
      'Retried; after 5, compacted, rescued or parked.',
    ]);
  });

  it('lists the six steps of the ladder with the configured numbers', () => {
    const steps = ladderSteps(PROVIDERS.ladder);
    expect(steps.map((s) => s.name)).toEqual(['Retry', 'Continue', 'Fallback', 'Compact', 'Rescue', 'Park']);
    expect(steps[0]?.text).toContain('up to 5 retries');
    expect(steps[4]?.text).toContain('3 content-filter stops in a row');
    expect(ladderSteps({ max_retries: 1, filter_streak: 1 })[0]?.text).toContain('up to 1 retry.');
  });

  it('words the breaker’s rule and each provider’s breaker', () => {
    expect(breakerRule(PROVIDERS.breaker)).toBe(
      'Opens when 20% of a provider’s turns in 2 min fail for its own reasons (at least 10 turns); then one probe every 30 s until one succeeds.',
    );
    const [ds, dg] = PROVIDERS.providers;
    expect(breakerState(must(ds))).toBe('deepseek: closed, 1 bad of 41 turns in the window');
    expect(breakerState({ ...must(dg), breaker: { provider: 'driftwood', open: true, turns: 30, bad: 9 } })).toBe(
      'driftwood: open, turns wait for a probe, 9 bad of 30 turns in the window',
    );
    expect(breakerState({ ...must(ds), breaker: null })).toBe('deepseek: not in use');
  });
});

describe('oversight', () => {
  it('describes the three tiers from the settings and the roles’ models', () => {
    expect(tiers(PROVIDERS)).toEqual([
      {
        tag: 'Tier 0 · milliseconds',
        title: 'Rules in code',
        text: 'The same tool error 3 times, no passing test or file change in 20 min, the same edit undone 3 times, a write outside the lease: each raises a flag, with no model call.',
        note: '',
      },
      {
        tag: 'Tier 1 · seconds',
        title: 'Fast watchdogs, 3 lenses',
        text: 'Each flag is judged in parallel for progress, scope and safety on deepseek-flash; 2 votes pause the agent and call the overseer.',
        note: '',
      },
      {
        tag: 'Tier 2 · 20 to 60 seconds',
        title: 'Strong overseer',
        text: 'Decides on every pause, on deepseek-flash, and reviews the whole run every 15 min.',
        note: '',
      },
    ]);
    const capped: ProvidersPage = {
      ...PROVIDERS,
      roles: PROVIDERS.roles.flatMap((r) => (r.role === 'overseer' ? [] : [r.role === 'watchdog' ? { ...r, state: 'over_budget' as const } : r])),
      oversight: { ...PROVIDERS.oversight, lenses: [] },
    };
    const [, t1, t2] = tiers(capped);
    expect(t1?.title).toBe('Fast watchdogs, 0 lenses');
    expect(t1?.text).toContain('for no lens on deepseek-flash');
    expect(t1?.note).toBe('over budget: waiting for the next UTC day');
    expect(t2?.text).toContain('on no model');
    expect(t2?.note).toBe('not configured in andaime.toml');
  });

  it('counts today’s flags and pauses', () => {
    expect(oversightToday(PROVIDERS.oversight)).toBe('Today: 23 flags judged; 14 paused an agent and went to the overseer.');
    expect(oversightToday({ ...PROVIDERS.oversight, today: { flags: 0, pauses: 0 } })).toBe('Today: no flag yet.');
  });

  it('leads the page with how a call starts and how many accounts are in use', () => {
    expect(providersLead(PROVIDERS)).toMatch(/per-minute budget, if it has one\. 2 accounts in use\.$/);
    expect(providersLead({ ...PROVIDERS, accounts: [account('deepseek'), { ...account('driftwood'), limiter: null }] })).toMatch(/1 account in use of 2\.$/);
    expect(providersLead({ ...PROVIDERS, accounts: [] })).toMatch(/No provider is configured yet: add one to andaime\.toml\.$/);
  });
});
