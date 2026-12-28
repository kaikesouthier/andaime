// What the Settings page says, and the checks of its token form, apart from the DOM so they can be
// tested alone. The rules are those of the token endpoint, which the controller checks again.

import { pct, plural } from './format.ts';
import { when } from './moment.ts';
import type { BudgetDay, EnrollTokenRow, RoleModel, RoleName, RunView, SearchView } from './types.ts';

/** The moment the sample run is shown at, so its tokens read the same any day. */
export const DEMO_NOW = Date.UTC(2026, 11, 18, 14, 41);

export const MAX_LABEL = 64;
export const MAX_USES = 10_000;
export const MAX_TTL_HOURS = 8760;
export const MIN_TTL_HOURS = 0.05;

export const ROLE_LABEL: Readonly<Record<RoleName, string>> = {
  overseer: 'Overseer',
  desk: 'Desk',
  master: 'Masters',
  watchdog: 'Watchdog',
  worker: 'Workers',
};

export const ROLE_TEXT: Readonly<Record<RoleName, string>> = {
  overseer: 'Looks over the whole run, and steps in when something is stuck.',
  desk: 'Turns what needs you into short cards to answer.',
  master: 'Plan each cluster’s tasks and review its merges.',
  watchdog: 'Watches the agents and pauses one that loops.',
  worker: 'The agents that build: most of the calls.',
};

/** Whether the project is known to be for something: its goal is the beginning of its brief. */
export function hasGoal(run: RunView): boolean {
  return run.goal !== '';
}

export const NO_GOAL = 'This project has no brief yet. Write one under Project settings, then start it.';

/** "deepseek · deepseek-v4-pro", or "Not set". */
export function modelText(m: RoleModel | null): string {
  return m === null ? 'Not set' : `${m.provider} · ${m.model}`;
}

const USD = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD', minimumFractionDigits: 2, maximumFractionDigits: 2 });

/** "$4.12" */
export function dollars(n: number): string {
  return USD.format(n);
}

export const BUDGET_BADGE: Readonly<Record<BudgetDay['state'], { readonly text: string; readonly cls: string }>> = {
  normal: { text: 'Under target', cls: 'badge b-thinking' },
  warn: { text: 'Over target', cls: 'badge b-paused' },
  capped: { text: 'Capped: paid calls stop', cls: 'badge b-stopped' },
};

/** "$4.12 of $5.00 today" */
export function spentLine(b: BudgetDay): string {
  return `${dollars(b.dollars)} of ${dollars(b.target)} today`;
}

/** "Target $5.00 · cap $20.00 · balance $37.50" */
export function limitsLine(b: BudgetDay): string {
  const balance = b.balance === null ? '' : ` · balance ${dollars(b.balance)}`;
  return `Target ${dollars(b.target)} · cap ${dollars(b.cap)}${balance}`;
}

/** How full the bar is: the day's spend against the cap. */
export function spentPct(b: BudgetDay): number {
  return pct(b.dollars, b.cap);
}

/** Where the target sits on the bar. */
export function targetPct(b: BudgetDay): number {
  return pct(b.target, b.cap);
}

/** A number as typed: digits with an optional decimal part; anything else is `NaN`. */
export function parseNumber(raw: string): number {
  const t = raw.trim().replace(/^\$/, '');
  return /^\d+(?:\.\d+)?$/.test(t) || /^\.\d+$/.test(t) ? Number(t) : Number.NaN;
}

export function labelError(label: string): string | null {
  const n = label.trim().length;
  return n > MAX_LABEL ? `At most ${MAX_LABEL} characters; this has ${n}.` : null;
}

export function usesError(raw: string): string | null {
  const n = parseNumber(raw);
  return Number.isInteger(n) && n >= 1 && n <= MAX_USES ? null : `A whole number from 1 to ${MAX_USES.toLocaleString('en-US')}.`;
}

export function ttlError(raw: string): string | null {
  const n = parseNumber(raw);
  return n >= MIN_TTL_HOURS && n <= MAX_TTL_HOURS ? null : `Hours, from ${MIN_TTL_HOURS} (3 minutes) to ${MAX_TTL_HOURS} (a year).`;
}

export type TokenState = 'active' | 'used' | 'expired' | 'revoked';

export function tokenState(t: EnrollTokenRow, now: number): TokenState {
  if (t.revoked) return 'revoked';
  if (t.uses >= t.max_uses) return 'used';
  if (t.expires_at <= now) return 'expired';
  return 'active';
}

export const TOKEN_BADGE: Readonly<Record<TokenState, { readonly text: string; readonly cls: string }>> = {
  active: { text: 'Active', cls: 'badge b-thinking' },
  used: { text: 'Used up', cls: 'badge b-idle' },
  expired: { text: 'Expired', cls: 'badge b-idle' },
  revoked: { text: 'Revoked', cls: 'badge b-stopped' },
};

/** "in 6 days", "in 45 minutes", "just now", "2 days ago". */
export function relative(at: number, now: number): string {
  const ms = at - now;
  const abs = Math.abs(ms);
  if (ms <= 0 && abs < 60_000) return 'just now';
  // A future time rounds up so it never reads as already passed; a past one rounds to the
  // nearest minute.
  const minutes = Math.max(1, ms > 0 ? Math.ceil(abs / 60_000) : Math.round(abs / 60_000));
  const span =
    abs < 3_600_000
      ? plural(minutes, 'minute')
      : abs < 48 * 3_600_000
        ? plural(Math.round(abs / 3_600_000), 'hour')
        : plural(Math.round(abs / 86_400_000), 'day');
  return ms > 0 ? `in ${span}` : `${span} ago`;
}

/** "Expires in 6 days", "Expired 2 days ago", "Expired just now". */
export function expiryText(t: EnrollTokenRow, now: number): string {
  return t.expires_at > now ? `Expires ${relative(t.expires_at, now)}` : `Expired ${relative(t.expires_at, now)}`;
}

/** "2 of 5 uses" */
export function usesText(t: EnrollTokenRow): string {
  return `${t.uses} of ${plural(t.max_uses, 'use')}`;
}

/** A token's name: its label, or its id's start. */
export function tokenName(t: EnrollTokenRow): string {
  return t.label === '' ? `No label (${t.id.slice(0, 8)})` : t.label;
}

/** A token as one sentence, for screen readers. */
export function tokenSentence(t: EnrollTokenRow, now: number, utc: boolean): string {
  const made = when(t.created_at, new Date(now), utc);
  return `${tokenName(t)}: ${TOKEN_BADGE[tokenState(t, now)].text}, ${usesText(t)}, ${expiryText(t, now).toLowerCase()}, made ${made}`;
}

/** The owner's own search service and its key: "search.example, OWN_SEARCH_KEY (set)". Never a key. */
export function firstSearchText(s: SearchView): string {
  if (s.first_host === '') return 'Not configured';
  return `${s.first_host}, ${keyText(s.first_api_key_env, s.first_api_key_set)}`;
}

/** The SearXNG server or gateway as Settings names it; "Not configured" when none is set. */
export function searxngText(s: SearchView): string {
  return s.searxng_host === '' ? 'Not configured' : s.searxng_host;
}

/** "SEARXNG_API_KEY (set)", "SEARXNG_API_KEY (not set)" or "No API key". Never a key. */
export function searxngKeyText(s: SearchView): string {
  return keyText(s.searxng_api_key_env, s.searxng_api_key_set);
}

function keyText(name: string | null, set: boolean): string {
  return name === null ? 'No API key' : `${name} (${set ? 'set' : 'not set'})`;
}
