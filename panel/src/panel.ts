// The panel application: shell, pages, data and live updates, wired together. `app.ts` starts it
// with the browser's globals; tests start it with fakes.

import { ApiError, UnauthorizedError, createApi } from './api.ts';
import type { FetchFn } from './api.ts';
import { createAccess } from './access.ts';
import { AllPops } from './all-model.ts';
import { demoLanding } from './all-sim.ts';
import { createAll } from './all.ts';
import { field, openDialog } from './dialog.ts';
import { byId, h } from './dom.ts';
import { DEMO_NOW } from './format.ts';
import { ARCHIVE_ICON, LOCK_ICON, icon } from './icons.ts';
import { forgetKept, keep, takeKept } from './kept.ts';
import { Live, LiveRpcError, socketUrl } from './live.ts';
import type { SocketFactory } from './live.ts';
import { openPasswordDialog, openReauthDialog } from './auth.ts';
import { createAgents } from './agents.ts';
import { createFindings } from './findings.ts';
import { createFleet } from './fleet.ts';
import { createMembers } from './members.ts';
import { PopWatch, demoPop } from './pops.ts';
import type { Pop } from './pops.ts';
import { parseSimAgents, simAgentIds, simWorkers } from './mesh-sim.ts';
import { createOverview } from './overview.ts';
import type { Page, PageContext } from './page.ts';
import { createPlaceholder } from './placeholder.ts';
import { can, denyReason, permissionContext, roleOn } from './permissions-model.ts';
import type { PermissionContext } from './permissions-model.ts';
import { openCreateProjectDialog } from './project-dialogs.ts';
import { clearProjectMemory, memoryStorage, readLastProject, rememberProject } from './project-memory.ts';
import { statusLabel } from './project-switcher.ts';
import { createProjectSettings } from './project-settings.ts';
import { createProviders } from './providers.ts';
import { interceptLinks } from './router.ts';
import {
  CONTROLLER_NAV,
  PROJECT_NAV,
  isDemo,
  isProjectPath,
  loginUrl,
  pageId,
  pageUrl,
  parseRoute,
  projectPageHref,
} from './routes.ts';
import type { PageDef } from './routes.ts';
import { ProtocolError, parseLiveMessage, parseMe, parseProjectSummaries } from './schema.ts';
import { DRAWER_QUERY, createShell } from './shell.ts';
import { INITIAL_STATE, Store, clearProjectScope } from './store.ts';
import type { AppState } from './store.ts';
import { PageSync } from './sync.ts';
import { createTasks } from './tasks.ts';
import { createImprove } from './improve.ts';
import { isInvitePath, startInvite } from './invite.ts';
import { createNetwork } from './network.ts';
import { ResourceSync } from './resource-sync.ts';
import { createSettings } from './settings.ts';
import { createSkills } from './skills.ts';
import type { ThemeController } from './theme.ts';
import { createToasts } from './toast.ts';
import type { Invitation, LiveMessage, Member, OverviewResponse, ProjectMembersResponse, ProjectSummary } from './types.ts';
import { createWindows } from './windows.ts';
import type { Capability } from './permissions-model.ts';

export interface PanelEnv {
  readonly win: Window;
  readonly theme: ThemeController;
  readonly fetch: FetchFn;
  readonly socket: SocketFactory;
  /** Leaves the panel (for /login); default `location.assign`. */
  readonly navigate?: (url: string) => void;
}

/** How often the sample run pops something made up. */
const DEMO_POP_MS = 5000;
/** How long the tab is hidden before the controller is told: a short look elsewhere changes nothing. */
const HIDDEN_AFTER_MS = 10_000;
/** How long a reconnect takes before the panel says so. */
const SLOW_RECONNECT_MS = 2000;

