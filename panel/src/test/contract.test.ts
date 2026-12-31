// The Rust ↔ TypeScript contract fixtures committed in `contracts/`: every file is the exact
// JSON the controller's DTOs serialize (checked by
// `crates/andaime-controller/tests/contract/`), and every file must pass the panel's schema
// here. Drift on either side fails one of the two tests.

import { describe, expect, it } from 'vitest';
import overviewJson from '../../../contracts/overview.json?raw';
import agentsPageJson from '../../../contracts/agents_page.json?raw';
import agentDetailJson from '../../../contracts/agent_detail.json?raw';
import tasksPageJson from '../../../contracts/tasks_page.json?raw';
import taskDetailJson from '../../../contracts/task_detail.json?raw';
import fleetJson from '../../../contracts/fleet.json?raw';
import providersJson from '../../../contracts/providers.json?raw';
import networkJson from '../../../contracts/network.json?raw';
import improveJson from '../../../contracts/improve.json?raw';
import playbookTextJson from '../../../contracts/playbook_text.json?raw';
import skillDetailJson from '../../../contracts/skill_detail.json?raw';
import skillsPageJson from '../../../contracts/skills_page.json?raw';
import settingsJson from '../../../contracts/settings.json?raw';
import transcriptJson from '../../../contracts/transcript.json?raw';
import workerWindowJson from '../../../contracts/worker_window.json?raw';
import allJson from '../../../contracts/all.json?raw';
import liveJson from '../../../contracts/live.json?raw';
import {
  parseAgentDetail,
  parseAgentsPage,
  parseFleetData,
  parseImprovePage,
  parseLiveMessage,
  parseNetworkPage,
  parseOverviewResponse,
  parsePlaybookText,
  parseProvidersPage,
  parseSettingsPage,
  parseSkillDetail,
  parseSkillsPage,
  parseTaskDetail,
  parseTasksPage,
  parseTranscript,
  parseWorkerWindow,
} from '../schema.ts';
import type { Overview } from '../types.ts';

function parsedOverview(raw: string): Overview {
  const value = parseOverviewResponse(JSON.parse(raw) as unknown);
  if ('error' in value) throw new Error(`overview fixture error: ${value.error}`);
  return value;
}

const overview = parsedOverview(overviewJson);
const agentsPage = parseAgentsPage(JSON.parse(agentsPageJson) as unknown);
const agentDetail = parseAgentDetail(JSON.parse(agentDetailJson) as unknown);
const tasksPage = parseTasksPage(JSON.parse(tasksPageJson) as unknown);
const taskDetail = parseTaskDetail(JSON.parse(taskDetailJson) as unknown);
const fleet = parseFleetData(JSON.parse(fleetJson) as unknown);
const providers = parseProvidersPage(JSON.parse(providersJson) as unknown);
const network = parseNetworkPage(JSON.parse(networkJson) as unknown);
const improve = parseImprovePage(JSON.parse(improveJson) as unknown);
const playbookText = parsePlaybookText(JSON.parse(playbookTextJson) as unknown);
const skills = parseSkillsPage(JSON.parse(skillsPageJson) as unknown);
const skill = parseSkillDetail(JSON.parse(skillDetailJson) as unknown);
const settings = parseSettingsPage(JSON.parse(settingsJson) as unknown);
const transcript = parseTranscript(JSON.parse(transcriptJson) as unknown);
const workerWindow = parseWorkerWindow(JSON.parse(workerWindowJson) as unknown);

function frame(type: string, data: unknown, extra: Readonly<Record<string, unknown>> = {}): string {
  return JSON.stringify({ type, data, ...extra });
}

