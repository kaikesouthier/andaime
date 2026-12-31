import { afterEach, describe, expect, it } from 'vitest';
import { createProviders } from './providers.ts';
import { PROVIDERS } from './test/demo.ts';
import { DEMO } from './test/fixtures.ts';
import { $, $$, appState, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { ProvidersPage } from './types.ts';

afterEach(() => {
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx = testContext('/providers', over);
  const page = createProviders(ctx);
  document.body.replaceChildren(page.el);
  const card = (id: string): HTMLButtonElement => must($$(page.el, '.acard').find((c) => c.querySelector('.ac-name')?.textContent === id) as HTMLButtonElement | undefined, id);
  const section = (heading: string): HTMLElement => must($$(page.el, 'section').find((s) => s.querySelector('h2')?.textContent === heading), heading);
  return { ctx, page, card, section };
}

const loaded = (providers: ProvidersPage = PROVIDERS) => appState({ providers, overview: DEMO });
const shownText = (el: Element): string[] => $$(el, 'dt').map((dt) => `${visibleText(dt)}: ${visibleText(dt.nextElementSibling)}`);

describe('Providers page', () => {
  it('shows skeletons with the final layout while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect($(t.page.el, '.accounts').getAttribute('aria-busy')).toBe('true');
    expect(isHidden($(t.page.el, '.acards.busy'))).toBe(false);
    for (const sel of ['.pv-set', '.pv-lanes', '.pv-spend', '.pv-bad', '.oversight']) {
      expect($(t.page.el, sel).getAttribute('aria-busy')).toBe('true');
      expect($(t.page.el, sel).classList.contains('busy')).toBe(true);
    }
    expect(isHidden($(t.page.el, '.banner'))).toBe(true);
  });

  it('cards every account, with the one that had 429s picked, without writing it in the address', () => {
    const t = setup();
    t.page.update(loaded());
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/^Every model call takes a stream from its account/);
    expect($$(t.page.el, '.acard:not(.busy *)').map((c) => [visibleText(c), c.getAttribute('aria-pressed')])).toEqual([
      ['deepseek DEEPSEEK_API_KEY overseer, masters and watchdogs streams 3 / 8 2 of 2 req/s No 429 in 30 min.', 'false'],
      ['driftwood DRIFTWOOD_API_KEY, DRIFTWOOD_API_KEY_2 workers streams 24 / 64 3.6 of 4 req/s 13 429s in 30 min, rate cut to 1.6/s 2 min ago.', 'true'],
    ]);
    expect($(t.card('driftwood'), '.ac-note').className).toBe('ac-note an-warn');
    expect($(t.card('driftwood'), '.fill').style.width).toBe('38%');
    expect(visibleText($(t.page.el, '.pv-set h2'))).toBe('driftwood settings');
    expect(t.ctx.setParam).not.toHaveBeenCalled();
  });

  it('picks an account and writes it in the address', () => {
    const t = setup();
    t.page.update(loaded());
    t.card('deepseek').click();
    expect(t.ctx.setParam).toHaveBeenCalledWith('account', 'deepseek');
    expect(t.card('deepseek').getAttribute('aria-pressed')).toBe('true');
    expect(t.card('driftwood').getAttribute('aria-pressed')).toBe('false');
    expect(visibleText($(t.page.el, '.pv-set h2'))).toBe('deepseek settings');
    expect(visibleText($(t.page.el, '.pv-live'))).toBe('Now 3 streams open (3 for the control lane), 1 call waiting to start: the first waits for a free stream.');
  });

  it('shows the account’s settings, naming the key’s variable only, and its live state', () => {
    const t = setup({ search: 'account=driftwood' });
    t.page.update(loaded());
    const set = $(t.page.el, '.pv-set');
    const rows = shownText($(set, 'dl.set:not([aria-hidden])'));
    expect(rows.slice(0, 3)).toEqual([
      'Endpoint: api.driftwood.example, eu.driftwood.example',
      'API key: DRIFTWOOD_API_KEY, DRIFTWOOD_API_KEY_2 read from the controller’s environment; the panel never sees them',
      'Models: qwen-3.8-max',
    ]);
    expect(rows).toContain(
      'Reasoning: Off: reasoning is not sent back Most providers reject the field; set send_reasoning = true in andaime.toml if this server needs it',
    );
    expect(rows.find((r) => r.startsWith('Key k1:'))).toContain('DRIFTWOOD_API_KEY · api.driftwood.example');
    expect(rows.find((r) => r.startsWith('Key k2:'))).toContain('DRIFTWOOD_API_KEY_2 · eu.driftwood.example');
    expect(rows.find((r) => r.startsWith('Key k2:'))).toContain('quarantined after a refusal');
    expect($(set, 'dd .mono').textContent).toBe('api.driftwood.example, eu.driftwood.example');
    expect(visibleText($(set, '.pv-live'))).toBe('Now 24 streams open, 6 calls waiting to start: the first waits on the request rate.');
    expect(visibleText(set)).toContain('to add or change one, edit [providers] there and restart it.');
  });

  it('shows a key pool’s endpoints, keys and effective reasoning without false not-set warnings', () => {
    const base = must(PROVIDERS.providers[0]);
    const pooled: ProvidersPage = {
      ...PROVIDERS,
      providers: [
        {
          ...base,
          host: '',
          api_key_env: null,
          send_reasoning: false,
          sends_reasoning: true,
          keys: [
            {
              id: 'k1',
              api_key_env: 'DEEPSEEK_API_KEY',
              host: 'api.deepseek.com',
              rate_scope: 'key',
              billing_account: 'deepseek',
              streams: 4,
              weight: 1,
              enabled: true,
              ready: true,
              quarantined: false,
              in_use: 2,
              sends_reasoning: true,
              limiter: must(PROVIDERS.accounts[0]?.limiter),
            },
          ],
        },
        ...PROVIDERS.providers.slice(1),
      ],
    };
    const t = setup({ search: 'account=deepseek' });
    t.page.update(loaded(pooled));
    expect(visibleText(t.card('deepseek'))).toContain('DEEPSEEK_API_KEY');
    expect(visibleText(t.card('deepseek'))).not.toContain('no API key set');
    const set = $(t.page.el, '.pv-set');
    const rows = shownText($(set, 'dl.set:not([aria-hidden])'));
    expect(rows.slice(0, 3)).toEqual([
      'Endpoint: api.deepseek.com',
      'API key: DEEPSEEK_API_KEY read from the controller’s environment; the panel never sees it',
      'Models: deepseek-flash',
    ]);
    expect(rows.find((r) => r.startsWith('Reasoning:'))).toContain('On automatically for DeepSeek’s API');
    expect(rows.find((r) => r.startsWith('Reasoning:'))).toContain('deepseek.com');
    expect(rows.find((r) => r.startsWith('Key k1:'))).toContain('DEEPSEEK_API_KEY · api.deepseek.com');
    expect(rows.find((r) => r.startsWith('Key k1:'))).toContain('sends reasoning back');
    expect(visibleText(set)).not.toContain('not set');
    expect(visibleText(set)).not.toContain('no API key set');
  });

  it('draws the last 30 minutes of the allowed rate, with the 429s, and words it for screen readers', () => {
    const t = setup({ search: 'account=driftwood' });
    t.page.update(loaded());
    const fig = $(t.page.el, '.rfig');
    expect(visibleText($(fig, 'figcaption'))).toBe('Allowed request rate, last 30 minutes');
    expect($(fig, 'svg').getAttribute('aria-hidden')).toBe('true');
    expect($(fig, '.rc-allowed').getAttribute('d')).toMatch(/^M8 31\.2H28\.1V31\.2/);
    expect($(fig, '.rc-used').getAttribute('points')?.split(' ')).toHaveLength(30);
    expect($$(fig, '.rc-cuts line').map((l) => l.getAttribute('x1'))).toEqual(['350.3', '451', '551.7']);
    expect($(fig, '.rc-top').getAttribute('y1')).toBe('31.2');
    expect(visibleText($(fig, '.rc-max'))).toBe('4/s');
    expect($(fig, '.rc-max').style.getPropertyValue('--y')).toBe('18.4%');
    expect(visibleText($(fig, '.sr-only'))).toMatch(/^Over the last 30 minutes the allowed rate was between 3\.6 and 4/);
    expect(isHidden($(fig, 'p.note'))).toBe(true);

    t.page.update(loaded({ ...PROVIDERS, accounts: PROVIDERS.accounts.map((a) => ({ ...a, history: [] })) }));
    expect(isHidden($(fig, '.rchart'))).toBe(true);
    expect(isHidden($(fig, '.rc-legend'))).toBe(true);
    expect(visibleText($(fig, 'p.note'))).toBe('Not enough history yet: a point is added every minute.');
  });

  it('says when an account is not set up, and falls back from a stale account in the address', () => {
    const t = setup({ search: 'account=deepseek' });
    t.page.update(loaded({ ...PROVIDERS, accounts: PROVIDERS.accounts.map((a) => (a.id === 'deepseek' ? { ...a, limiter: null, pool: null } : a)) }));
    expect(visibleText($(t.card('deepseek'), '.ac-note'))).toBe('Not configured: it needs an endpoint and an API key.');
    expect(isHidden($(t.page.el, '.rchart'))).toBe(true);

    const stale = setup({ search: 'account=other' });
    stale.page.update(loaded());
    expect(stale.ctx.setParam).toHaveBeenCalledWith('account', 'driftwood');
    expect(stale.card('driftwood').getAttribute('aria-pressed')).toBe('true');
    expect(visibleText($(stale.page.el, '.pv-set h2'))).toBe('driftwood settings');

    const gone = setup({ search: 'account=other' });
    gone.page.update(loaded({ ...PROVIDERS, accounts: [], providers: [], spend: [] }));
    expect(gone.ctx.setParam).toHaveBeenCalledWith('account', null);
    expect(visibleText($(gone.page.el, '.pv-set .empty'))).toBe('Pick an account above.');
  });

  it('shows the lanes, with the streams kept for the control lane, and who calls which model', () => {
    const t = setup({ demo: true });
    t.page.update(loaded());
    const lanes = t.section('Lanes');
    expect($$(lanes, '.lanes li').map((l) => visibleText($(l, '.ln-h')))).toEqual([
      'Control lane · deepseek 4 of 4 streams in use',
      'Bulk lane · driftwood 24 of 24 streams in use',
    ]);
    const bulk = must($$(lanes, '.lanes li')[1]);
    expect($$(bulk, '.sq span')).toHaveLength(8);
    expect(visibleText($(bulk, '.ln-res'))).toBe('8 kept for the control lane, 0 in use');
    expect(isHidden($(must($$(lanes, '.lanes li')[0]), '.ln-res'))).toBe(true);
    expect($(lanes, 'a').getAttribute('href')).toBe('/tasks?demo');
    expect(shownText($(lanes, 'dl.roles'))).toEqual([
      'Overseer: deepseek-flash on deepseek',
      'Masters: deepseek-flash on deepseek',
      'Watchdogs: deepseek-flash on deepseek',
      'Workers: qwen-3.8-max on driftwood fallback qwen-4-max on driftwood',
    ]);
    t.page.update(loaded({ ...PROVIDERS, roles: PROVIDERS.roles.map((r) => (r.role === 'master' ? { ...r, state: 'moved' } : r)) }));
    expect(shownText($(lanes, 'dl.roles'))[1]).toBe('Masters: deepseek-flash on deepseek moved to the worker model: its provider is past the day’s cap');
  });

  it('shows the day’s spend with its target and cap, and a banner past the target', () => {
    const t = setup({ demo: true });
    t.page.update(loaded());
    const spend = t.section('Spend today');
    expect(visibleText($(spend, '.spend li'))).toBe('deepseek Past target $2.31 of a $2.00 target cap $5.00 $31.20 left at the last check, 00:00.');
    expect($(spend, '.badge').className).toBe('badge b-paused');
    expect($(spend, '.fill').style.width).toBe('46%');
    expect($(spend, '.sp-target').style.getPropertyValue('--at')).toBe('40%');
    expect(visibleText($(t.page.el, '.banner'))).toBe('deepseek is past today’s target. $2.31 of a $2.00 target; at $5.00 this account is skipped and the role keeps its other pool routes.');

    t.page.update(loaded({ ...PROVIDERS, spend: [] }));
    expect(isHidden($(t.page.el, '.banner'))).toBe(true);
    expect(visibleText(spend)).toContain('No provider has a daily budget.');
  });

  it('shows today’s bad turns, what Andaime does about each, the ladder and the breakers', () => {
    const t = setup();
    t.page.update(loaded());
    const bad = t.section('Bad answers and retries');
    expect($$(bad, '.tile').map((x) => visibleText(x))).toEqual([
      'Bad turns today 1,429',
      'Fixed by the ladder 1,421 · 99%',
      'Parked for the owner 8',
      'Breakers open 0 of 2',
    ]);
    const rows = $$(bad, 'tbody tr').map((r) => visibleText(r));
    expect(rows).toHaveLength(7);
    expect(rows[0]).toBe('asked instead of acting 412 · 29% Retried with a tool call required; the second time also with a reminder to go on.');
    expect($$(bad, '.ladder li').map((l) => visibleText($(l, 'strong')))).toEqual(['Retry', 'Continue', 'Fallback', 'Compact', 'Rescue', 'Park']);
    expect(shownText($(bad, 'dl.set'))).toEqual([
      'Retries before compacting: 5',
      'Content-filter stops before rescue: 3',
      'Circuit breaker: Opens when 20% of a provider’s turns in 2 min fail for its own reasons (at least 10 turns); then one probe every 30 s until one succeeds.',
      'Breakers now: deepseek: closed, 1 bad of 41 turns in the window; driftwood: closed, 9 bad of 212 turns in the window',
    ]);

    const quiet = { ...PROVIDERS.bad_turns, today: 0, kinds: [], fixed: 0, parked: 0 };
    const open = PROVIDERS.providers.map((p) => (p.id === 'driftwood' ? { ...p, breaker: { provider: 'driftwood', open: true, turns: 20, bad: 9 } } : p));
    t.page.update(loaded({ ...PROVIDERS, bad_turns: quiet, providers: open }));
    expect(isHidden($(bad, 'table'))).toBe(true);
    expect(visibleText(bad)).toContain('No bad turn today.');
    expect(visibleText(must($$(bad, '.tile')[1]))).toBe('Fixed by the ladder 0');
    expect(must($$(bad, '.tile')[3]).classList.contains('is-bad')).toBe(true);
  });

  it('shows the three oversight tiers and today’s count', () => {
    const t = setup();
    t.page.update(loaded());
    const ov = $(t.page.el, '.oversight');
    expect($$(ov, '.tiers li').map((l) => visibleText($(l, '.tier-tag')))).toEqual(['Tier 0 · milliseconds', 'Tier 1 · seconds', 'Tier 2 · 20 to 60 seconds']);
    expect(visibleText($(ov, '.tiers li:nth-child(2) strong'))).toBe('Fast watchdogs, 3 lenses');
    expect($$(ov, '.tier-note').every((n) => isHidden(n))).toBe(true);
    expect(visibleText($(ov, '.ov-today'))).toBe('Today: 23 flags judged; 14 paused an agent and went to the overseer.');
    t.page.update(loaded({ ...PROVIDERS, roles: PROVIDERS.roles.map((r) => (r.role === 'watchdog' ? { ...r, state: 'over_budget' } : r)) }));
    expect(visibleText($(ov, '.tiers li:nth-child(2) .tier-note'))).toBe('over budget: waiting for the next UTC day');
  });

  it('says when no provider is configured', () => {
    const t = setup();
    t.page.update(loaded({ ...PROVIDERS, accounts: [], providers: [], spend: [] }));
    expect(visibleText($(t.page.el, '.accounts .empty'))).toMatch(/^No provider in andaime\.toml yet/);
    expect(visibleText($(t.page.el, '.pv-set .empty'))).toBe('Pick an account above.');
    expect(visibleText(t.section('Lanes'))).toContain('No account is in use yet.');
  });

  it('shows the error banner with Retry when the providers cannot load', () => {
    const t = setup();
    t.page.update(appState({ providersError: 'The controller answered 500.' }));
    expect(visibleText($(t.page.el, '.alert'))).toBe('Could not load the providers. The controller answered 500. Retry');
    $(t.page.el, '.alert button').click();
    expect(t.ctx.retry).toHaveBeenCalled();
  });

  it('leaves the page as it is when only the overview changes', () => {
    const t = setup();
    const state = loaded();
    t.page.update(state);
    const env = $(t.card('driftwood'), '.ac-env');
    env.textContent = 'changed by hand';
    t.page.update({ ...state, overview: { ...DEMO, elapsed_ms: 1 } });
    expect(env.textContent).toBe('changed by hand');
    t.page.update({ ...state, providers: { ...PROVIDERS } });
    expect(env.textContent).toBe('DRIFTWOOD_API_KEY, DRIFTWOOD_API_KEY_2');
  });
});