export interface Panel {
  readonly store: Store<AppState>;
  stop(): void;
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** What the live socket is told a page shows; pages without data of their own show the overview's. */
function watchPageOf(def: PageDef): 'overview' | 'agents' | 'tasks' | 'fleet' | 'providers' | 'network' | 'improve' | 'settings' | 'all' {
  switch (pageId(def)) {
    case 'all':
      return 'all';
    case 'agents':
      return 'agents';
    case 'tasks':
      return 'tasks';
    case 'network':
      return 'network';
    case 'improve':
      return 'improve';
    case 'settings':
    case 'project-settings':
      return 'settings';
    case 'fleet':
      return 'fleet';
    case 'providers':
      return 'providers';
    default:
      return 'overview';
  }
}

function createPage(def: PageDef, ctx: PageContext): Page {
  switch (pageId(def)) {
    case 'overview':
      return createOverview(ctx);
    case 'all':
      return createAll(ctx);
    case 'agents':
      return createAgents(ctx);
    case 'tasks':
      return createTasks(ctx);
    case 'network':
      return createNetwork(ctx);
    case 'improve':
      return createImprove(ctx);
    case 'skills':
      return createSkills(ctx);
    case 'settings':
      return createSettings(ctx);
    case 'project-settings':
      return createProjectSettings(ctx);
    case 'fleet':
      return createFleet(ctx);
    case 'providers':
      return createProviders(ctx);
    case 'findings':
      return createFindings(ctx);
    case 'members':
      return createMembers(ctx);
    case 'access':
      return createAccess(ctx);
    default:
      return createPlaceholder(ctx);
  }
}

const OVERVIEW_PAGE: PageDef = PROJECT_NAV[0] ?? { path: '/', label: 'Overview', icon: [], scope: 'project', id: 'overview' };

function isArchived(state: AppState, project: string | null): boolean {
  if (project === null) return false;
  const p = state.projects?.find((x) => x.id === project);
  return p?.archived === true || p?.status === 'archived';
}

/** This tab's own storage, if the browser gives it any. */
function tabStorage(win: Window): Storage | null {
  try {
    return win.sessionStorage;
  } catch {
    return null;
  }
}

/** What the pages show, by the live message that brings it. */
const SHOWN = ['me', 'projects', 'overview', 'agents', 'agent', 'tasks', 'task', 'fleet', 'providers', 'network', 'improve', 'settings', 'all'] as const;

function shownMessages(s: AppState): object[] {
  return SHOWN.flatMap((type) => (s[type] === null ? [] : [{ type, project: s.selectedProject ?? undefined, data: s[type] }]));
}

function removeProjectFromList(list: readonly ProjectSummary[], id: string): readonly ProjectSummary[] {
  return list.filter((p) => p.id !== id);
}

function fallbackProject(list: readonly ProjectSummary[], remembered: string | null): ProjectSummary | null {
  if (remembered !== null) {
    const hit = list.find((p) => p.id === remembered);
    if (hit) return hit;
  }
  return list.find((p) => !p.archived && p.status !== 'archived') ?? list[0] ?? null;
}

export function startPanel(env: PanelEnv): Panel {
  const { win, theme } = env;
  const doc = win.document;
  const root = byId('app', HTMLElement, doc);
  const demo = isDemo(win.location.search);
  const storage = memoryStorage(win);
  const kept = tabStorage(win);
  const url = (): string => `${win.location.pathname}${win.location.search}`;
  const navigate =
    env.navigate ??
    ((url: string) => {
      win.location.assign(url);
    });

  if (isInvitePath(win.location.pathname)) {
    const invite = startInvite({ root, win, fetch: env.fetch, navigate });
    const store = new Store<AppState>(INITIAL_STATE);
    return {
      store,
      stop() {
        invite.stop();
        theme.dispose();
      },
    };
  }

  const toasts = createToasts({
    demo,
    open: (kind, id) => {
      windows.open(kind, id);
    },
  });
  const store = new Store<AppState>(INITIAL_STATE);
  const popWatch = new PopWatch();
  const allPops = new AllPops();
  const onAll = (): boolean => pageId(currentDef) === 'all';
  let popSeq = 0;
  /** Toasts the pops, and hands them to the page (the mesh bursts them). */
  const popUp = (list: readonly Pop[]): void => {
    if (list.length === 0) return;
    toasts.pop(list);
    store.set({ pops: { seq: ++popSeq, list } });
  };

  let signingOut = false;
  let reauthOpen = false;
  const api = createApi({
    fetch: env.fetch,
    demo,
    onUnauthorized: () => {
      if (signingOut) return;
      handleUnauthorized();
    },
  });

  // Assigned once below; `let` keeps the declaration ahead of the sync/windows closures.
  // eslint-disable-next-line prefer-const
  let live: Live;
  let page: Page | null = null;
  let noticeEl: HTMLElement | null = null;
  let currentDef: PageDef = OVERVIEW_PAGE;
  let mountedSpecial = '';
  let updateNotice: ((s: AppState) => void) | null = null;

  const selectedOf = (): string | null => store.get().selectedProject;
  const permsNow = (): PermissionContext => {
    const s = store.get();
    return permissionContext({
      demo,
      me: s.me,
      project: s.selectedProject,
      projects: s.projects,
      archived: isArchived(s, s.selectedProject),
    });
  };
  const canNow = (cap: Capability): boolean => can(cap, permsNow());

  function handleUnauthorized(): void {
    if (demo || reauthOpen || signingOut) return;
    reauthOpen = true;
    forgetKept(kept);
    const s = store.get();
    const projectName = s.projects?.find((p) => p.id === s.selectedProject)?.name ?? s.selectedProject;
    store.set({ sessionExpired: true, switching: false });
    toasts.show('Your session had expired. Nothing was changed; try again.');
    live.stop();
    openReauthDialog({
      fetch: env.fetch,
      projectName,
      toast: toasts.show,
      onSuccess: () => {
        reauthOpen = false;
        store.set({ sessionExpired: false });
        live.start();
        if (live.open) void loadIdentityOverSocket();
        else void loadIdentityHttp();
      },
      onSignOut: () => {
        reauthOpen = false;
        store.set({ sessionExpired: false });
        void rawLogout();
        clearProjectMemory(storage);
        windows.closeAll();
        navigate(loginUrl(win.location));
      },
    });
  }

  async function rawLogout(): Promise<void> {
    try {
      await env.fetch('/api/logout', {
        method: 'POST',
        headers: { 'X-Andaime-Request': '1', Accept: 'application/json' },
        credentials: 'same-origin',
      });
    } catch {
      // The session is being left anyway.
    }
  }

  const applyOverview = (r: OverviewResponse): void => {
    if ('error' in r) {
      store.set({ error: r.error, switching: false });
      return;
    }
    const pops = popWatch.observe(r, !doc.hidden);
    store.set({ overview: r, receivedAt: Date.now(), error: null, switching: false });
    // On "All work" every project pops alike, by what lands in it.
    if (!onAll()) popUp(pops);
  };

  const applyAll = (msg: Extract<LiveMessage, { readonly type: 'all' | 'all_changes' }>): void => {
    sync.apply(msg);
    const { all } = store.get();
    if (all && onAll()) popUp(allPops.observe(all, !doc.hidden));
  };

  // ---- Identity and projects ------------------------------------------------------------------

  const applyMe = (me: AppState['me']): void => {
    const before = store.get().me;
    const s = store.get();
    const prevRole = before !== null ? roleOn(before, s.selectedProject) : null;
    const newRole = me !== null ? roleOn(me, s.selectedProject) : null;
    store.set({ me, meError: null });
    if (me !== null && prevRole !== newRole && newRole !== null) {
      const name = s.projects?.find((p) => p.id === s.selectedProject)?.name ?? s.selectedProject ?? 'this project';
      shell.announce(`Your role on ${name} is now ${newRole}.`);
    }
  };

  const selectProject = (id: string | null, opts: { readonly push?: boolean; readonly replace?: boolean; readonly page?: PageDef; readonly search?: string; readonly focus?: boolean; readonly fromDeepLink?: boolean } = {}): void => {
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
    const targetDef = opts.page ?? currentDef;
    const targetPage = targetDef.scope === 'project' ? targetDef : OVERVIEW_PAGE;
    if (id !== null && isProjectPage(targetDef)) {
      const params = new URLSearchParams(opts.search ?? '');
      params.delete('project');
      const qs = params.toString();
      const target = projectPageHref(targetPage, id, demo) + (qs === '' ? '' : `?${qs}`);
      const here = `${win.location.pathname}${win.location.search}`;
      if (target !== here) {
        if (opts.push === true) win.history.pushState(null, '', target);
        else if (opts.replace === true) win.history.replaceState(null, '', target);
      }
    }
    if (id !== null) {
      const name = s.projects?.find((p) => p.id === id)?.name ?? id;
      const proj = s.projects?.find((p) => p.id === id);
      const detail = proj === undefined ? '' : `, ${proj.status}${proj.run > 0 ? `, run ${String(proj.run)}` : ''}`;
      shell.announce(`Switched to ${name}${detail}.`);
    }
    mount(opts.page ?? currentDef, opts.focus ?? true);
  };

  const queryProject = (): string | null => {
    try {
      const v = new URLSearchParams(win.location.search).get('project');
      return v !== null && /^[A-Za-z0-9._-]{1,64}$/.test(v) ? v : null;
    } catch {
      return null;
    }
  };

  /** The project this panel is deleting now. */
  let deleting: string | null = null;

  const applyProjects = (list: readonly ProjectSummary[]): void => {
    const s = store.get();
    const previous = s.projects;
    store.set({ projects: list, projectsError: null });
    const remembered = readLastProject(storage);
    const route = parseRoute(win.location.pathname);
    const explicit = route.canonical ? route.project : queryProject();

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
      if (s.notFoundProject === current || deleting === current) return;
      if (explicit === current) {
        store.set({ notFoundProject: current, switching: false, overview: null, error: null });
        mountedSpecial = '';
        mount(currentDef, false);
        return;
      }
      // The remembered/selected project disappeared.
      const oldName = previous?.find((p) => p.id === current)?.name ?? current;
      const next = fallbackProject(list, remembered);
      if (next === null) {
        store.set({ ...clearProjectScope(), selectedProject: null, notFoundProject: null, switching: false });
        api.setProject(null);
        live.setProject(null);
        mount(currentDef, false);
        return;
      }
      toasts.show(`No longer a member of ${oldName}. Opened ${next.name}.`);
      selectProject(next.id, { page: currentDef, replace: route.canonical ? false : true, focus: false });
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
      mountedSpecial = '';
      mount(route.page ?? currentDef, false);
      return;
    }
    const next = fallbackProject(list, remembered);
    if (next === null) return;
    const page = route.page ?? OVERVIEW_PAGE;
    const isProjectRoute = page.scope === 'project';
    selectProject(next.id, {
      page: isProjectRoute ? page : currentDef,
      replace: isProjectRoute,
      focus: false,
    });
    if (!isProjectRoute && queryProject() !== null) {
      const search = new URLSearchParams(win.location.search);
      search.delete('project');
      const qs = search.toString();
      win.history.replaceState(null, '', `${win.location.pathname}${qs === '' ? '' : `?${qs}`}`);
    }
  };

