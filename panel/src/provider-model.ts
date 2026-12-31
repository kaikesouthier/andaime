// What the Providers and limits page shows, worked out from the controller's data: each account's
// card, its settings and live state, the rate chart's geometry, the lanes, who calls which model,
// the day's spend, the bad turns with what Andaime does about each, and the oversight tiers. Pure.

import { fmtCount, fmtDollars, fmtNum, fmtSpan, fmtWait, pct, plural } from './format.ts';
import type {
  Account,
  Bound,
  KeyView,
  LadderSettings,
  ModelRef,
  ModelRole,
  ProviderView,
  ProvidersPage,
  RatePoint,
  RoleState,
  RoleView,
  Spend,
} from './types.ts';

/** The account shown when none is picked: the first one paused or with a 429 in 30 min, else the first. */
export function defaultAccount(accounts: readonly Account[]): string | null {
  return (accounts.find((a) => (a.limiter?.paused_ms ?? 0) > 0 || recent429s(a) > 0) ?? accounts[0])?.id ?? null;
}

export const ROLE_LABEL: Readonly<Record<ModelRole, string>> = {
  overseer: 'Overseer',
  desk: 'Desk',
  master: 'Masters',
  watchdog: 'Watchdogs',
  worker: 'Workers',
};

/** The providers billing to an account, by their own account or any of their keys'. */
export function accountProviders(page: ProvidersPage, account: string): ProviderView[] {
  return page.providers.filter(
    (p) => p.account === account || (p.keys ?? []).some((k) => k.billing_account === account),
  );
}

/** A provider's keys that bill to `account`, or all its keys when no account is given. */
function providerKeys(p: ProviderView, account?: string): readonly KeyView[] {
  const keys = p.keys ?? [];
  if (account === undefined || keys.length === 0) return keys;
  const mine = keys.filter((k) => k.billing_account === account);
  return mine.length > 0 ? mine : keys;
}

/** The API key variable names a provider uses: its keys', else the provider's own. */
function providerEnvNames(p: ProviderView, account?: string): string[] {
  const keys = providerKeys(p, account);
  const names = keys.length > 0 ? keys.map((k) => k.api_key_env) : [p.api_key_env];
  return [...new Set(names.filter((n): n is string => n !== null))];
}

/** The endpoint hosts a provider uses: its keys' (resolved) hosts, else the provider's own. */
function providerHosts(p: ProviderView, account?: string): string[] {
  const keys = providerKeys(p, account);
  const hosts = keys.length > 0 ? keys.map((k) => k.host) : [p.host];
  return [...new Set(hosts.filter((h) => h !== ''))];
}

/** "a, b and c" */
function andList(items: readonly string[]): string {
  if (items.length <= 1) return items.join('');
  return `${items.slice(0, -1).join(', ')} and ${items[items.length - 1] ?? ''}`;
}

/** The roles whose main model runs on an account: "overseer, masters and watchdogs". */
export function accountRoles(page: ProvidersPage, account: string): string {
  const ids = new Set(accountProviders(page, account).map((p) => p.id));
  const roles = page.roles.filter((r) => r.main !== null && ids.has(r.main.provider)).map((r) => ROLE_LABEL[r.role].toLowerCase());
  return roles.length === 0 ? 'no role' : andList(roles);
}

/** 429s in the account's last 30 minutes. */
export function recent429s(a: Account): number {
  return a.history.reduce((n, p) => n + p.rate_limited, 0);
}

export type CardLevel = 'ok' | 'warn' | 'off';

export interface AccountCard {
  readonly id: string;
  /** "DEEPSEEK_API_KEY", or the providers' when several. */
  readonly env: string;
  readonly roles: string;
  /** "streams 3 / 8" */
  readonly streams: string;
  /** "2 of 2 req/s" */
  readonly rate: string;
  /** Streams in use, 0 to 100. */
  readonly share: number;
  readonly note: string;
  readonly level: CardLevel;
}

