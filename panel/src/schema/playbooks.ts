// The Playbooks page, and the text of one version.

import type { ImprovePage, PlaybookText } from '../types.ts';
import { num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

export const IMPROVE_PAGE_SCHEMA = {
  object: {
    playbooks: {
      array: {
        object: {
          name: str,
          live: str,
          clusters: { array: str },
          versions: { array: { object: { hash: str, at: num, tokens: num, note: str } } },
        },
      },
    },
  },
} as const satisfies Schema;

export const PLAYBOOK_TEXT_SCHEMA = { object: { name: str, hash: str, text: str } } as const satisfies Schema;

export function parseImprovePage(v: unknown): ImprovePage {
  return parse(v, IMPROVE_PAGE_SCHEMA);
}

export function parsePlaybookText(v: unknown): PlaybookText {
  return parse(v, PLAYBOOK_TEXT_SCHEMA);
}