  const refreshProjectsHttp = async (): Promise<void> => {
    try {
      const list = await api.projects();
      applyProjects(list);
    } catch (e) {
      if (e instanceof UnauthorizedError) return;
      if (e instanceof ProtocolError || (e instanceof ApiError && (e.status === 404 || e.status === 401))) return; // legacy controller
      store.set({ projectsError: message(e) });
    }
  };

  const refreshMeHttp = async (): Promise<void> => {
    try {
      const me = await api.me();
      applyMe(me);
    } catch (e) {
      if (e instanceof UnauthorizedError) return;
      if (e instanceof ProtocolError || (e instanceof ApiError && (e.status === 404 || e.status === 401))) return;
      store.set({ meError: message(e) });
    }
  };

  async function loadIdentityHttp(): Promise<void> {
    if (demo) return;
    await Promise.all([refreshMeHttp(), refreshProjectsHttp()]);
  }

  async function loadIdentityOverSocket(): Promise<void> {
    if (demo || !live.open) return;
    try {
      const raw = await live.request('projects');
      applyProjects(parseProjectSummaries(raw));
    } catch (e) {
      if (e instanceof LiveRpcError && e.status === 401) {
        handleUnauthorized();
        return;
      }
      if (!(e instanceof ProtocolError) && !(e instanceof LiveRpcError && (e.status === 404 || e.status === 0))) {
        store.set({ projectsError: message(e) });
      }
    }
    try {
      const raw = await live.request('me');
      applyMe(parseMe(raw));
    } catch (e) {
      if (e instanceof LiveRpcError && e.status === 401) {
        handleUnauthorized();
        return;
      }
      if (!(e instanceof ProtocolError) && !(e instanceof LiveRpcError && (e.status === 404 || e.status === 0))) {
        store.set({ meError: message(e) });
      }
    }
  }

  const loadProjects = (): void => {
    if (demo) return;
    store.set({ projectsError: null });
    if (live.open) {
      void (async () => {
        try {
          applyProjects(parseProjectSummaries(await live.request('projects')));
        } catch {
          await refreshProjectsHttp();
        }
      })();
    } else {
      void refreshProjectsHttp();
    }
  };

  const refreshMe = (): void => {
    if (demo) return;
    if (live.open) {
      void (async () => {
        try {
          applyMe(parseMe(await live.request('me')));
        } catch {
          await refreshMeHttp();
        }
      })();
    } else {
      void refreshMeHttp();
    }
  };

  // The skills, or the one of this name. An answer that comes after another project was chosen is
  // dropped.
  const loadSkills = (name: string | null): void => {
    const asked = store.get().projectGeneration;
    const late = (): boolean => store.get().projectGeneration !== asked;
    const failed = (e: unknown): void => {
      if (e instanceof UnauthorizedError || late()) return;
      if (name !== null && e instanceof ApiError && e.status === 404) store.set({ skill: { name, detail: null }, skillsError: null });
      else store.set({ skillsError: message(e) });
    };
    if (name === null) {
      void api.skills().then((skills) => {
        if (!late()) store.set({ skills, skillsError: null });
      }, failed);
    } else {
      void api.skill(name).then((detail) => {
        if (!late()) store.set({ skill: { name, detail }, skillsError: null });
      }, failed);
    }
  };

