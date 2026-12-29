// Where the panel goes: by a link, by the browser's history, and at the start.

import { parseRoute, projectPageHref } from '../routes.ts';
import { clearProjectScope } from '../store.ts';
import { OVERVIEW_PAGE } from './pages.ts';
import { queryProject } from './selection.ts';
import type { Selection } from './selection.ts';
import { here } from './shared.ts';
import type { Shared } from './shared.ts';

export interface Navigation {
  readonly navigateTo: (url: URL, push: boolean) => void;
  /** Shows what the address bar says. */
  readonly applyLocation: (focus: boolean) => void;
}

export function createNavigation(shared: Shared, { selectProject }: Selection): Navigation {
  const { win, demo, store, api, live, mount } = shared;

  const navigateTo = (url: URL, push: boolean): void => {
    const route = parseRoute(url.pathname);
    if (route.canonical) {
      const pageDef = route.page ?? OVERVIEW_PAGE;
      const id = route.project;
      if (id === null) {
        mount(OVERVIEW_PAGE, true);
        return;
      }
      if (demo) {
        const target = `${url.pathname}${url.search}`;
        if (push && target !== here(win)) win.history.pushState(null, '', target);
        mount(pageDef, true);
        return;
      }
      if (id !== store.get().selectedProject) {
        if (store.get().projects !== null && !(store.get().projects ?? []).some((p) => p.id === id)) {
          const target = `${url.pathname}${url.search}`;
          if (push && target !== here(win)) win.history.pushState(null, '', target);
          const gen = store.get().projectGeneration + 1;
          store.set({ ...clearProjectScope(), selectedProject: id, notFoundProject: id, switching: false, projectGeneration: gen });
          api.setProject(id);
          live.setProject(id);
          mount(pageDef, true);
          return;
        }
        selectProject(id, { page: pageDef, search: url.search, push, focus: true });
        return;
      }
      const target = `${url.pathname}${url.search}`;
      if (push && target !== here(win)) win.history.pushState(null, '', target);
      mount(pageDef, true);
      return;
    }
    const pageDef = route.page ?? OVERVIEW_PAGE;
    const target = `${url.pathname}${url.search}`;
    if (push && target !== here(win)) win.history.pushState(null, '', target);
    if (pageDef.scope === 'project' && !demo) {
      const proj = store.get().selectedProject;
      if (proj !== null && store.get().projects !== null) {
        // Legacy alias once the project is known: rewrite to the canonical URL with replaceState.
        const canonical = projectPageHref(pageDef, proj, demo);
        win.history.replaceState(null, '', `${canonical}${url.search}`);
      }
    }
    mount(pageDef, true);
  };

  const applyLocation = (focus: boolean): void => {
    const route = parseRoute(win.location.pathname);
    if (!route.canonical) {
      const pageDef = route.page ?? OVERVIEW_PAGE;
      if (!demo && pageDef.scope === 'project') {
        const proj = store.get().selectedProject;
        if (proj !== null && store.get().projects !== null) {
          const canonical = projectPageHref(pageDef, proj, demo);
          win.history.replaceState(null, '', `${canonical}${win.location.search}`);
          mount(pageDef, focus);
          return;
        }
      }
      mount(pageDef, focus);
      return;
    }
    navigateTo(new URL(win.location.href), false);
  };

  return { navigateTo, applyLocation };
}

/** The initial project from a canonical URL applies before the first watch so the socket starts
 * on the right project; legacy URLs resolve once the projects list arrives. */
export function openFirst(shared: Shared): void {
  const { win, demo, store, api } = shared;
  const bootRoute = parseRoute(win.location.pathname);
  if (!demo && bootRoute.canonical && bootRoute.project !== null) {
    const gen = store.get().projectGeneration + 1;
    store.set({
      selectedProject: bootRoute.project,
      projectGeneration: gen,
      switching: true,
      notFoundProject: null,
    });
    api.setProject(bootRoute.project);
  } else if (!demo && !bootRoute.canonical) {
    const qp = queryProject(win);
    if (qp !== null) {
      const gen = store.get().projectGeneration + 1;
      store.set({ selectedProject: qp, projectGeneration: gen, switching: true, notFoundProject: null });
      api.setProject(qp);
    }
  }
  shared.def = bootRoute.page ?? OVERVIEW_PAGE;
}