export function accountCard(page: ProvidersPage, a: Account): AccountCard {
  const providers = accountProviders(page, a.id);
  const envs = [...new Set(providers.flatMap((p) => providerEnvNames(p, a.id)))];
  const env = envs.length === 0 ? 'no API key set' : envs.join(', ');
  const roles = accountRoles(page, a.id);
  const l = a.limiter;
  if (!l) {
    const hasKeys = providers.some((p) => (p.keys ?? []).length > 0);
    const note = hasKeys
      ? 'Not configured: none of its provider keys has an endpoint and an API key.'
      : 'Not configured: it needs an endpoint and an API key.';
    return { id: a.id, env, roles, streams: 'streams —', rate: 'not in use', share: 0, note, level: 'off' };
  }
  const n429 = recent429s(a);
  const cut = l.last_cut;
  const level: CardLevel = l.paused_ms > 0 || n429 > 0 || l.rps < l.max_rps ? 'warn' : 'ok';
  let note: string;
  if (l.paused_ms > 0) note = `Paused after a 429 for ${fmtWait(l.paused_ms)} more.`;
  else if (n429 > 0) note = `${plural(n429, '429')} in 30 min${cut ? `, rate cut to ${fmtNum(cut.to_rps)}/s ${fmtSpan(cut.secs_ago * 1000)} ago` : ''}.`;
  else if (l.rps < l.max_rps) note = `Climbing back to ${fmtNum(l.max_rps)}/s after a 429.`;
  else note = 'No 429 in 30 min.';
  return {
    id: a.id,
    env,
    roles,
    streams: `streams ${fmtCount(l.in_use)} / ${fmtCount(l.max_concurrency)}`,
    rate: `${fmtNum(l.rps)} of ${fmtNum(l.max_rps)} req/s`,
    share: Math.round(pct(l.in_use, l.max_concurrency)),
    note,
    level,
  };
}

const BOUND_TEXT: Readonly<Record<Bound, string>> = {
  concurrency: 'waits for a free stream',
  request_rate: 'waits on the request rate',
  tokens: 'waits on the tokens per minute',
  paused: 'waits out a 429',
};

/** What the account does now: "24 streams open, 6 calls waiting: the head waits on the request rate." */
export function liveText(a: Account): string {
  const l = a.limiter;
  if (!l) return 'Not in use: none of its providers has an endpoint and an API key.';
  const control = l.in_use_control > 0 ? ` (${fmtCount(l.in_use_control)} for the control lane)` : '';
  const queued = l.queued_control + l.queued_bulk;
  const waiting = queued === 0 ? 'none waiting to start' : `${plural(queued, 'call')} waiting to start`;
  const bound = l.bound === null ? '' : `: the first ${BOUND_TEXT[l.bound]}`;
  return `Now ${plural(l.in_use, 'stream')} open${control}, ${waiting}${bound}.`;
}

export interface Setting {
  readonly key: string;
  readonly value: string;
  /** Shown monospaced. */
  readonly mono?: boolean;
  /** A line under the value. */
  readonly note?: string;
}

const REASONING_AUTO_NOTE = 'DeepSeek’s own API (deepseek.com) needs it whenever tools are offered; send_reasoning is off in andaime.toml';
const REASONING_OFF_NOTE = 'Most providers reject the field; set send_reasoning = true in andaime.toml if this server needs it';

/** How reasoning passes back for a provider: configured, automatic on DeepSeek's API, mixed or off. */
export function reasoningSetting(p: ProviderView, account?: string): Setting {
  const key = 'Reasoning';
  if (p.send_reasoning) {
    return { key, value: 'On: reasoning goes back as reasoning_content', note: 'send_reasoning = true in andaime.toml' };
  }
  const enabled = providerKeys(p, account).filter((k) => k.enabled);
  if (enabled.length > 0) {
    const on = enabled.filter((k) => k.sends_reasoning).length;
    if (on === 0) return { key, value: 'Off: reasoning is not sent back', note: REASONING_OFF_NOTE };
    if (on === enabled.length) {
      return { key, value: 'On automatically for DeepSeek’s API', note: REASONING_AUTO_NOTE };
    }
    return {
      key,
      value: 'On for keys on deepseek.com, off for the others',
      note: 'Set send_reasoning = true in andaime.toml to send reasoning back to every key',
    };
  }
  if (p.sends_reasoning) return { key, value: 'On automatically for DeepSeek’s API', note: REASONING_AUTO_NOTE };
  return { key, value: 'Off: reasoning is not sent back', note: REASONING_OFF_NOTE };
}

