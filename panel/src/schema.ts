// Runtime checks for the controller's JSON. The schemas mirror `types.ts`; `schema.test.ts` proves at
// compile time that the two describe exactly the same shape, so they cannot drift. Each subject has
// its file in `schema/`, named as in `types/`; everything is imported from here.

export { ProtocolError, check } from './schema/check.ts';
export type { Infer, Schema } from './schema/check.ts';
export { OVERVIEW_SCHEMA, isErrorBody, parseOverviewResponse } from './schema/overview.ts';
export { AGENTS_PAGE_SCHEMA, AGENT_DETAIL_SCHEMA, parseAgentDetail, parseAgentsPage } from './schema/agents.ts';
export * from './schema/tasks.ts';
export * from './schema/live.ts';
export * from './schema/projects.ts';
export * from './schema/people.ts';
export * from './schema/network.ts';
export * from './schema/playbooks.ts';
export * from './schema/skills.ts';
export * from './schema/settings.ts';
export * from './schema/fleet.ts';
export * from './schema/providers.ts';
export * from './schema/windows.ts';
export * from './schema/all.ts';
