// The projects: their list, the brief and the agents of one.

import type { ProjectSummary, ProjectTeam } from '../types.ts';
import { bool, num, parse, str } from './check.ts';
import type { Schema } from './check.ts';
import { PROJECT_ROLE } from './people.ts';

export const PROJECT_STATUS = { oneOf: ['running', 'starting', 'paused', 'stopping', 'created', 'done', 'archived', 'error'] } as const;

export const PROJECT_SUMMARY_SCHEMA = {
  object: {
    id: str,
    name: str,
    status: PROJECT_STATUS,
    phase: str,
    run: num,
    archived: bool,
    error: { nullable: str },
    role: { nullable: PROJECT_ROLE },
    agents_working: { optional: num },
    outcomes_proven: { optional: num },
    outcomes_total: { optional: num },
    outcomes_looks: { optional: num },
    waits_for_owner: { optional: num },
  },
} as const satisfies Schema;

export const PROJECTS_SCHEMA = { array: PROJECT_SUMMARY_SCHEMA } as const satisfies Schema;

export const parseProjectSummary = (v: unknown): ProjectSummary => parse(v, PROJECT_SUMMARY_SCHEMA);
export const parseProjectSummaries = (v: unknown): readonly ProjectSummary[] => parse(v, PROJECTS_SCHEMA);

const BRIEF_SCHEMA = { object: { text: str } } as const satisfies Schema;

/** Of `GET /api/projects/<id>/brief`, what the owner wrote. */
export function parseBrief(v: unknown): { readonly text: string } {
  return parse(v, BRIEF_SCHEMA);
}
const TEAM_SCHEMA = {
  object: { team: { object: { clusters: { map: num }, max_agents: num, network: { nullable: str }, sites: { array: str } } } },
} as const satisfies Schema;

/** Of `GET /api/projects/<id>`, its agents and what they may open. */
export function parseTeam(v: unknown): ProjectTeam {
  return parse(v, TEAM_SCHEMA).team;
}