  // ---- Administration loaders -----------------------------------------------------------------

  const loadProjectMembers = (projectArg?: string): void => {
    const project = projectArg ?? selectedOf();
    if (project === null || demo) return;
    store.set({ projectMembers: null, projectMembersError: null });
    void api.projectMembers(project).then(
      (res) => {
        if (selectedOf() !== project) return;
        store.set({ projectMembers: { project: res.project, members: res.members }, projectMembersError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectMembersError: message(e) });
      },
    );
  };

  const loadProjectInvites = (projectArg?: string): void => {
    const project = projectArg ?? selectedOf();
    if (project === null || demo) return;
    store.set({ projectInvites: null, projectInvitesError: null });
    void api.projectInvitations(project).then(
      (invitations) => {
        if (selectedOf() !== project) return;
        store.set({ projectInvites: { project, invitations }, projectInvitesError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectInvitesError: message(e) });
      },
    );
  };

  const loadUsers = (): void => {
    if (demo) return;
    void api.users().then(
      (users) => {
        store.set({ users, usersError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ usersError: message(e) });
      },
    );
  };

  const loadUserInvites = (): void => {
    if (demo) return;
    void api.userInvitations().then(
      (userInvites) => {
        store.set({ userInvites, userInvitesError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ userInvitesError: message(e) });
      },
    );
  };

  const loadAccess = (): void => {
    if (demo) return;
    const projects = store.get().projects ?? [];
    store.set({ accessMembers: null, accessMembersError: null, accessInvites: null, accessInvitesError: null });
    const jobs: { readonly kind: 'members' | 'invites'; readonly project: string; readonly promise: Promise<unknown> }[] = [];
    for (const p of projects) {
      jobs.push({ kind: 'members', project: p.id, promise: api.projectMembers(p.id) });
      jobs.push({ kind: 'invites', project: p.id, promise: api.projectInvitations(p.id) });
    }
    void Promise.allSettled(jobs.map((j) => j.promise)).then((results) => {
      const members: Record<string, readonly Member[]> = {};
      const invites: Invitation[] = [];
      let error: string | null = null;
      results.forEach((res, i) => {
        const job = jobs[i];
        if (job === undefined) return;
        if (res.status === 'fulfilled') {
          if (job.kind === 'members') members[job.project] = (res.value as ProjectMembersResponse).members;
          else invites.push(...(res.value as readonly Invitation[]));
        } else if (!(res.reason instanceof UnauthorizedError)) {
          error = message(res.reason);
        }
      });
      store.set({ accessMembers: members, accessInvites: invites, accessMembersError: error, accessInvitesError: error });
    });
  };

  const loadAudit = (): void => {
    if (demo) return;
    store.set({ audit: null, auditError: null });
    void api.audit().then(
      (audit) => {
        store.set({ audit, auditError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ auditError: message(e) });
      },
    );
  };

  const loadProjectAudit = (): void => {
    const project = selectedOf();
    if (project === null || demo) return;
    store.set({ projectAudit: null, projectAuditError: null });
    void api.projectAudit(project).then(
      (projectAudit) => {
        if (selectedOf() !== project) return;
        store.set({ projectAudit, projectAuditError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectAuditError: message(e) });
      },
    );
  };

  const openProjectDialog = (kind: 'new' | 'import'): void => {
    if (demo) {
      toasts.show('Sample data: projects are off in the demo.');
      return;
    }
    const dlgEnv = {
      api,
      toast: toasts.show,
      existingIds: (store.get().projects ?? []).map((p) => p.id),
      refreshProjects: () => {
        loadProjects();
      },
      openProject: (id: string) => {
        const list = store.get().projects ?? [];
        if (!list.some((p) => p.id === id)) {
          const optimistic: ProjectSummary = { id, name: id, status: 'created', phase: '', run: 0, archived: false, error: null, role: null };
          store.set({ projects: [...list, optimistic] });
        }
        const here = `${win.location.pathname}${win.location.search}`;
        const target = `/p/${encodeURIComponent(id)}/`;
        if (target !== here) win.history.pushState(null, '', target);
        selectProject(id, { page: OVERVIEW_PAGE, focus: true });
      },
    };
    openCreateProjectDialog(dlgEnv, kind !== 'new');
  };

  // ---- Live socket and sync -------------------------------------------------------------------

  // The live socket is created below; the sync and the windows only need to reach it on use.
  const windows = createWindows({
    doc,
    demo,
    live: {
      subscribe: (sub) => {
        live.subscribe(sub);
      },
      unsubscribe: (id) => {
        live.unsubscribe(id);
      },
    },
    project: () => selectedOf(),
  });
  const sync: PageSync = new PageSync({
    store,
    tell: (w) => {
      live.watch(w);
    },
  });
  const resources = new ResourceSync({ store });

  const retry = (): void => {
    live.refresh();
  };

  const stalePush = (msg: LiveMessage): boolean => {
    const project = 'project' in msg ? msg.project : undefined;
    if (project === undefined) return false;
    const sel = selectedOf();
    if (sel === null) return false;
    return project !== sel;
  };

  const handleWatchError = (project: string | undefined, status: number, error: string): void => {
    const sel = selectedOf();
    if (project !== undefined && sel !== null && project !== sel) return;
    const target = project ?? sel;
    if (target === null) return;
    if (status === 404 || status === 403) {
      const list = store.get().projects;
      if (list !== null) store.set({ projects: removeProjectFromList(list, target) });
      const route = parseRoute(win.location.pathname);
      if (route.canonical && route.project === target) {
        store.set({ notFoundProject: target, switching: false, error: null });
        mountedSpecial = '';
        mount(currentDef, false);
        return;
      }
      const remaining = store.get().projects ?? [];
      const next = fallbackProject(remaining, readLastProject(storage));
      toasts.show(`No longer available: ${target}.`);
      if (next !== null) {
        selectProject(next.id, { page: currentDef, replace: true, focus: false });
      } else {
        store.set({ ...clearProjectScope(), selectedProject: null, switching: false });
        api.setProject(null);
        live.setProject(null);
        mount(currentDef, false);
      }
      return;
    }
    store.set({ error, switching: false });
    toasts.show(`The controller could not send ${target}: ${error}`);
  };