/** One key slot's row: its variable, endpoint, health, streams, weight and limiter. */
function keySetting(prefix: string, k: KeyView): Setting {
  const env = k.api_key_env ?? 'no API key variable';
  const host = k.host === '' ? 'no endpoint' : k.host;
  const state = !k.enabled
    ? 'disabled'
    : k.quarantined
      ? 'quarantined after a refusal'
      : k.ready
        ? 'ready'
        : 'not ready: endpoint or key variable not set';
  const parts = [
    state,
    `bills to ${k.billing_account}`,
    k.rate_scope === 'account' ? 'shared account limiter' : 'its own limiter',
    `${fmtCount(k.in_use)} in flight`,
    `${plural(k.streams, 'stream')}, weight ${fmtCount(k.weight)}`,
  ];
  if (k.limiter) {
    const l = k.limiter;
    const paused = l.paused_ms > 0 ? `, paused for ${fmtWait(l.paused_ms)}` : '';
    parts.push(`limiter ${fmtCount(l.in_use)} of ${fmtCount(l.max_concurrency)} streams, ${fmtNum(l.rps)} of ${fmtNum(l.max_rps)} req/s${paused}`);
  } else {
    parts.push('no limiter');
  }
  parts.push(k.sends_reasoning ? 'sends reasoning back' : 'does not send reasoning back');
  return { key: `${prefix}Key ${k.id}`, value: `${env} · ${host}`, mono: true, note: parts.join(' · ') };
}

/** The account's limits and models, as andaime.toml sets them. */
export function accountSettings(page: ProvidersPage, a: Account): Setting[] {
  const providers = accountProviders(page, a.id);
  const out: Setting[] = [];
  for (const p of providers) {
    const prefix = providers.length > 1 ? `${p.id}: ` : '';
    const hosts = providerHosts(p, a.id);
    out.push(
      hosts.length === 0
        ? { key: `${prefix}Endpoint`, value: 'not set', mono: false }
        : { key: `${prefix}Endpoint`, value: hosts.join(', '), mono: true },
    );
    const envs = providerEnvNames(p, a.id);
    const keys = providerKeys(p, a.id);
    if (envs.length === 0) {
      out.push({ key: `${prefix}API key`, value: 'not set' });
    } else {
      const note = p.ready
        ? `read from the controller’s environment; the panel never sees ${envs.length > 1 ? 'them' : 'it'}`
        : keys.length > 0
          ? 'none of its keys is ready: check the key variables and endpoints'
          : 'not set in the controller’s environment';
      out.push({ key: `${prefix}API key`, value: envs.join(', '), mono: true, note });
    }
    const fast = p.fast_model !== null && p.fast_model !== p.model ? ` · fast: ${p.fast_model}` : '';
    out.push({ key: `${prefix}Models`, value: `${p.model}${fast}`, mono: true });
    out.push({ key: `${prefix}Context`, value: `${fmtCount(p.context_window)} tokens in, ${fmtCount(p.max_tokens)} out` });
    out.push({ key: `${prefix}Lane`, value: p.lane === 'control' ? 'Control: overseer, masters and watchdogs go first' : 'Bulk: worker turns, after the control lane' });
    const reasoning = reasoningSetting(p, a.id);
    out.push({ ...reasoning, key: `${prefix}${reasoning.key}` });
    for (const k of keys) out.push(keySetting(prefix, k));
  }
  const l = a.limiter;
  if (l) {
    const reserve = l.reserve_for_control > 0 ? `, ${fmtCount(l.reserve_for_control)} kept for the control lane` : '';
    out.push({ key: 'Max concurrency', value: `${plural(l.max_concurrency, 'stream')} at once${reserve}` });
    out.push({ key: 'Max request rate', value: `${fmtNum(l.max_rps)} starts a second, burst ${a.burst === 0 ? 'rounded up from the rate' : fmtCount(a.burst)}` });
    out.push({ key: 'Tokens per minute', value: l.max_tpm === 0 ? 'no budget' : `${fmtCount(l.max_tpm)} (${fmtCount(l.tpm_available)} free now)` });
  }
  out.push({
    key: 'On a 429',
    value: 'The account pauses for the Retry-After, its start rate is cut a little, then climbs back once no 429 has come for a few seconds.',
  });
  out.push({ key: 'Network profile', value: 'None: the controller calls the provider itself. The profiles are for what the agents reach.' });
  return out;
}

export interface ChartGeom {
  /** The allowed rate, as a step line. */
  readonly allowed: string;
  /** The rate used, as a line. */
  readonly used: string;
  /** The x of each minute with a 429. */
  readonly cuts: readonly number[];
  /** The y of the account's max rate. */
  readonly top: number;
  /** The max the y axis reaches, in req/s. */
  readonly yMax: number;
}

