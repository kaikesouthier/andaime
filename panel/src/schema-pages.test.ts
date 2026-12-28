// The Agents and Tasks pages' messages: the schemas match the types, the demo files pass, and
// anything off is refused with the path to it.

import { describe, expect, expectTypeOf, it } from 'vitest';
import agentsJson from '../demo/agents.json?raw';
import tasksJson from '../demo/tasks.json?raw';
import { ProtocolError, parseAgentDetail, parseAgentsPage, parseLiveMessage, parseTaskDetail, parseTasksPage } from './schema.ts';
import type { AGENTS_PAGE_SCHEMA, AGENT_DETAIL_SCHEMA, Infer, TASKS_PAGE_SCHEMA, TASK_DETAIL_SCHEMA } from './schema.ts';
import { AGENTS, TASKS, agentDetail, taskDetail } from './test/demo.ts';
import type { AgentDetail, AgentsPage, TaskDetail, TasksPage } from './types.ts';

interface DemoFile {
  readonly page: unknown;
  readonly details: Readonly<Record<string, unknown>>;
}

const agentsFile = JSON.parse(agentsJson) as DemoFile;
const tasksFile = JSON.parse(tasksJson) as DemoFile;

describe('page schemas', () => {
  it('describe the types exactly', () => {
    expectTypeOf<Infer<typeof AGENTS_PAGE_SCHEMA>>().toEqualTypeOf<AgentsPage>();
    expectTypeOf<Infer<typeof AGENT_DETAIL_SCHEMA>>().toEqualTypeOf<AgentDetail>();
    expectTypeOf<Infer<typeof TASKS_PAGE_SCHEMA>>().toEqualTypeOf<TasksPage>();
    expectTypeOf<Infer<typeof TASK_DETAIL_SCHEMA>>().toEqualTypeOf<TaskDetail>();
  });

  it('pass the demo’s sample run, with a detail for every agent and task', () => {
    expect(AGENTS.agents).toHaveLength(14);
    expect(Object.keys(agentsFile.details).sort()).toEqual(AGENTS.agents.map((a) => a.id).sort());
    for (const id of Object.keys(agentsFile.details)) expect(parseAgentDetail(agentsFile.details[id]).id).toBe(id);
    expect(TASKS.tasks).toHaveLength(9);
    expect(Object.keys(tasksFile.details).sort()).toEqual(TASKS.tasks.map((t) => t.id).sort());
    for (const id of Object.keys(tasksFile.details)) expect(parseTaskDetail(tasksFile.details[id]).id).toBe(id);
  });

  it('keep a detail consistent with its row', () => {
    for (const a of AGENTS.agents) expect(agentDetail(a.id)).toMatchObject(a);
    for (const t of TASKS.tasks) expect(taskDetail(t.id)).toMatchObject(t);
  });

  it('refuse a wrong field, naming where it is', () => {
    const bad = structuredClone(agentsFile.page) as { agents: { state: string }[] };
    const first = bad.agents[0];
    if (first) first.state = 'asleep';
    expect(() => parseAgentsPage(bad)).toThrow(/\$\.agents\[0\]\.state/);
    expect(() => parseTasksPage({ ...(tasksFile.page as object), rate: 5 })).toThrow(ProtocolError);
    expect(() => parseAgentDetail({ ...(agentsFile.details['builder-17'] as object), layers: null })).toThrow(/layers/);
    expect(() => parseTaskDetail({ ...(tasksFile.details['T-188'] as object), tests: { passed: '1', failed: 0 } })).toThrow(/tests/);
    expect(() => parseTasksPage(null)).toThrow(ProtocolError);
  });
});

describe('live messages of the pages', () => {
  it('parse agents, agent, tasks and task', () => {
    const msg = (type: string, data: unknown): string => JSON.stringify({ type, data });
    expect(parseLiveMessage(msg('agents', agentsFile.page))).toEqual({ type: 'agents', data: AGENTS });
    expect(parseLiveMessage(msg('agent', agentsFile.details['builder-17']))).toEqual({ type: 'agent', data: agentDetail('builder-17') });
    expect(parseLiveMessage(msg('tasks', tasksFile.page))).toEqual({ type: 'tasks', data: TASKS });
    expect(parseLiveMessage(msg('task', tasksFile.details['T-188']))).toEqual({ type: 'task', data: taskDetail('T-188') });
  });

  it('refuse malformed data', () => {
    expect(() => parseLiveMessage(JSON.stringify({ type: 'agents', data: {} }))).toThrow(ProtocolError);
    expect(() => parseLiveMessage(JSON.stringify({ type: 'task' }))).toThrow(ProtocolError);
  });
});
