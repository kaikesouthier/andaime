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
  recent429s,
  roleLines,
  spendBanner,
  spendView,
  tiers,
} from './provider-model.ts';
import { PROVIDERS } from './test/demo.ts';
import { must } from './test/page.ts';
import type { Account, LimiterSnapshot, ProvidersPage, RatePoint, Spend } from './types.ts';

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
    expect([dg.streams, dg.rate, dg.share, dg.level]).toEqual(['streams 24 / 64', '1.6 of 2 req/s', 38, 'warn']);
    expect(dg.note).toBe('13 429s in 30 min, rate cut to 1.6/s 2 min ago.');
    const quiet = account('driftwood').history.map((p) => ({ ...p, rate_limited: 0 }));
    expect(accountCard(PROVIDERS, withLimiter('driftwood', {}, quiet)).note).toBe('Climbing back to 2/s after a 429.');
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
      ['Endpoint', 'api.driftwood.example'],
      ['API key', 'DRIFTWOOD_API_KEY'],
      ['Models', 'qwen-3.8-max'],
      ['Context', '50,000 tokens in, 8,192 out'],
      ['Lane', 'Bulk: worker turns, after the control lane'],
      ['Max concurrency', '64 streams at once, 4 kept for the control lane'],
      ['Max request rate', '2 starts a second, burst 1'],
      ['Tokens per minute', 'no budget'],
      ['On a 429', 'The account pauses for the Retry-After, its start rate is cut a little, then climbs back once no 429 has come for a few seconds.'],
      ['Network profile', 'None: the controller calls the provider itself. The profiles are for what the agents reach.'],
    ]);
    const shared: ProvidersPage = {
      ...PROVIDERS,
      providers: [
        must(PROVIDERS.providers[0]),
        { ...must(PROVIDERS.providers[0]), id: 'deepseek-b', host: '', api_key_env: null, ready: false, fast_model: 'ds-fast' },
        must(PROVIDERS.providers[1]),
      ],
    };
    const two = accountSettings(shared, { ...withLimiter('deepseek', { max_tpm: 100_000, tpm_available: 40_000 }), burst: 0 });
    expect(two.map((x) => x.key).slice(0, 6)).toEqual(['deepseek: Endpoint', 'deepseek: API key', 'deepseek: Models', 'deepseek: Context', 'deepseek: Lane', 'deepseek-b: Endpoint']);
    expect(two.find((x) => x.key === 'deepseek-b: Endpoint')).toEqual({ key: 'deepseek-b: Endpoint', value: 'not set', mono: false });
    expect(two.find((x) => x.key === 'deepseek-b: API key')?.value).toBe('not set');
    expect(two.find((x) => x.key === 'deepseek-b: Models')?.value).toBe('deepseek-flash · fast: ds-fast');
    expect(two.find((x) => x.key === 'Max request rate')?.value).toBe('2 starts a second, burst rounded up from the rate');
    expect(two.find((x) => x.key === 'Tokens per minute')?.value).toBe('100,000 (40,000 free now)');
    expect(two.find((x) => x.key === 'Max concurrency')?.value).toBe('8 streams at once');
    const unset = accountSettings({ ...PROVIDERS, providers: [{ ...must(PROVIDERS.providers[0]), ready: false }] }, { ...account('deepseek'), limiter: null });
    expect(set.find((x) => x.key === 'API key')).toEqual({
      key: 'API key',
      value: 'DRIFTWOOD_API_KEY',
      mono: true,
      note: 'read from the controller’s environment; the panel never sees it',
    });
    expect(unset.find((x) => x.key === 'API key')?.note).toBe('not set in the controller’s environment');
    expect(unset.some((x) => x.key === 'Max concurrency')).toBe(false);
  });
});

describe('the rate chart', () => {
  it('draws the allowed rate as steps, the used rate as a line, and marks the minutes with 429s', () => {
    const g = must(rateChart(account('driftwood').history, 2));
    expect(g.yMax).toBeCloseTo(2.3);
    expect(g.top).toBe(31.2);
    expect(g.allowed.startsWith(`M${CHART.left} 31.2H28.1V31.2`)).toBe(true);
    // The cut to 1.6 at the 18th minute.
    expect(g.allowed).toContain('H350.3V54.2');
    expect(g.used.split(' ')).toHaveLength(30);
    expect(g.used.split(' ')[0]).toBe('8,42.7');
    expect(g.cuts).toEqual([350.3, 451, 551.7]);
    expect(rateChart(account('driftwood').history.slice(0, 1), 2)).toBeNull();
    const idle = must(rateChart([{ at: 0, rps: 0, used_rps: 0, rate_limited: 0 }, { at: 1, rps: 0, used_rps: 0, rate_limited: 0 }], 0));
    expect(idle.top).toBe(CHART.bottom);
  });

  it('puts the chart in words', () => {
    expect(chartSummary(account('driftwood'))).toBe(
      'Over the last 30 minutes the allowed rate was between 1.6 and 2 requests a second, 1.9 used on average, with 429s in 3 minutes. Now 1.6.',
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
        reserve: { n: 4, used: 0 },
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