/** Plot area of the rate chart, in viewBox units. */
export const CHART = { w: 600, h: 170, left: 8, right: 592, top: 14, bottom: 146 } as const;

/** The rate chart's lines for the last 30 minutes, oldest on the left; `null` with fewer than 2 points. */
export function rateChart(points: readonly RatePoint[], maxRps: number): ChartGeom | null {
  if (points.length < 2) return null;
  const yMax = Math.max(maxRps, ...points.map((p) => Math.max(p.rps, p.used_rps)), 0.1) * 1.15;
  const x = (i: number): number => CHART.left + ((CHART.right - CHART.left) * i) / (points.length - 1);
  const y = (v: number): number => CHART.bottom - ((CHART.bottom - CHART.top) * v) / yMax;
  const r = (v: number): string => (Math.round(v * 10) / 10).toString();
  let allowed = '';
  points.forEach((p, i) => {
    allowed += i === 0 ? `M${r(x(i))} ${r(y(p.rps))}` : `H${r(x(i))}V${r(y(p.rps))}`;
  });
  const used = points.map((p, i) => `${r(x(i))},${r(y(p.used_rps))}`).join(' ');
  const cuts = points.flatMap((p, i) => (p.rate_limited > 0 ? [Math.round(x(i) * 10) / 10] : []));
  return { allowed, used, cuts, top: Math.round(y(maxRps) * 10) / 10, yMax };
}

/** The chart in words, for screen readers. */
export function chartSummary(a: Account): string {
  const l = a.limiter;
  if (!l || a.history.length < 2) return 'Not enough history yet.';
  const min = Math.min(...a.history.map((p) => p.rps));
  const used = a.history.reduce((n, p) => n + p.used_rps, 0) / a.history.length;
  const cuts = a.history.filter((p) => p.rate_limited > 0).length;
  const range = min < l.max_rps ? `between ${fmtNum(min)} and ${fmtNum(l.max_rps)}` : fmtNum(l.max_rps);
  const cutText = cuts === 0 ? 'no 429' : `429s in ${plural(cuts, 'minute')}`;
  return `Over the last ${fmtCount(a.history.length)} minutes the allowed rate was ${range} requests a second, ${fmtNum(used)} used on average, with ${cutText}. Now ${fmtNum(l.rps)}.`;
}

export interface LaneView {
  readonly account: string;
  readonly lane: 'control' | 'bulk';
  /** "Control lane · deepseek" */
  readonly title: string;
  /** "4 of 4 streams in use" */
  readonly text: string;
  readonly share: number;
  /** Streams kept for control-lane calls on this account, and how many of them are taken. */
  readonly reserve: { readonly n: number; readonly used: number } | null;
  /** "1 control, 3 on the path, 9 normal, 2 improvement" */
  readonly waiting: string;
}

/** One lane per account in use, the control lane first. */
export function lanes(page: ProvidersPage): LaneView[] {
  const out: LaneView[] = [];
  for (const a of page.accounts) {
    const providers = accountProviders(page, a.id).filter((p) => p.ready);
    const first = providers[0];
    if (!first || !a.pool) continue;
    const lane = providers.some((p) => p.lane === 'control') ? 'control' : 'bulk';
    const w = a.pool.waiting;
    const parts = [
      w.control > 0 ? `${fmtCount(w.control)} control` : '',
      w.path > 0 ? `${fmtCount(w.path)} on the critical path` : '',
      w.normal > 0 ? `${fmtCount(w.normal)} normal` : '',
      w.improve > 0 ? `${fmtCount(w.improve)} improvement` : '',
    ].filter((t) => t !== '');
    const total = w.control + w.path + w.normal + w.improve;
    const wait = a.pool.longest_wait_ms > 0 ? `; the longest for ${fmtWait(a.pool.longest_wait_ms)}` : '';
    const l = a.limiter;
    out.push({
      account: a.id,
      lane,
      title: `${lane === 'control' ? 'Control lane' : 'Bulk lane'} · ${a.id}`,
      text: `${fmtCount(a.pool.in_use)} of ${plural(a.pool.total, 'stream')} in use`,
      share: Math.round(pct(a.pool.in_use, a.pool.total)),
      reserve: l && l.reserve_for_control > 0 ? { n: l.reserve_for_control, used: Math.min(l.in_use_control, l.reserve_for_control) } : null,
      waiting: total === 0 ? 'No turn waiting for a stream.' : `${plural(total, 'turn')} waiting: ${parts.join(', ')}${wait}.`,
    });
  }
  return out.sort((a, b) => (a.lane === b.lane ? a.account.localeCompare(b.account) : a.lane === 'control' ? -1 : 1));
}

