import { describe, expect, it } from 'vitest';
import {
  DEMO_NOW,
  dollars,
  expiryText,
  labelError,
  limitsLine,
  modelText,
  parseNumber,
  relative,
  firstSearchText,
  searxngKeyText,
  searxngText,
  spentLine,
  spentPct,
  targetPct,
  tokenName,
  tokenSentence,
  tokenState,
  ttlError,
  usesError,
  usesText,
} from './settings-model.ts';
import { SETTINGS } from './test/demo-pages.ts';
import type { BudgetDay, EnrollTokenRow, SearchView } from './types.ts';

const day: BudgetDay = { provider: 'deepseek', day: '2026-12-18', dollars: 4.12, target: 5, cap: 20, balance: 37.5, state: 'normal' };
const H = 3_600_000;
const token = (over: Partial<EnrollTokenRow> = {}): EnrollTokenRow => ({
  id: '01kcr8g4m2pq7v3x9t5b6n1yza',
  label: 'rack-2',
  created_at: DEMO_NOW - H,
  expires_at: DEMO_NOW + 6 * 24 * H,
  max_uses: 5,
  uses: 2,
  revoked: false,
  ...over,
});

describe('numbers as typed', () => {
  it('read digits with an optional decimal part, and nothing else', () => {
    expect(parseNumber(' 7.50 ')).toBe(7.5);
    expect(parseNumber('$20')).toBe(20);
    expect(parseNumber('.5')).toBe(0.5);
    for (const bad of ['', 'abc', '-1', '1e3', '1,000', '1.2.3']) expect(parseNumber(bad)).toBeNaN();
  });
});

describe('budget', () => {
  it('writes the day against its target and cap', () => {
    expect(dollars(4.12)).toBe('$4.12');
    expect(dollars(1234.5)).toBe('$1,234.50');
    expect(spentLine(day)).toBe('$4.12 of $5.00 today');
    expect(limitsLine(day)).toBe('Target $5.00 · cap $20.00 · balance $37.50');
    expect(limitsLine({ ...day, balance: null })).toBe('Target $5.00 · cap $20.00');
    expect(spentPct(day)).toBe(20.6);
    expect(targetPct(day)).toBe(25);
    expect(spentPct({ ...day, dollars: 30 })).toBe(100);
  });
});

describe('roles', () => {
  it('write a model with its provider', () => {
    expect(modelText({ provider: 'deepseek', model: 'deepseek-flash' })).toBe('deepseek · deepseek-flash');
    expect(modelText(null)).toBe('Not set');
  });
});

describe('enrollment tokens', () => {
  it('are active until revoked, used up or expired', () => {
    expect(tokenState(token(), DEMO_NOW)).toBe('active');
    expect(tokenState(token({ revoked: true, uses: 5 }), DEMO_NOW)).toBe('revoked');
    expect(tokenState(token({ uses: 5 }), DEMO_NOW)).toBe('used');
    expect(tokenState(token({ expires_at: DEMO_NOW }), DEMO_NOW)).toBe('expired');
  });

  it('read the sample run’s tokens in every state', () => {
    const states = SETTINGS.tokens.map((t) => tokenState(t, DEMO_NOW));
    expect(new Set(states)).toEqual(new Set(['active', 'used', 'expired', 'revoked']));
  });

  it('say when they expire, how often they were used, and their name', () => {
    expect(relative(DEMO_NOW + 45 * 60_000, DEMO_NOW)).toBe('in 45 minutes');
    expect(relative(DEMO_NOW + 10_000, DEMO_NOW)).toBe('in 1 minute');
    expect(relative(DEMO_NOW - 5 * H, DEMO_NOW)).toBe('5 hours ago');
    expect(relative(DEMO_NOW + 6 * 24 * H, DEMO_NOW)).toBe('in 6 days');
    expect(relative(DEMO_NOW, DEMO_NOW)).toBe('just now');
    expect(relative(DEMO_NOW - 10_000, DEMO_NOW)).toBe('just now');
    expect(relative(DEMO_NOW - 45 * 60_000, DEMO_NOW)).toBe('45 minutes ago');
    expect(relative(DEMO_NOW + 30_000, DEMO_NOW)).toBe('in 1 minute');
    expect(expiryText(token(), DEMO_NOW)).toBe('Expires in 6 days');
    expect(expiryText(token({ expires_at: DEMO_NOW - 2 * 24 * H }), DEMO_NOW)).toBe('Expired 2 days ago');
    expect(expiryText(token({ expires_at: DEMO_NOW }), DEMO_NOW)).toBe('Expired just now');
    expect(expiryText(token({ expires_at: DEMO_NOW - 10_000 }), DEMO_NOW)).toBe('Expired just now');
    expect(expiryText(token({ expires_at: DEMO_NOW + 30_000 }), DEMO_NOW)).toBe('Expires in 1 minute');
    expect(usesText(token())).toBe('2 of 5 uses');
    expect(usesText(token({ max_uses: 1, uses: 0 }))).toBe('0 of 1 use');
    expect(tokenName(token())).toBe('rack-2');
    expect(tokenName(token({ label: '' }))).toBe('No label (01kcr8g4)');
    expect(tokenSentence(token(), DEMO_NOW, true)).toBe('rack-2: Active, 2 of 5 uses, expires in 6 days, made 13:41');
  });

  it('take a label, uses and hours in the endpoint’s bounds', () => {
    expect(labelError('rack-2')).toBeNull();
    expect(labelError('x'.repeat(65))).toBe('At most 64 characters; this has 65.');
    expect(usesError('1')).toBeNull();
    expect(usesError('10000')).toBeNull();
    for (const bad of ['0', '10001', '1.5', '']) expect(usesError(bad)).toBe('A whole number from 1 to 10,000.');
    expect(ttlError('0.05')).toBeNull();
    expect(ttlError('8760')).toBeNull();
    for (const bad of ['0.01', '8761', 'a day']) expect(ttlError(bad)).toMatch(/^Hours, from 0.05/);
  });
});

describe('web search settings', () => {
  const view: SearchView = {
    first_host: 'search.example',
    first_api_key_env: 'OWN_SEARCH_KEY',
    first_api_key_set: false,
    searxng_host: 'searx.example',
    searxng_api_key_env: 'SEARXNG_API_KEY',
    searxng_api_key_set: true,
    brave_configured: true,
  };

  it('name the SearXNG host and the key’s variable, never a key', () => {
    expect(firstSearchText(view)).toBe('search.example, OWN_SEARCH_KEY (not set)');
    expect(firstSearchText({ ...view, first_host: '' })).toBe('Not configured');
    expect(searxngText(view)).toBe('searx.example');
    expect(searxngText({ ...view, searxng_host: '' })).toBe('Not configured');
    expect(searxngKeyText(view)).toBe('SEARXNG_API_KEY (set)');
    expect(searxngKeyText({ ...view, searxng_api_key_set: false })).toBe('SEARXNG_API_KEY (not set)');
    expect(searxngKeyText({ ...view, searxng_api_key_env: null, searxng_api_key_set: false })).toBe('No API key');
  });
});
