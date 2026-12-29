// Which project is open: chosen by the address, by hand or by what was open last, and what happens
// when it is no longer there.

import type { PopWatch } from '../pops.ts';
import { readLastProject, rememberProject } from '../project-memory.ts';
import { parseRoute, projectPageHref } from '../routes.ts';
import type { PageDef } from '../routes.ts';
import { clearProjectScope } from '../store.ts';
import type { ProjectSummary } from '../types.ts';
import { OVERVIEW_PAGE, isProjectPage } from './pages.ts';
import { fallbackProject, here, removeProjectFromList } from './shared.ts';
import type { Shared } from './shared.ts';

export interface SelectOptions {
  readonly push?: boolean;
  readonly replace?: boolean;
  readonly page?: PageDef;
  readonly search?: string;
  readonly focus?: boolean;
  readonly fromDeepLink?: boolean;
}

export interface Selection {
  /** The project this panel is deleting now. */
  deleting: string | null;
  readonly selectProject: (id: string | null, opts?: SelectOptions) => void;
  /** Takes in the projects there are: opens one of them if none is open, or the open one is gone. */
  readonly applyProjects: (list: readonly ProjectSummary[]) => void;
  readonly handleWatchError: (project: string | undefined, status: number, error: string) => void;
  /** Opens the Overview of `next`, or of no project. */
  readonly openNext: (next: ProjectSummary | null) => void;
}

/** The project an address names in its query, as older ones do. */
export function queryProject(win: Window): string | null {
  try {
    const v = new URLSearchParams(win.location.search).get('project');
    return v !== null && /^[A-Za-z0-9._-]{1,64}$/.test(v) ? v : null;
  } catch {
    return null;
  }
}