export const ROLE_STATE_TEXT: Readonly<Record<RoleState, string>> = {
  ok: '',
  moved: 'moved to the worker model: its provider is past the day’s cap',
  over_budget: 'over budget: waiting for the next UTC day',
  not_configured: 'not configured in andaime.toml',
};

const ref = (m: ModelRef | null): string => (m === null ? '' : `${m.model} on ${m.provider}`);

export interface RoleLine {
  readonly role: string;
  readonly model: string;
  /** "fallback qwen-4-max on driftwood" */
  readonly more: string;
  readonly state: RoleState;
  readonly note: string;
}

export function roleLines(roles: readonly RoleView[]): RoleLine[] {
  return roles.map((r) => ({
    role: ROLE_LABEL[r.role],
    model: r.main === null ? 'none' : ref(r.main),
    more: [r.fallback ? `fallback ${ref(r.fallback)}` : '', r.rescue ? `rescue ${ref(r.rescue)}` : ''].filter((t) => t !== '').join(' · '),
    state: r.state,
    note: ROLE_STATE_TEXT[r.state],
  }));
}

export interface SpendView {
  readonly provider: string;
  /** "$2.31 of a $2.00 target" */
  readonly title: string;
  /** "cap $5.00" */
  readonly cap: string;
  /** Spent and the target, 0 to 100 of the cap. */
  readonly share: number;
  readonly targetAt: number;
  readonly state: Spend['state'];
  readonly balance: string;
}

export function spendView(s: Spend, clock: (at: number) => string): SpendView {
  return {
    provider: s.provider,
    title: `${fmtDollars(s.dollars)} of a ${fmtDollars(s.target)} target`,
    cap: `cap ${fmtDollars(s.cap)}`,
    share: s.cap <= 0 ? 100 : Math.round(Math.min(100, pct(s.dollars, s.cap))),
    targetAt: s.cap <= 0 ? 100 : Math.round(Math.min(100, pct(s.target, s.cap))),
    state: s.state,
    balance:
      s.balance === null
        ? 'The provider reports no balance.'
        : `${fmtDollars(s.balance)} left at the last check${s.balance_checked_at === null ? '' : `, ${clock(s.balance_checked_at)}`}.`,
  };
}

/** The banner for a day past its target or at its cap, or `null`. */
export function spendBanner(spend: readonly Spend[]): { readonly title: string; readonly detail: string } | null {
  const capped = spend.find((s) => s.state === 'capped');
  if (capped) {
    return {
      title: `${capped.provider} is at today’s cap.`,
      detail: `${fmtDollars(capped.dollars)} of ${fmtDollars(capped.cap)}: this account is skipped until 00:00 UTC and the role keeps its other pool routes. With no route left, masters use the worker model, watchdogs use rules only, and the overseer waits.`,
    };
  }
  const warn = spend.find((s) => s.state === 'warn');
  if (warn) {
    return {
      title: `${warn.provider} is past today’s target.`,
      detail: `${fmtDollars(warn.dollars)} of a ${fmtDollars(warn.target)} target; at ${fmtDollars(warn.cap)} this account is skipped and the role keeps its other pool routes.`,
    };
  }
  return null;
}

/** What the agent loop does about each kind of bad turn, by its label in `BadTurns.kinds`. */
export function badTurnAction(label: string, ladder: LadderSettings): string {
  switch (label) {
    case 'failed request':
    case 'dropped stream':
    case 'empty reply':
    case 'runaway reply':
      return 'Retried at once, then one second later per attempt.';
    case 'refused request':
    case 'context overflow':
      return 'The history is compacted and the turn tried again; then the rescue model.';
    case 'asked instead of acting':
      return 'Retried with a tool call required; the second time also with a reminder to go on.';
    case 'blocked by the content filter':
      return `Retried; after ${fmtCount(ladder.filter_streak)} in a row, the rescue model.`;
    case 'cut off by the output limit':
      return 'Retried with more room to answer and a request for smaller steps.';
    case 'model over its usage limit':
      return 'The role’s fallback model at once; without one, it waits as the provider asks.';
    default:
      return `Retried; after ${fmtCount(ladder.max_retries)}, compacted, rescued or parked.`;
  }
}

export interface LadderStep {
  readonly name: string;
  readonly text: string;
}

