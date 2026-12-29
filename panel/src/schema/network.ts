// The Network page.

import type { NetworkPage } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

export const NETWORK_PAGE_SCHEMA = {
  object: {
    enforced: bool,
    profiles: {
      array: {
        object: {
          name: str,
          kind: { oneOf: ['direct', 'allowlist', 'offline'] },
          description: str,
          hosts: { array: str },
          clusters: { array: str },
          agents: num,
          blocked_hour: { nullable: num },
        },
      },
    },
    clusters: { array: { object: { id: str, name: str, agents: num, profile: str } } },
    blocked: { array: { object: { id: str, at: num, agent: str, profile: str, host: str, port: num } } },
    always_blocked: { array: str },
  },
} as const satisfies Schema;

export function parseNetworkPage(v: unknown): NetworkPage {
  return parse(v, NETWORK_PAGE_SCHEMA);
}
