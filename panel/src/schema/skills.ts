// The Skills page: the list, and one skill in detail.

import type { SkillDetail, SkillsPage } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';

const WENT = { object: { tasks: num, opened: num, landed: num, sent_back: num, last_at: { nullable: num } } } as const;
const SKILL = {
  object: {
    name: str,
    about: str,
    own: bool,
    comes: { oneOf: ['pages', 'programs', 'research', 'files', 'asked'] },
    patterns: { array: str },
    version: str,
    parts: { array: str },
    went: WENT,
  },
} as const;

export const SKILLS_PAGE_SCHEMA = { object: { at: num, projects: num, skills: { array: SKILL } } } as const satisfies Schema;

export const SKILL_DETAIL_SCHEMA = {
  object: {
    skill: SKILL,
    text: str,
    parts: { array: { object: { name: str, text: str } } },
    versions: { array: { object: { version: str, went: WENT } } },
    recent: {
      array: {
        object: {
          project: str,
          id: str,
          title: str,
          state: { oneOf: ['waiting', 'ready', 'running', 'gate', 'sent_back', 'paused', 'merged'] },
          at: num,
          opened: bool,
          sent_back: bool,
        },
      },
    },
  },
} as const satisfies Schema;

export function parseSkillsPage(v: unknown): SkillsPage {
  return parse(v, SKILLS_PAGE_SCHEMA);
}
export function parseSkillDetail(v: unknown): SkillDetail {
  return parse(v, SKILL_DETAIL_SCHEMA);
}