export function ladderSteps(l: LadderSettings): LadderStep[] {
  return [
    { name: 'Retry', text: `The same request, at once, then a second later each time; up to ${plural(l.max_retries, 'retry', 'retries')}.` },
    { name: 'Continue', text: 'For a turn that asked instead of acting: a tool call required, then a reminder.' },
    { name: 'Fallback', text: 'For a model over its usage limit: the role’s fallback model.' },
    { name: 'Compact', text: 'Out of retries, or refused: the history summarized, and one more try.' },
    { name: 'Rescue', text: `Still bad, or ${plural(l.filter_streak, 'content-filter stop')} in a row: the rescue model, once.` },
    { name: 'Park', text: 'The turn stops and the agent waits; it shows on the Overview for the owner.' },
  ];
}

/** "Opens when 20% of turns in 2 min are bad for the provider’s reasons (at least 10 turns), then probes every 30 s." */
export function breakerRule(b: ProvidersPage['breaker']): string {
  return `Opens when ${fmtCount(Math.round(b.threshold * 100))}% of a provider’s turns in ${fmtSpan(b.window_secs * 1000)} fail for its own reasons (at least ${plural(b.min_turns, 'turn')}); then one probe every ${fmtSpan(b.probe_every_secs * 1000)} until one succeeds.`;
}

/** "deepseek: closed, 1 bad of 41 turns" */
export function breakerState(p: ProviderView): string {
  if (!p.breaker) return `${p.id}: not in use`;
  const b = p.breaker;
  return `${p.id}: ${b.open ? 'open, turns wait for a probe' : 'closed'}, ${fmtCount(b.bad)} bad of ${plural(b.turns, 'turn')} in the window`;
}

export interface Tier {
  readonly tag: string;
  readonly title: string;
  readonly text: string;
  /** Why it is not working as usual, or empty. */
  readonly note: string;
}

const roleModel = (roles: readonly RoleView[], role: ModelRole): RoleView | undefined => roles.find((r) => r.role === role);

export function tiers(page: ProvidersPage): Tier[] {
  const o = page.oversight;
  const watchdog = roleModel(page.roles, 'watchdog');
  const overseer = roleModel(page.roles, 'overseer');
  const model = (r: RoleView | undefined): string => (r?.main ? r.main.model : 'no model');
  const lenses = o.lenses.length === 0 ? 'no lens' : andList(o.lenses);
  return [
    {
      tag: 'Tier 0 · milliseconds',
      title: 'Rules in code',
      text: `The same tool error ${fmtCount(o.rules.repeats)} times, no passing test or file change in ${fmtCount(o.rules.stall_mins)} min, the same edit undone ${fmtCount(o.rules.repeats)} times, a write outside the lease: each raises a flag, with no model call.`,
      note: '',
    },
    {
      tag: 'Tier 1 · seconds',
      title: `Fast watchdogs, ${plural(o.lenses.length, 'lens', 'lenses')}`,
      text: `Each flag is judged in parallel for ${lenses} on ${model(watchdog)}; ${fmtCount(o.votes_to_pause)} votes pause the agent and call the overseer.`,
      note: watchdog ? ROLE_STATE_TEXT[watchdog.state] : ROLE_STATE_TEXT.not_configured,
    },
    {
      tag: 'Tier 2 · 20 to 60 seconds',
      title: 'Strong overseer',
      text: `Decides on every pause, on ${model(overseer)}, and reviews the whole run every ${fmtCount(o.review_every_mins)} min.`,
      note: overseer ? ROLE_STATE_TEXT[overseer.state] : ROLE_STATE_TEXT.not_configured,
    },
  ];
}

export function oversightToday(o: ProvidersPage['oversight']): string {
  const { flags, pauses } = o.today;
  if (flags === 0) return 'Today: no flag yet.';
  return `Today: ${plural(flags, 'flag')} judged; ${fmtCount(pauses)} paused an agent and went to the overseer.`;
}

/** The sentence under the page title. */
export function providersLead(page: ProvidersPage): string {
  const ready = page.accounts.filter((a) => a.limiter !== null).length;
  const base = 'Every model call takes a stream from its account, then a start from the account’s request rate, then tokens from its per-minute budget, if it has one.';
  if (page.accounts.length === 0) return `${base} No provider is configured yet: add one to andaime.toml.`;
  return `${base} ${plural(ready, 'account')} in use${ready < page.accounts.length ? ` of ${fmtCount(page.accounts.length)}` : ''}.`;
}
