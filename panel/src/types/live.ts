// The messages of the live socket (`/api/live`), both ways.

import type { AgentDetail, AgentsPage } from './agents.ts';
import type { AllChanges, AllPage } from './all.ts';
import type { FleetData } from './fleet.ts';
import type { NetworkPage } from './network.ts';
import type { OverviewResponse } from './overview.ts';
import type { Me } from './people.ts';
import type { ImprovePage } from './playbooks.ts';
import type { ProjectSummary } from './projects.ts';
import type { ProvidersPage } from './providers.ts';
import type { SettingsPage } from './settings.ts';
import type { TaskDetail, TasksPage } from './tasks.ts';
import type { Transcript, WorkerWindow } from './windows.ts';

/** The page the panel shows, and the agent or task it shows in detail. */
export type WatchPage =
  | 'overview'
  | 'agents'
  | 'tasks'
  | 'fleet'
  | 'providers'
  | 'network'
  | 'improve'
  | 'settings'
  | 'all';

export interface Watch {
  readonly page: WatchPage;
  readonly detail: string | null;
  /** The selected project; omitted in demo mode and legacy single-project frames. */
  readonly project?: string;
}

/** A subscription the panel asks the live socket for: one agent's transcript or one worker's window. */
export type Subscribe =
  | {
      readonly type: 'subscribe';
      readonly id: string;
      readonly what: 'agent';
      readonly agent: string;
      readonly project?: string;
    }
  | {
      readonly type: 'subscribe';
      readonly id: string;
      readonly what: 'worker';
      readonly worker: string;
      readonly project?: string;
    };

/** Cancels a subscription previously sent with `sub.id`. */
export interface Unsubscribe {
  readonly type: 'unsubscribe';
  readonly id: string;
}

/** One read RPC over the live socket. */
export interface LiveRequest {
  readonly type: 'request';
  readonly id: string;
  readonly op: string;
  readonly args: Readonly<Record<string, unknown>>;
  readonly project?: string;
}

/** Messages on `/api/live`. */
export type LiveMessage =
  | { readonly type: 'overview'; readonly project?: string; readonly data: OverviewResponse }
  | { readonly type: 'agents'; readonly project?: string; readonly data: AgentsPage }
  | { readonly type: 'agent'; readonly project?: string; readonly data: AgentDetail }
  | { readonly type: 'tasks'; readonly project?: string; readonly data: TasksPage }
  | { readonly type: 'task'; readonly project?: string; readonly data: TaskDetail }
  | { readonly type: 'network'; readonly project?: string; readonly data: NetworkPage }
  | { readonly type: 'improve'; readonly project?: string; readonly data: ImprovePage }
  | { readonly type: 'settings'; readonly project?: string; readonly data: SettingsPage }
  | { readonly type: 'fleet'; readonly project?: string; readonly data: FleetData }
  | { readonly type: 'providers'; readonly project?: string; readonly data: ProvidersPage }
  | { readonly type: 'projects'; readonly data: readonly ProjectSummary[] }
  | { readonly type: 'all'; readonly data: AllPage }
  | { readonly type: 'all_changes'; readonly data: AllChanges }
  | { readonly type: 'me'; readonly data: Me }
  /** The socket cannot follow the project: it is gone, or not this user's. */
  | { readonly type: 'watch_error'; readonly project?: string; readonly status: number; readonly error: string }
  /** The controller could not build a page, or the agent or task (`detail`) open on it. */
  | {
      readonly type: 'page_error';
      readonly project?: string;
      /** A `WatchPage`, or a page this panel does not know yet. */
      readonly page: string;
      readonly detail: string | null;
      readonly error: string;
      readonly status: number;
    }
  | { readonly type: 'transcript'; readonly id: string; readonly project?: string; readonly data: Transcript }
  | { readonly type: 'worker_window'; readonly id: string; readonly project?: string; readonly data: WorkerWindow }
  | {
      readonly type: 'subscription_error';
      readonly id: string;
      readonly project?: string;
      readonly error: string;
      readonly status: number;
    }
  | { readonly type: 'response'; readonly id: string; readonly project?: string; readonly ok: true; readonly data: unknown }
  | {
      readonly type: 'response';
      readonly id: string;
      readonly project?: string;
      readonly ok: false;
      readonly error: string;
      readonly status: number;
    };