  let slowTimer: ReturnType<typeof setTimeout> | undefined;
  /** Shows how the connection is; that it is lost, only when it takes a while and someone looks. */
  const showConnection = (): void => {
    clearTimeout(slowTimer);
    if (live.state !== 'reconnecting') store.set({ connection: live.state });
    else if (!doc.hidden) {
      slowTimer = setTimeout(() => {
        store.set({ connection: live.state });
      }, SLOW_RECONNECT_MS);
    }
  };

  const receive = (msg: LiveMessage): void => {
    if (msg.type === 'projects') {
      applyProjects(msg.data);
      return;
    }
    if (msg.type === 'me') {
      applyMe(msg.data);
      return;
    }
    if (msg.type === 'watch_error') {
      handleWatchError(msg.project, msg.status, msg.error);
      return;
    }
    if (windows.apply(msg)) return;
    if (stalePush(msg)) return;
    if (msg.type === 'overview') {
      applyOverview(msg.data);
      return;
    }
    if (msg.type === 'response') return;
    if (msg.type === 'all' || msg.type === 'all_changes') {
      applyAll(msg);
      return;
    }
    if ((sync.apply(msg) || resources.apply(msg)) && store.get().switching) store.set({ switching: false });
  };

  let unreadable = '';
  live = new Live({
    url: socketUrl(win.location, `/api/live${demo ? '?demo=1' : ''}`),
    socket: env.socket,
    probe: async () => {
      const generation = store.get().projectGeneration;
      try {
        const o = await api.overview();
        if (store.get().projectGeneration === generation) applyOverview(o);
        if (!demo && store.get().projects === null) await loadIdentityHttp();
        return 'ok';
      } catch (e) {
        if (e instanceof UnauthorizedError) return 'signed-out';
        // Any other answer comes from a controller that is up, and the socket says what is wrong.
        // Only a proxy's 502 to 504 do not.
        const answered = e instanceof ProtocolError || (e instanceof ApiError && e.status > 0 && (e.status < 502 || e.status > 504));
        return answered ? 'ok' : 'down';
      }
    },
    onMessage: receive,
    onError: (err) => {
      const text = `The controller sent a message this panel could not read: ${err.message}`;
      // It comes again with every push: one toast says it, the page keeps saying it.
      if (text !== unreadable) toasts.show(text);
      unreadable = text;
      if (!sync.unreadable(err.messageType, text)) store.set({ error: text });
    },
    onState: (connection) => {
      // What happens while the socket is down is not news when it comes back.
      if (connection === 'reconnecting') {
        popWatch.reset();
        allPops.reset();
      }
      showConnection();
      if (connection === 'open' && !demo) void loadIdentityOverSocket();
    },
  });

  const setParam = (name: string, value: string | null): void => {
    const rest: Record<string, string | null> = {};
    for (const [k, v] of new URLSearchParams(win.location.search)) if (k !== 'demo') rest[k] = v;
    rest[name] = value;
    const target = pageUrl(win.location.pathname, demo, rest);
    if (target !== `${win.location.pathname}${win.location.search}`) win.history.replaceState(null, '', target);
  };

  const signOut = (): void => {
    signingOut = true;
    api.logout().then(
      () => {
        clearProjectMemory(storage);
        windows.closeAll();
        live.stop();
        navigate('/login');
      },
      (e: unknown) => {
        signingOut = false;
        if (!(e instanceof UnauthorizedError)) toasts.show(`Could not sign out: ${message(e)}`);
        else {
          clearProjectMemory(storage);
          windows.closeAll();
          live.stop();
          navigate('/login');
        }
      },
    );
  };

  const changePassword = (): void => {
    openPasswordDialog(api, toasts.show);
  };

