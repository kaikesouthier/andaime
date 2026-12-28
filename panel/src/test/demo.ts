// The demo's sample run (`demo/agents.json`, `demo/tasks.json`), read through the schema as the
// panel reads the controller's answers, so a demo file that drifts from the contract fails here.

import agentsJson from '../../demo/agents.json?raw';
import tasksJson from '../../demo/tasks.json?raw';
import fleetJson from '../../demo/fleet.json?raw';
import providersJson from '../../demo/providers.json?raw';
import windowsJson from '../../demo/windows.json?raw';
import { parseAgentDetail, parseAgentsPage, parseFleetData, parseProvidersPage, parseTaskDetail, parseTasksPage } from '../schema.ts';
import { parseTranscript, parseWorkerWindow } from '../schema.ts';
import type { AgentDetail, AgentsPage, FleetData, ProvidersPage, TaskDetail, TasksPage } from '../types.ts';
import type { Transcript, WorkerWindow } from '../types.ts';

interface DemoFile {
  readonly page: unknown;
  readonly details: Readonly<Record<string, unknown>>;
}

const agentsFile = JSON.parse(agentsJson) as DemoFile;
const tasksFile = JSON.parse(tasksJson) as DemoFile;

export const AGENTS: AgentsPage = parseAgentsPage(agentsFile.page);
export const TASKS: TasksPage = parseTasksPage(tasksFile.page);
export const AGENT_IDS: readonly string[] = Object.keys(agentsFile.details);
export const TASK_IDS: readonly string[] = Object.keys(tasksFile.details);

export function agentDetail(id: string): AgentDetail {
  return parseAgentDetail(agentsFile.details[id]);
}

export function taskDetail(id: string): TaskDetail {
  return parseTaskDetail(tasksFile.details[id]);
}

// The Fleet page's workers and tokens, and the Providers page (`demo/fleet.json`,
// `demo/providers.json`).

export const FLEET: FleetData = parseFleetData(JSON.parse(fleetJson));
export const PROVIDERS: ProvidersPage = parseProvidersPage(JSON.parse(providersJson));

// The floating windows' sample answers (`demo/windows.json`): one transcript for any agent, and
// each demo worker with its agents.

const windowsFile = JSON.parse(windowsJson) as { transcript: unknown; workers: Readonly<Record<string, unknown>> };

export const TRANSCRIPT: Transcript = parseTranscript(windowsFile.transcript);
export const WORKER_WINDOWS: Readonly<Record<string, WorkerWindow>> = Object.fromEntries(
  Object.entries(windowsFile.workers).map(([id, w]) => [id, parseWorkerWindow(w)]),
);
