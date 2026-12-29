// What the parts of the running panel share, and what several of them ask of it.

import type { Api } from '../api.ts';
import type { Live } from '../live.ts';
import { can, permissionContext } from '../permissions-model.ts';
import type { Capability, PermissionContext } from '../permissions-model.ts';
import type { PageDef } from '../routes.ts';
import type { AppState, Store } from '../store.ts';
import type { Toast } from '../toast.ts';
import type { ProjectSummary } from '../types.ts';

export interface Shared {
  readonly win: Window;
  readonly demo: boolean;
  /** Where the last project is remembered. */
  readonly storage: Storage | null;
  readonly store: Store<AppState>;
  readonly api: Api;
  readonly live: Live;
  readonly toast: Toast;
  /** Says it to a screen reader. */
  readonly announce: (text: string) => void;
  /** The page that is shown. */
  def: PageDef;
  readonly mount: (def: PageDef, focus: boolean) => void;
}

export function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** The address that is open, without its host. */
export const here = (win: Window): string => `${win.location.pathname}${win.location.search}`;

export function isArchived(state: AppState, project: string | null): boolean {
  if (project === null) return false;
  const p = state.projects?.find((x) => x.id === project);
  return p?.archived === true || p?.status === 'archived';
}

export function removeProjectFromList(list: readonly ProjectSummary[], id: string): readonly ProjectSummary[] {
  return list.filter((p) => p.id !== id);
}

export function fallbackProject(list: readonly ProjectSummary[], remembered: string | null): ProjectSummary | null {
  if (remembered !== null) {
    const hit = list.find((p) => p.id === remembered);
    if (hit) return hit;
  }
  return list.find((p) => !p.archived && p.status !== 'archived') ?? list[0] ?? null;
}

/** What someone may do in `project`, by what is known now. */
export function permsOn({ demo, store }: Shared, project: string | null): PermissionContext {
  const s = store.get();
  return permissionContext({ demo, me: s.me, project, projects: s.projects, archived: isArchived(s, project) });
}

/** The same in the selected project. */
export const permsNow = (shared: Shared): PermissionContext => permsOn(shared, shared.store.get().selectedProject);
export const canNow = (shared: Shared, cap: Capability): boolean => can(cap, permsNow(shared));