describe('contract fixtures', () => {
  it('parse every committed DTO with the panel schema parsers', () => {
    expect(overview.demo).toBe(false);
    expect(agentsPage.agents.map((a) => a.id)).toEqual(['builder-01']);
    expect(agentDetail.id).toBe('builder-01');
    expect(tasksPage.tasks.map((t) => t.id)).toEqual(['T-002']);
    expect(taskDetail.id).toBe('T-002');
    expect(fleet.workers.enrolled.map((w) => w.id)).toEqual(['w-01']);
    expect(fleet.workers.live.map((w) => w.id)).toEqual(['w-01']);
    expect(providers.accounts.map((a) => a.id)).toEqual(['deepseek']);
    expect(providers.providers.map((p) => p.id)).toEqual(['deepseek']);
    expect(providers.providers[0]?.send_reasoning).toBe(false);
    expect(providers.providers[0]?.sends_reasoning).toBe(true);
    expect(providers.providers[0]?.keys?.map((k) => [k.id, k.host, k.enabled, k.ready, k.sends_reasoning, k.limiter !== null])).toEqual([
      ['k1', 'api.deepseek.com', true, true, true, true],
      ['k2', 'api.deepseek.com', false, false, true, false],
    ]);
    expect(network.profiles.map((p) => p.name)).toEqual(['builders', 'direct', 'offline']);
    expect(improve.playbooks.map((p) => p.name)).toEqual(['build-web']);
    expect(playbookText.name).toBe('build-web');
    expect(skills.skills.map((s) => s.name)).toEqual(['databases', 'ledgers']);
    expect(skill.skill).toEqual(skills.skills[0]);
    expect(settings.run.project).toBe('demo');
    expect(transcript.agent).toBe('builder-01');
    expect(workerWindow.id).toBe('w-01');
  });

  it('parse every fixture wrapped as its live message', () => {
    expect(parseLiveMessage(frame('overview', overview))).toEqual({ type: 'overview', data: overview });
    expect(parseLiveMessage(frame('agents', agentsPage))).toEqual({ type: 'agents', data: agentsPage });
    expect(parseLiveMessage(frame('agent', agentDetail))).toEqual({ type: 'agent', data: agentDetail });
    expect(parseLiveMessage(frame('tasks', tasksPage))).toEqual({ type: 'tasks', data: tasksPage });
    expect(parseLiveMessage(frame('task', taskDetail))).toEqual({ type: 'task', data: taskDetail });
    expect(parseLiveMessage(frame('fleet', fleet))).toEqual({ type: 'fleet', data: fleet });
    expect(parseLiveMessage(frame('providers', providers))).toEqual({ type: 'providers', data: providers });
    expect(parseLiveMessage(frame('network', network))).toEqual({ type: 'network', data: network });
    expect(parseLiveMessage(frame('improve', improve))).toEqual({ type: 'improve', data: improve });
    expect(parseLiveMessage(frame('settings', settings))).toEqual({ type: 'settings', data: settings });
    expect(parseLiveMessage(frame('transcript', transcript, { id: 'agent:builder-01' }))).toEqual({
      type: 'transcript',
      id: 'agent:builder-01',
      data: transcript,
    });
    expect(parseLiveMessage(frame('worker_window', workerWindow, { id: 'worker:w-01' }))).toEqual({
      type: 'worker_window',
      id: 'worker:w-01',
      data: workerWindow,
    });
  });

  it('parse the page of all projects, its changes, and an error that names no project', () => {
    const frames = JSON.parse(allJson) as Readonly<Record<string, unknown>>;
    const read = (name: string): unknown => parseLiveMessage(JSON.stringify(frames[name]));
    for (const name of ['all', 'all_changes', 'nothing', 'page_error']) expect(read(name), name).toEqual(frames[name]);
  });

  it('parse the primitive live frames the controller sends', () => {
    const frames = JSON.parse(liveJson) as Readonly<Record<string, unknown>>;
    const types = new Map<string, string>();
    for (const [name, value] of Object.entries(frames)) {
      const parsed = parseLiveMessage(JSON.stringify(value));
      expect(parsed, name).not.toBeNull();
      if (parsed) types.set(name, parsed.type);
    }
    expect(types.get('subscription_error')).toBe('subscription_error');
    expect(types.get('response_ok')).toBe('response');
    expect(types.get('response_error')).toBe('response');
    // The controller once sent a refusal under a name and a field this panel did not read.
    expect(parseLiveMessage(JSON.stringify(frames['watch_error']))).toEqual({
      type: 'watch_error',
      project: 'demo',
      error: 'no such project',
      status: 404,
    });
    expect(parseLiveMessage(JSON.stringify(frames['page_error']))).toEqual({
      type: 'page_error',
      project: 'demo',
      page: 'tasks',
      detail: null,
      error: 'internal error; see the controller\'s log',
      status: 500,
    });
    expect(parseLiveMessage(JSON.stringify(frames['detail_error']))).toEqual({
      type: 'page_error',
      project: 'demo',
      page: 'tasks',
      detail: 'T-404',
      error: 'no such task',
      status: 404,
    });
  });
});