export function createSelection(shared: Shared, popWatch: PopWatch): Selection {
  const { win, demo, storage, store, api, live, toast, announce, mount } = shared;

  const selectProject = (id: string | null, opts: SelectOptions = {}): void => {
    const s = store.get();
    const gen = s.projectGeneration + 1;
    popWatch.reset();
    if (id !== null) rememberProject(storage, id);
    store.set({
      ...clearProjectScope(),
      selectedProject: id,
      projectGeneration: gen,
      notFoundProject: null,
      switching: id !== null,
    });
    api.setProject(id);
    live.setProject(id);
    const targetDef = opts.page ?? shared.def;
    const targetPage = targetDef.scope === 'project' ? targetDef : OVERVIEW_PAGE;
    if (id !== null && isProjectPage(targetDef)) {
      const params = new URLSearchParams(opts.search ?? '');
      params.delete('project');
      const qs = params.toString();
      const target = projectPageHref(targetPage, id, demo) + (qs === '' ? '' : `?${qs}`);
      if (target !== here(win)) {
        if (opts.push === true) win.history.pushState(null, '', target);
        else if (opts.replace === true) win.history.replaceState(null, '', target);
      }
    }
    if (id !== null) {
      const name = s.projects?.find((p) => p.id === id)?.name ?? id;
      const proj = s.projects?.find((p) => p.id === id);
      const detail = proj === undefined ? '' : `, ${proj.status}${proj.run > 0 ? `, run ${String(proj.run)}` : ''}`;
      announce(`Switched to ${name}${detail}.`);
    }
    mount(opts.page ?? shared.def, opts.focus ?? true);
  };

  const applyProjects = (list: readonly ProjectSummary[]): void => {
    const s = store.get();
    const previous = s.projects;
    store.set({ projects: list, projectsError: null });
    const remembered = readLastProject(storage);
    const route = parseRoute(win.location.pathname);
    const explicit = route.canonical ? route.project : queryProject(win);

    if (demo) return;

    const current = store.get().selectedProject;
    if (current !== null) {
      if (list.some((p) => p.id === current)) {
        if (s.notFoundProject === current) store.set({ notFoundProject: null });
        if (!route.canonical) {
          const pageDef = route.page ?? OVERVIEW_PAGE;
          if (pageDef.scope === 'project') {
            const canonical = projectPageHref(pageDef, current, demo);
            const search = new URLSearchParams(win.location.search);
            search.delete('project');
            const qs = search.toString();
            win.history.replaceState(null, '', `${canonical}${qs === '' ? '' : `?${qs}`}`);
          }
        }
        return;
      }
      // The one who deletes it is taken to another by that.
      if (s.notFoundProject === current || self.deleting === current) return;
      if (explicit === current) {
        store.set({ notFoundProject: current, switching: false, overview: null, error: null });
        mount(shared.def, false);
        return;
      }
      // The remembered/selected project disappeared.
      const oldName = previous?.find((p) => p.id === current)?.name ?? current;
      const next = fallbackProject(list, remembered);
      if (next === null) {
        store.set({ ...clearProjectScope(), selectedProject: null, notFoundProject: null, switching: false });
        api.setProject(null);
        live.setProject(null);
        mount(shared.def, false);
        return;
      }
      toast(`No longer a member of ${oldName}. Opened ${next.name}.`);
      selectProject(next.id, { page: shared.def, replace: route.canonical ? false : true, focus: false });
      return;
    }

    if (explicit !== null) {
      if (list.some((p) => p.id === explicit)) {
        const page = route.page ?? OVERVIEW_PAGE;
        selectProject(explicit, { page, search: win.location.search, focus: false });
      } else {
        store.set({ selectedProject: explicit, notFoundProject: explicit, switching: false });
        mount(route.page ?? OVERVIEW_PAGE, false);
      }
      return;
    }

    if (list.length === 0) {
      mount(route.page ?? shared.def, false);
      return;
    }
    const next = fallbackProject(list, remembered);
    if (next === null) return;
    const page = route.page ?? OVERVIEW_PAGE;
    const isProjectRoute = page.scope === 'project';
    selectProject(next.id, {
      page: isProjectRoute ? page : shared.def,
      replace: isProjectRoute,
      focus: false,
    });
    if (!isProjectRoute && queryProject(win) !== null) {
      const search = new URLSearchParams(win.location.search);
      search.delete('project');
      const qs = search.toString();
      win.history.replaceState(null, '', `${win.location.pathname}${qs === '' ? '' : `?${qs}`}`);
    }
  };

  const handleWatchError = (project: string | undefined, status: number, error: string): void => {
    const sel = store.get().selectedProject;
    if (project !== undefined && sel !== null && project !== sel) return;
    const target = project ?? sel;
    if (target === null) return;
    if (status === 404 || status === 403) {
      const list = store.get().projects;
      if (list !== null) store.set({ projects: removeProjectFromList(list, target) });
      const route = parseRoute(win.location.pathname);
      if (route.canonical && route.project === target) {
        store.set({ notFoundProject: target, switching: false, error: null });
        mount(shared.def, false);
        return;
      }
      const remaining = store.get().projects ?? [];
      const next = fallbackProject(remaining, readLastProject(storage));
      toast(`No longer available: ${target}.`);
      if (next !== null) {
        selectProject(next.id, { page: shared.def, replace: true, focus: false });
      } else {
        store.set({ ...clearProjectScope(), selectedProject: null, switching: false });
        api.setProject(null);
        live.setProject(null);
        mount(shared.def, false);
      }
      return;
    }
    store.set({ error, switching: false });
    toast(`The controller could not send ${target}: ${error}`);
  };

  /** Opens the Overview of `next`, or of no project. */
  const openNext = (next: ProjectSummary | null): void => {
    if (next !== null) {
      selectProject(next.id, { page: OVERVIEW_PAGE, push: true, focus: true });
      return;
    }
    if (demo) return;
    if (here(win) !== '/') win.history.pushState(null, '', '/');
    store.set({ ...clearProjectScope(), selectedProject: null, notFoundProject: null, switching: false });
    api.setProject(null);
    live.setProject(null);
    mount(OVERVIEW_PAGE, true);
  };

  const self: Selection = { deleting: null, selectProject, applyProjects, handleWatchError, openNext };
  return self;
}
