// The Settings page, and a new enrollment token.

import type { CreatedEnrollToken, SettingsPage } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

const ROLE_MODEL = { nullable: { object: { provider: str, model: str } } } as const;
const TOKEN_ROW = {
  object: { id: str, label: str, created_at: num, expires_at: num, max_uses: num, uses: num, revoked: bool },
} as const;

export const SETTINGS_PAGE_SCHEMA = {
  object: {
    run: {
      object: {
        project: str,
        goal: str,
        done_test: { nullable: str },
        checks: { array: { object: { name: str, command: str, timeout_secs: num } } },
      },
    },
    budget: {
      array: {
        object: {
          provider: str,
          day: str,
          dollars: num,
          target: num,
          cap: num,
          balance: { nullable: num },
          state: { oneOf: ['normal', 'warn', 'capped'] },
        },
      },
    },
    roles: {
      array: {
        object: {
          role: { oneOf: ['overseer', 'desk', 'master', 'watchdog', 'worker'] },
          main: ROLE_MODEL,
          fallback: ROLE_MODEL,
          rescue: ROLE_MODEL,
        },
      },
    },
    search: {
      object: {
        first_host: str,
        first_api_key_env: { nullable: str },
        first_api_key_set: bool,
        searxng_host: str,
        searxng_api_key_env: { nullable: str },
        searxng_api_key_set: bool,
        brave_configured: bool,
      },
    },
    web_proxy: {
      object: {
        configured: bool,
        host: { nullable: str },
        port: { nullable: num },
        env: { nullable: str },
        session_ttl_secs: num,
      },
    },
    tokens: { array: TOKEN_ROW },
  },
} as const satisfies Schema;

export const CREATED_TOKEN_SCHEMA = { object: { token: str, row: TOKEN_ROW } } as const satisfies Schema;

export function parseSettingsPage(v: unknown): SettingsPage {
  return parse(v, SETTINGS_PAGE_SCHEMA);
}
export function parseCreatedToken(v: unknown): CreatedEnrollToken {
  return parse(v, CREATED_TOKEN_SCHEMA);
}
