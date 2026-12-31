// The messages the live socket brings.

import type { LiveMessage } from '../types.ts';
import { parseAgentDetail, parseAgentsPage } from './agents.ts';
import { parseAllChanges, parseAllPage } from './all.ts';
import { ProtocolError, isRecord } from './check.ts';
import { parseFleetData } from './fleet.ts';
import { parseNetworkPage } from './network.ts';
import { isErrorBody, parseOverviewResponse } from './overview.ts';
import { parseMe } from './people.ts';
import { parseImprovePage } from './playbooks.ts';
import { parseProjectSummaries } from './projects.ts';
import { parseProvidersPage } from './providers.ts';
import { parseSettingsPage } from './settings.ts';
import { parseTaskDetail, parseTasksPage } from './tasks.ts';
import { parseTranscript, parseWorkerWindow } from './windows.ts';

/** One `/api/live` message, or `null` for a message type this panel does not know. */
export function parseLiveMessage(text: string, last?: LastOverview): LiveMessage | null {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new ProtocolError('live message is not JSON');
  }
  if (!isRecord(v)) throw new ProtocolError('live message is not an object');
  try {
    return readLiveMessage(v, last);
  } catch (e) {
    // With its type, so the page it was for can say what is wrong.
    const type = v['type'];
    throw new ProtocolError(e instanceof Error ? e.message : String(e), typeof type === 'string' ? type : null);
  }
}

/** The Overview a live connection last got, as it came: `overview_changes` holds only the parts
 * that are different since, and is read as the whole Overview it makes. */
export interface LastOverview {
  project: string | undefined;
  data: Readonly<Record<string, unknown>> | null;
}

function readLiveMessage(v: Readonly<Record<string, unknown>>, last?: LastOverview): LiveMessage | null {
  const type = v['type'];
  const data = v['data'];
  const project = v['project'];
  if (project !== undefined && typeof project !== 'string') throw new ProtocolError(`${String(type)}: project is not a string`);
  const p = project === undefined ? {} : { project };
  if (type === 'overview') {
    const parsed = parseOverviewResponse(data);
    // An error body is shown as it came, but it is not an Overview: never let it become
    // the base later changes merge into.
    if (last && !isErrorBody(parsed)) {
      last.project = project;
      last.data = isRecord(data) ? data : null;
    }
    return { type, ...p, data: parsed };
  }
  if (type === 'overview_changes') {
    if (!last || last.data === null || last.project !== project) throw new ProtocolError('overview_changes: the Overview they change is missing');
    if (!isRecord(data)) throw new ProtocolError('overview_changes: data is not an object');
    const merged = { ...last.data, ...data };
    if (isErrorBody(merged)) throw new ProtocolError('overview_changes: changes turn the Overview into an error');
    const parsed = parseOverviewResponse(merged);
    last.data = merged;
    return { type: 'overview', ...p, data: parsed };
  }
  if (type === 'agents') return { type, ...p, data: parseAgentsPage(data) };
  if (type === 'agent') return { type, ...p, data: parseAgentDetail(data) };
  if (type === 'tasks') return { type, ...p, data: parseTasksPage(data) };
  if (type === 'task') return { type, ...p, data: parseTaskDetail(data) };
  if (type === 'network') return { type, ...p, data: parseNetworkPage(data) };
  if (type === 'improve') return { type, ...p, data: parseImprovePage(data) };
  if (type === 'settings') return { type, ...p, data: parseSettingsPage(data) };
  if (type === 'fleet') return { type, ...p, data: parseFleetData(data) };
  if (type === 'providers') return { type, ...p, data: parseProvidersPage(data) };
  if (type === 'projects') return { type, data: parseProjectSummaries(data) };
  if (type === 'all') return { type, data: parseAllPage(data) };
  if (type === 'all_changes') return { type, data: parseAllChanges(data) };
  if (type === 'me') return { type, data: parseMe(data) };
  if (type === 'watch_error') {
    const error = v['error'];
    const status = v['status'];
    if (typeof error !== 'string') throw new ProtocolError('watch_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('watch_error: status is not a finite number');
    return { type, ...p, error, status };
  }
  if (type === 'page_error') {
    const page = v['page'];
    const detail = v['detail'];
    const error = v['error'];
    const status = v['status'];
    if (typeof page !== 'string') throw new ProtocolError('page_error: page is not a string');
    if (detail !== null && typeof detail !== 'string') throw new ProtocolError('page_error: detail is neither null nor a string');
    if (typeof error !== 'string') throw new ProtocolError('page_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('page_error: status is not a finite number');
    return { type, ...p, page, detail, error, status };
  }
  if (type === 'transcript' || type === 'worker_window') {
    const id = v['id'];
    if (typeof id !== 'string') throw new ProtocolError(`${type}: id is not a string`);
    if (type === 'transcript') return { type, id, ...p, data: parseTranscript(data) };
    return { type, id, ...p, data: parseWorkerWindow(data) };
  }
  if (type === 'subscription_error') {
    const id = v['id'];
    const error = v['error'];
    const status = v['status'];
    if (typeof id !== 'string') throw new ProtocolError('subscription_error: id is not a string');
    if (typeof error !== 'string') throw new ProtocolError('subscription_error: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('subscription_error: status is not a finite number');
    return { type, id, ...p, error, status };
  }
  if (type === 'response') {
    const id = v['id'];
    if (typeof id !== 'string') throw new ProtocolError('response: id is not a string');
    if (typeof v['ok'] !== 'boolean') throw new ProtocolError('response: ok is not a boolean');
    if (v['ok']) return { type, id, ...p, ok: true, data: v['data'] };
    const error = v['error'];
    const status = v['status'];
    if (typeof error !== 'string') throw new ProtocolError('response: error is not a string');
    if (typeof status !== 'number' || !Number.isFinite(status)) throw new ProtocolError('response: status is not a finite number');
    return { type, id, ...p, ok: false, error, status };
  }
  return null;
}