  const archiveCurrentProject = (): void => {
    const project = selectedOf();
    if (project === null) return;
    if (!canNow('project.archive')) {
      toasts.show(denyReason('project.archive', permsNow()));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    openDialog(document, {
      title: `Archive ${name}?`,
      text: 'Its pages become read-only for everyone, and new runs cannot start until it is unarchived. History stays readable.',
      submit: {
        label: 'Archive project',
        kind: 'bad',
        run: async () => {
          await api.archiveProject(project);
          toasts.show(`${name} is archived.`);
          loadProjects();
        },
      },
    });
  };

  /** Opens the Overview of `next`, or of no project. */
  const openNext = (next: ProjectSummary | null): void => {
    if (next !== null) {
      selectProject(next.id, { page: OVERVIEW_PAGE, push: true, focus: true });
      return;
    }
    if (demo) return;
    if (`${win.location.pathname}${win.location.search}` !== '/') win.history.pushState(null, '', '/');
    store.set({ ...clearProjectScope(), selectedProject: null, notFoundProject: null, switching: false });
    api.setProject(null);
    live.setProject(null);
    mount(OVERVIEW_PAGE, true);
  };

  const deleteCurrentProject = (): void => {
    const project = selectedOf();
    if (project === null) return;
    if (!canNow('project.delete')) {
      toasts.show(denyReason('project.delete', permsNow()));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    const typed = h('input', { class: 'inp', type: 'text', required: '', pattern: project, title: project, autocomplete: 'off', spellcheck: 'false' });
    openDialog(document, {
      title: `Delete ${name}?`,
      text: 'Its code, its runs and everything its agents did are removed for good. This cannot be undone.',
      fields: [field(`Type ${project} to confirm`, typed)],
      submit: {
        label: 'Delete for good',
        kind: 'bad',
        run: async () => {
          deleting = project;
          try {
            await api.deleteProject(project, typed.value.trim());
          } finally {
            deleting = null;
          }
          toasts.show(`${name} is deleted.`);
          const left = removeProjectFromList(store.get().projects ?? [], project);
          store.set({ projects: left });
          openNext(fallbackProject(left, null));
          loadProjects();
        },
      },
    });
  };

  const unarchiveCurrentProject = (): void => {
    const project = selectedOf();
    if (project === null) return;
    if (!canNow('project.unarchive')) {
      toasts.show(denyReason('project.unarchive', permsNow()));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    void api.unarchiveProject(project).then(
      () => {
        toasts.show(`${name} is active again.`);
        loadProjects();
      },
      (e: unknown) => {
        if (!(e instanceof UnauthorizedError)) toasts.show(`Could not unarchive ${name}: ${message(e)}`);
      },
    );
  };

  const shell = createShell({
    root,
    demo,
    theme,
    toast: toasts.show,
    toastsEl: toasts.el,
    drawerMedia: 'matchMedia' in win ? win.matchMedia(DRAWER_QUERY) : null,
    onSignOut: signOut,
    storage,
    onCreateProject: () => {
      openProjectDialog('new');
    },
    onImportProject: () => {
      openProjectDialog('import');
    },
    onArchiveProject: archiveCurrentProject,
    onUnarchiveProject: unarchiveCurrentProject,
    onRetryProjects: loadProjects,
    onChangePassword: changePassword,
  });

  // ---- Project notices and special states -----------------------------------------------------

  const buildNotice = (state: AppState, project: string): HTMLElement | null => {
    if (demo || state.me === null) return null;
    const summary = state.projects?.find((p) => p.id === project);
    const name = summary?.name ?? project;
    const me = state.me;
    const role = roleOn(me, project);
    const isAdmin = me.global_role === 'admin';
    if (summary?.archived === true || summary?.status === 'archived') {
      const unarchive = h('button', { class: 'btn', type: 'button' }, 'Unarchive');
      unarchive.hidden = !canNow('project.unarchive');
      unarchive.addEventListener('click', unarchiveCurrentProject);
      const remove = h('button', { class: 'btn', type: 'button' }, 'Delete');
      remove.hidden = !canNow('project.delete');
      remove.addEventListener('click', deleteCurrentProject);
      return h(
        'div',
        { class: 'proj-state archive-banner', id: 'ro-note' },
        icon(ARCHIVE_ICON, 16),
        h('strong', null, 'Archived'),
        h('span', null, 'This project is read-only.'),
        unarchive,
        remove,
      );
    }
    if (isAdmin || role === 'owner') return null;
    let roleName: string;
    let text: string;
    if (role === 'viewer') {
      roleName = 'Viewer';
      text = `You’re a Viewer on ${name}. Actions are off; ask an Operator or an Admin if you need to make changes.`;
    } else if (role === 'auditor') {
      roleName = 'Auditor';
      text = `You’re an Auditor on ${name}. Actions are off; you can read the project’s activity.`;
    } else if (role === 'developer') {
      roleName = 'Developer';
      text = `You’re a Developer on ${name}. Run controls, settings and member management are off for your role.`;
    } else if (role === 'operator') {
      roleName = 'Operator';
      text = `You’re an Operator on ${name}. Settings editing, member management and archiving need the Owner role.`;
    } else {
      roleName = 'View only';
      text = `You’re viewing ${name} read-only. Actions are off for your role.`;
    }
    const badge = h('span', { class: `badge ro-badge role-${roleName.toLowerCase().replace(/\s+/g, '-')}` }, roleName);
    return h('p', { class: 'ro', id: 'ro-note' }, icon(LOCK_ICON, 14), badge, h('span', null, text));
  };

  const updateChrome = (state: AppState): void => {
    if (noticeEl === null) return;
    const project = selectedOf();
    let next: HTMLElement | null = null;
    if (project !== null && currentDef.scope === 'project') next = buildNotice(state, project);
    else if (currentDef.scope === 'controller' && state.me?.global_role === 'auditor') {
      next = h(
        'p',
        { class: 'ro', id: 'ro-note' },
        icon(LOCK_ICON, 14),
        h('span', { class: 'badge ro-badge role-auditor' }, 'Auditor'),
        h('span', null, 'You’re an Auditor. Controller pages are read-only for your role.'),
      );
    }
    if (next === null) {
      noticeEl.hidden = true;
      noticeEl.replaceChildren();
    } else {
      noticeEl.hidden = false;
      noticeEl.replaceChildren(next);
    }
    updateNotice?.(state);
  };

  const specialFor = (state: AppState, def: PageDef): { readonly kind: 'normal' | 'notfound' | 'empty' | 'error'; readonly key: string } => {
    const project = state.selectedProject;
    if (demo) return { kind: 'normal', key: 'normal' };
    if (project !== null && state.notFoundProject === project) {
      return { kind: 'notfound', key: `notfound:${project}` };
    }
    if ((def.scope === 'project' || pageId(def) === 'all') && project === null && state.projects?.length === 0) {
      return { kind: 'empty', key: `empty:${state.me?.user?.id ?? ''}:${state.me?.global_role ?? ''}` };
    }
    if (def.scope === 'project' && project !== null) {
      const summary = state.projects?.find((p) => p.id === project);
      if (summary?.status === 'error') return { kind: 'error', key: `error:${project}:${String(canNow('project.start'))}:${summary.error ?? ''}` };
    }
    return { kind: 'normal', key: 'normal' };
  };

  // ---- Mounting and routing -------------------------------------------------------------------

  let mounted = 0;

  const buildSpecialPage = (state: AppState, kind: 'notfound' | 'empty' | 'error'): { el: HTMLElement; heading: HTMLElement } => {
    if (kind === 'notfound') {
      const heading = h('h1', { tabindex: -1 }, 'Project not found');
      const list = state.projects ?? [];
      const next = fallbackProject(list, readLastProject(storage));
      const go = h('button', { class: 'btn btn-ink', type: 'button' }, next === null ? 'Go to Overview' : 'Go to project');
      go.addEventListener('click', () => {
        openNext(next);
      });
      return {
        el: h('div', { class: 'page page-notfound' }, h('section', { class: 'panel proj-special' }, heading, h('p', { class: 'note' }, 'There is no project you can open at this address.'), go)),
        heading,
      };
    }
    if (kind === 'empty') {
      const heading = h('h1', { tabindex: -1 }, 'No projects yet.');
      const admin = state.me?.global_role === 'admin';
      const actions = h('div', { class: 'empty-acts' });
      if (admin) {
        const create = h('button', { class: 'btn btn-ink', type: 'button' }, 'New project');
        create.addEventListener('click', () => {
          openProjectDialog('new');
        });
        const imp = h('button', { class: 'btn', type: 'button' }, 'Import project');
        imp.addEventListener('click', () => {
          openProjectDialog('import');
        });
        actions.append(create, imp);
      }
      const text = admin ? 'Create a project or import a repository to get started.' : 'Ask an administrator to invite you to a project; the invitation link will take you straight in.';
      return {
        el: h('div', { class: 'page page-empty-projects' }, h('section', { class: 'panel proj-special' }, heading, h('p', { class: 'note' }, text), actions)),
        heading,
      };
    }
    const project = state.selectedProject ?? '';
    const summary = state.projects?.find((p) => p.id === project);
    const name = summary?.name ?? project;
    const heading = h('h1', { tabindex: -1 }, name);
    const starts = canNow('project.start');
    const again = h('button', { class: 'btn', type: 'button' }, starts ? 'Start it again' : 'Look again');
    again.addEventListener('click', () => {
      again.disabled = true;
      void (starts ? api.startProject(project) : Promise.resolve())
        .catch((e: unknown) => {
          toasts.show(`Could not start the project: ${message(e)}`);
        })
        .finally(() => {
          again.disabled = false;
          loadProjects();
          live.refresh();
        });
    });
    return {
      el: h(
        'div',
        { class: 'page page-project-error' },
        h(
          'section',
          { class: 'panel proj-special' },
          h('div', { class: 'hdr-t' }, heading, h('span', { class: 'badge b-stopped' }, statusLabel('error'))),
          h('p', { class: 'note' }, summary?.error ?? 'The controller gave no reason.'),
          again,
        ),
      ),
      heading,
    };
  };

  const mount = (def: PageDef, focus: boolean): void => {
    const state = store.get();
    if (onAll() && pageId(def) !== 'all') {
      // What landed was told there: the page it goes to starts from what it finds.
      popWatch.reset();
      allPops.reset();
    }
    currentDef = def;
    page?.destroy();
    page = null;
    noticeEl = null;
    updateNotice = null;
    const gen = ++mounted;
    const current = (): boolean => gen === mounted;
    const projectAtMount = state.selectedProject;
    const special = specialFor(state, def);
    mountedSpecial = special.key;

    if (special.kind !== 'normal') {
      const built = buildSpecialPage(state, special.kind);
      shell.main.replaceChildren(built.el);
      shell.setPage(def);
      doc.title = `Andaime · ${special.kind === 'notfound' ? 'Project not found' : special.kind === 'empty' ? 'No projects' : 'Project error'}`;
      if (focus) {
        win.scrollTo(0, 0);
        built.heading.focus({ preventScroll: true });
      }
      return;
    }

    const ensureProjectParam = (): void => {
      api.setProject(projectAtMount);
      live.setProject(projectAtMount);
    };
    ensureProjectParam();

    const watching = { done: false };
    const ctx: PageContext = {
      def,
      demo,
      api,
      toast: toasts.show,
      retry,
      request: (op: string, args?: Readonly<Record<string, unknown>>) => live.request(op, args),
      now: () => Date.now(),
      params: new URLSearchParams(win.location.search),
      setParam: (name, value) => {
        if (current()) setParam(name, value);
      },
      watch: (detail) => {
        if (!current()) return;
        watching.done = true;
        sync.watch({ page: watchPageOf(def), detail, ...(projectAtMount === null ? {} : { project: projectAtMount }) });
      },
      signOut,
      openWindow: windows.open,
      get project() {
        return store.get().selectedProject === projectAtMount ? projectAtMount : null;
      },
      get projectName() {
        const s = store.get();
        return s.projects?.find((p) => p.id === projectAtMount)?.name ?? projectAtMount;
      },
      get archived() {
        return isArchived(store.get(), projectAtMount);
      },
      get perms() {
        return permissionContext({
          demo,
          me: store.get().me,
          project: projectAtMount,
          projects: store.get().projects,
          archived: isArchived(store.get(), projectAtMount),
        });
      },
      can: (cap) =>
        can(cap, permissionContext({ demo, me: store.get().me, project: projectAtMount, projects: store.get().projects, archived: isArchived(store.get(), projectAtMount) })),
      deny: (cap) =>
        denyReason(cap, permissionContext({ demo, me: store.get().me, project: projectAtMount, projects: store.get().projects, archived: isArchived(store.get(), projectAtMount) })),
      href: (path, params) =>
        params === undefined ? projectHref(path, projectAtMount, demo) : projectUrl(path, demo, params, projectAtMount),
      loadSkills: (name) => {
        if (current()) loadSkills(name);
      },
      loadMembers: () => {
        loadProjectMembers(projectAtMount ?? undefined);
      },
      loadProjectInvites: () => {
        loadProjectInvites(projectAtMount ?? undefined);
      },
      loadUsers,
      loadUserInvites,
      loadAccess,
      loadProjectAudit,
      loadAudit,
      loadProjects,
      deleteProject: deleteCurrentProject,
      refreshMe,
      openProjectDialog,
      changePassword,
    };
    const next = createPage(def, ctx);
    if (!watching.done) sync.watch({ page: watchPageOf(def), detail: null, ...(projectAtMount === null ? {} : { project: projectAtMount }) });
    resources.watch(watchPageOf(def), projectAtMount);

    noticeEl = h('div', { class: 'proj-chrome' });
    page = next;
    shell.main.replaceChildren(noticeEl, next.el);
    shell.setPage(def);
    doc.title = `Andaime · ${def.label}`;
    next.update(store.get());
    updateChrome(store.get());
    if (focus) {
      win.scrollTo(0, 0);
      next.heading.focus({ preventScroll: true });
    }
  };

  // Project-aware href helpers used by pages (kept here to avoid circular imports).
  function projectHref(path: string, project: string | null, isDemoMode: boolean): string {
    if (project === null) return pageUrl(path, isDemoMode, {});
    const def = [...PROJECT_NAV, ...CONTROLLER_NAV].find((p) => p.path === path && p.scope === (path === '/members' ? 'project' : undefined));
    if (path === '/members') {
      const members = PROJECT_NAV.find((p) => pageId(p) === 'members');
      return members === undefined ? path : projectPageHref(members, project, isDemoMode);
    }
    if (def !== undefined) return projectPageHref(def, project, isDemoMode);
    return pageUrl(path, isDemoMode, {}, project);
  }

  function projectUrl(path: string, isDemoMode: boolean, params: Readonly<Record<string, string | null>>, project: string | null): string {
    if (project !== null && isProjectPath(path)) {
      return pageUrl(path, isDemoMode, params, project);
    }
    return pageUrl(path, isDemoMode, params);
  }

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
        if (push && target !== `${win.location.pathname}${win.location.search}`) win.history.pushState(null, '', target);
        mount(pageDef, true);
        return;
      }
      if (id !== selectedOf()) {
        if (store.get().projects !== null && !(store.get().projects ?? []).some((p) => p.id === id)) {
          const target = `${url.pathname}${url.search}`;
          if (push && target !== `${win.location.pathname}${win.location.search}`) win.history.pushState(null, '', target);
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
      const here = `${win.location.pathname}${win.location.search}`;
      if (push && target !== here) win.history.pushState(null, '', target);
      mount(pageDef, true);
      return;
    }
    const pageDef = route.page ?? OVERVIEW_PAGE;
    const target = `${url.pathname}${url.search}`;
    const here = `${win.location.pathname}${win.location.search}`;
    if (push && target !== here) win.history.pushState(null, '', target);
    if (pageDef.scope === 'project' && !demo) {
      const proj = selectedOf();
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
        const proj = selectedOf();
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

  const render = (state: AppState): void => {
    root.classList.toggle('is-loading', state.overview === null);
    root.classList.toggle('load-failed', state.overview === null && state.error !== null);
    shell.update(state);
    const special = specialFor(state, currentDef);
    if (special.key !== mountedSpecial) {
      mount(currentDef, false);
      return;
    }
    updateChrome(state);
    page?.update(state);
  };
  const unsubscribe = store.subscribe(render);

  // ---- Boot -----------------------------------------------------------------------------------

  // The initial project from a canonical URL applies before the first watch so the socket starts
  // on the right project; legacy URLs resolve once the projects list arrives.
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
    const qp = queryProject();
    if (qp !== null) {
      const gen = store.get().projectGeneration + 1;
      store.set({ selectedProject: qp, projectGeneration: gen, switching: true, notFoundProject: null });
      api.setProject(qp);
    }
  }
  currentDef = bootRoute.page ?? OVERVIEW_PAGE;
  mount(currentDef, false);
  render(store.get());

  const stopLinks = interceptLinks(doc, (url) => {
    shell.closeDrawer();
    shell.closeOverlays();
    navigateTo(url, true);
  });
  const onPopState = (): void => {
    shell.closeDrawer();
    shell.closeOverlays();
    applyLocation(true);
  };
  // A tab nobody sees keeps its socket and tells the controller, which then sends it little. Seen
  // again, it is brought up to date at once. A browser counts a window under others as hidden too.
  let hiddenTimer: ReturnType<typeof setTimeout> | undefined;
  const onVisibility = (): void => {
    clearTimeout(hiddenTimer);
    if (doc.hidden) {
      if (!demo && !store.get().sessionExpired) keep(kept, url(), shownMessages(store.get()));
      hiddenTimer = setTimeout(() => {
        live.setHidden(true);
        popWatch.leave();
      }, HIDDEN_AFTER_MS);
      return;
    }
    forgetKept(kept);
    // The question first: its answer then does not wait for what changed.
    live.wake();
    live.setHidden(false);
    showConnection();
  };
  // Each may be the first sign of life after a sleep, a frozen tab or a lost network.
  const onWake = (): void => {
    live.wake();
  };
  win.addEventListener('popstate', onPopState);
  win.addEventListener('online', onWake);
  win.addEventListener('focus', onWake);
  win.addEventListener('pageshow', onWake);
  doc.addEventListener('resume', onWake);
  doc.addEventListener('visibilitychange', onVisibility);

  if (store.get().selectedProject !== null) rememberProject(storage, store.get().selectedProject ?? '');
  // The browser threw this tab away while it was hidden: it shows what it had until news comes.
  const before = takeKept(kept, url());
  if ('wasDiscarded' in doc && doc.wasDiscarded === true) {
    for (const text of before) {
      try {
        const msg = parseLiveMessage(text);
        if (msg) receive(msg);
      } catch {
        // From before an update of the panel: the controller sends it as it is now.
      }
    }
    popWatch.reset();
  }
  live.start();
  onVisibility();
  let demoPops = 0;
  const demoAgents = parseSimAgents(new URLSearchParams(win.location.search).get('agents'));
  const demoTimer = demo
    ? setInterval(() => {
        const { overview: o, all } = store.get();
        if (doc.hidden) return;
        if (onAll()) {
          if (all) receive({ type: 'all_changes', data: demoLanding(demoPops++, all, DEMO_NOW) });
          return;
        }
        if (!o) return;
        popUp([demoPop(demoPops++, simAgentIds(o.clusters, demoAgents), simWorkers(o.clusters))]);
      }, DEMO_POP_MS)
    : null;

  return {
    store,
    stop() {
      if (demoTimer !== null) clearInterval(demoTimer);
      live.stop();
      stopLinks();
      win.removeEventListener('popstate', onPopState);
      win.removeEventListener('online', onWake);
      win.removeEventListener('focus', onWake);
      win.removeEventListener('pageshow', onWake);
      doc.removeEventListener('resume', onWake);
      doc.removeEventListener('visibilitychange', onVisibility);
      clearTimeout(hiddenTimer);
      clearTimeout(slowTimer);
      unsubscribe();
      windows.closeAll();
      page?.destroy();
      shell.dispose();
      theme.dispose();
    },
  };
}

function isProjectPage(def: PageDef): boolean {
  return def.scope === 'project';
}
