// What every page of the panel gets and provides. A page builds its DOM once, then patches it on
// each `update`; `destroy` releases its timers and observers.

import type { Api } from './api.ts';
import type { Capability, PermissionContext } from './permissions-model.ts';
import type { PageDef } from './routes.ts';
import type { AppState } from './store.ts';
import type { Toast } from './toast.ts';
import type { LiveRequest } from './playbook-texts.ts';
import type { WindowKind } from './windows.ts';

export interface PageContext {
  readonly def: PageDef;
  readonly demo: boolean;
  readonly api: Api;
  readonly toast: Toast;
  /** Loads the overview and the page's data again, and reconnects the live updates now. */
  readonly retry: () => void;
  /** A read RPC over the panel's live socket, when one is open. */
  readonly request?: LiveRequest;
  readonly now: () => number;
  /** The page's query parameters when it was opened (`?agent=builder-17`). */
  readonly params: URLSearchParams;
  /** Replaces one query parameter in the address bar (no new history entry); `null` removes it. */
  readonly setParam: (name: string, value: string | null) => void;
  /** Watches an agent or task in detail (`null`: none): loads it and keeps it live in the store. */
  readonly watch: (detail: string | null) => void;
  /** Ends the session and goes to the sign-in page, as the sidebar's Sign out does. */
  readonly signOut: () => void;
  /** Opens (or brings to the front) the floating window of an agent or a worker; of the selected
   * project's agent unless another project is named. */
  readonly openWindow: (kind: WindowKind, id: string, project?: string) => void;
  /** The selected project (null in demo and legacy single-project mode). */
  readonly project: string | null;
  readonly projectName: string | null;
  /** Whether the selected project is archived (read-only). */
  readonly archived: boolean;
  /** Permission context and helpers, matching the controller's matrix. */
  readonly perms: PermissionContext;
  readonly can: (cap: Capability) => boolean;
  readonly deny: (cap: Capability) => string;
  /** A project-aware link to a panel page, keeping demo mode. */
  readonly href: (path: string, params?: Readonly<Record<string, string | null>>) => string;
  /** Loads the skills, or the one of this name, into the store. What is there stays until then. */
  readonly loadSkills: (name: string | null) => void;
  /** Triggers the panel's HTTP loaders for the administration slices. */
  readonly loadMembers: () => void;
  readonly loadProjectInvites: () => void;
  readonly loadUsers: () => void;
  readonly loadUserInvites: () => void;
  readonly loadAccess: () => void;
  readonly loadProjectAudit: () => void;
  readonly loadAudit: () => void;
  readonly loadProjects: () => void;
  /** Asks whether the archived project is to be deleted for good, and does it. */
  readonly deleteProject: () => void;
  readonly refreshMe: () => void;
  readonly openProjectDialog: (kind: 'new' | 'import') => void;
  readonly changePassword: () => void;
}

export interface Page {
  readonly el: HTMLElement;
  /** The page's `<h1>`, focused after moving to the page. */
  readonly heading: HTMLElement;
  update(state: AppState): void;
  destroy(): void;
}
