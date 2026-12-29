// The panel application: shell, pages, data and live updates, wired together. `app.ts` starts it
// with the browser's globals; tests start it with fakes. Its parts are in `panel/`, and share what
// `panel/shared.ts` names.

import { ApiError, UnauthorizedError, createApi } from './api.ts';
import type { FetchFn } from './api.ts';
import { AllPops } from './all-model.ts';
import { demoLanding } from './all-sim.ts';
import { byId, h } from './dom.ts';
import { DEMO_NOW } from './format.ts';
import { Live, socketUrl } from './live.ts';
import type { SocketFactory } from './live.ts';
import { PopWatch, demoPop } from './pops.ts';
import type { Pop } from './pops.ts';
import { parseSimAgents, simAgentIds, simWorkers } from './mesh-sim.ts';
import type { Page, PageContext } from './page.ts';
import { can, denyReason } from './permissions-model.ts';
import { memoryStorage, rememberProject } from './project-memory.ts';
import { interceptLinks } from './router.ts';
import { isDemo, pageId, pageUrl } from './routes.ts';
import type { PageDef } from './routes.ts';
import { ProtocolError } from './schema.ts';
import { DRAWER_QUERY, createShell } from './shell.ts';
import { INITIAL_STATE, Store } from './store.ts';
import type { AppState } from './store.ts';
import { PageSync } from './sync.ts';
import { isInvitePath, startInvite } from './invite.ts';
import { ResourceSync } from './resource-sync.ts';
import type { ThemeController } from './theme.ts';
import { createToasts } from './toast.ts';
import type { LiveMessage, OverviewResponse } from './types.ts';
import { createWindows } from './windows.ts';
import { createNavigation, openFirst } from './panel/navigation.ts';
import { noticeFor } from './panel/notice.ts';
import { pageLoads } from './panel/page-loads.ts';
import { OVERVIEW_PAGE, createPage, projectHref, projectUrl, watchPageOf } from './panel/pages.ts';
import { createProjectActions } from './panel/project-actions.ts';
import { createSelection } from './panel/selection.ts';
import { createSession } from './panel/session.ts';
import { here, isArchived, permsOn } from './panel/shared.ts';
import type { Shared } from './panel/shared.ts';
import { buildSpecialPage, specialFor } from './panel/special-pages.ts';
import { restoreTab, tabStorage, watchTab } from './panel/tab.ts';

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
/** How long a reconnect takes before the panel says so. */
const SLOW_RECONNECT_MS = 2000;

export interface Panel {
  readonly store: Store<AppState>;
  stop(): void;
}

export function startPanel(env: PanelEnv): Panel {
  const { win, theme } = env;
  const doc = win.document;
  const root = byId('app', HTMLElement, doc);
  const demo = isDemo(win.location.search);
  const storage = memoryStorage(win);
  const kept = tabStorage(win);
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
  const onAll = (): boolean => pageId(shared.def) === 'all';
  let popSeq = 0;
  /** Toasts the pops, and hands them to the page (the mesh bursts them). */
  const popUp = (list: readonly Pop[]): void => {
    if (list.length === 0) return;
    toasts.pop(list);
    store.set({ pops: { seq: ++popSeq, list } });
  };

  const api = createApi({
    fetch: env.fetch,
    demo,
    onUnauthorized: () => {
      session.handleUnauthorized();
    },
  });

  let unreadable = '';
  const live = new Live({
    url: socketUrl(win.location, `/api/live${demo ? '?demo=1' : ''}`),
    socket: env.socket,
    probe: async () => {
      const generation = store.get().projectGeneration;
      try {
        const o = await api.overview();
        if (store.get().projectGeneration === generation) applyOverview(o);
        if (!demo && store.get().projects === null) await session.loadIdentityHttp();
        return 'ok';
      } catch (e) {
        if (e instanceof UnauthorizedError) return 'signed-out';
        // Any other answer comes from a controller that is up, and the socket says what is wrong.
        // Only a proxy's 502 to 504 do not.
        const answered = e instanceof ProtocolError || (e instanceof ApiError && e.status > 0 && (e.status < 502 || e.status > 504));
        return answered ? 'ok' : 'down';
      }
    },
    onMessage: (msg) => {
      receive(msg);
    },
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
      if (connection === 'open' && !demo) void session.loadIdentityOverSocket();
    },
  });

  const shared: Shared = {
    win,
    demo,
    storage,
    store,
    api,
    live,
    toast: toasts.show,
    announce: (text) => {
      shell.announce(text);
    },
    def: OVERVIEW_PAGE,
    mount,
  };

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
    project: () => store.get().selectedProject,
  });
  const selection = createSelection(shared, popWatch);
  const session = createSession(shared, {
    fetch: env.fetch,
    navigate,
    kept,
    closeWindows: windows.closeAll,
    applyProjects: selection.applyProjects,
  });
  const actions = createProjectActions(shared, selection, session.loadProjects);
  const { navigateTo, applyLocation } = createNavigation(shared, selection);

  // ---- What the live socket brings ------------------------------------------------------------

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

  const sync: PageSync = new PageSync({
    store,
    tell: (w) => {
      live.watch(w);
    },
  });
  const resources = new ResourceSync({ store });

  const stalePush = (msg: LiveMessage): boolean => {
    const project = 'project' in msg ? msg.project : undefined;
    if (project === undefined) return false;
    const sel = store.get().selectedProject;
    if (sel === null) return false;
    return project !== sel;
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
      selection.applyProjects(msg.data);
      return;
    }
    if (msg.type === 'me') {
      session.applyMe(msg.data);
      return;
    }
    if (msg.type === 'watch_error') {
      selection.handleWatchError(msg.project, msg.status, msg.error);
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

  const shell = createShell({
    root,
    demo,
    theme,
    toast: toasts.show,
    toastsEl: toasts.el,
    drawerMedia: 'matchMedia' in win ? win.matchMedia(DRAWER_QUERY) : null,
    onSignOut: session.signOut,
    storage,
    onCreateProject: () => {
      actions.openProjectDialog('new');
    },
    onImportProject: () => {
      actions.openProjectDialog('import');
    },
    onArchiveProject: actions.archiveCurrentProject,
    onUnarchiveProject: actions.unarchiveCurrentProject,
    onRetryProjects: session.loadProjects,
    onChangePassword: session.changePassword,
  });

  // ---- Mounting -------------------------------------------------------------------------------

  let page: Page | null = null;
  let noticeEl: HTMLElement | null = null;
  let mountedSpecial = '';
  let updateNotice: ((s: AppState) => void) | null = null;

  const updateChrome = (state: AppState): void => {
    if (noticeEl === null) return;
    const next = noticeFor(shared, actions, state);
    if (next === null) {
      noticeEl.hidden = true;
      noticeEl.replaceChildren();
    } else {
      noticeEl.hidden = false;
      noticeEl.replaceChildren(next);
    }
    updateNotice?.(state);
  };

  const setParam = (name: string, value: string | null): void => {
    const rest: Record<string, string | null> = {};
    for (const [k, v] of new URLSearchParams(win.location.search)) if (k !== 'demo') rest[k] = v;
    rest[name] = value;
    const target = pageUrl(win.location.pathname, demo, rest);
    if (target !== here(win)) win.history.replaceState(null, '', target);
  };

  let mounted = 0;

  function mount(def: PageDef, focus: boolean): void {
    const state = store.get();
    if (onAll() && pageId(def) !== 'all') {
      // What landed was told there: the page it goes to starts from what it finds.
      popWatch.reset();
      allPops.reset();
    }
    shared.def = def;
    page?.destroy();
    page = null;
    noticeEl = null;
    updateNotice = null;
    const gen = ++mounted;
    const current = (): boolean => gen === mounted;
    const projectAtMount = state.selectedProject;
    const special = specialFor(shared, state, def);
    mountedSpecial = special.key;

    if (special.kind !== 'normal') {
      const built = buildSpecialPage(shared, selection, actions, session.loadProjects, state, special.kind);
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
      retry: () => {
        live.refresh();
      },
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
      signOut: session.signOut,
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
        return permsOn(shared, projectAtMount);
      },
      can: (cap) => can(cap, permsOn(shared, projectAtMount)),
      deny: (cap) => denyReason(cap, permsOn(shared, projectAtMount)),
      href: (path, params) =>
        params === undefined ? projectHref(path, projectAtMount, demo) : projectUrl(path, demo, params, projectAtMount),
      ...pageLoads(shared, projectAtMount, current),
      loadProjects: session.loadProjects,
      deleteProject: actions.deleteCurrentProject,
      refreshMe: session.refreshMe,
      openProjectDialog: actions.openProjectDialog,
      changePassword: session.changePassword,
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
  }

  const render = (state: AppState): void => {
    root.classList.toggle('is-loading', state.overview === null);
    root.classList.toggle('load-failed', state.overview === null && state.error !== null);
    shell.update(state);
    const special = specialFor(shared, state, shared.def);
    if (special.key !== mountedSpecial) {
      mount(shared.def, false);
      return;
    }
    updateChrome(state);
    page?.update(state);
  };
  const unsubscribe = store.subscribe(render);

  // ---- Boot -----------------------------------------------------------------------------------

  openFirst(shared);
  mount(shared.def, false);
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
  win.addEventListener('popstate', onPopState);
  const tab = watchTab(shared, kept, popWatch, showConnection);

  if (store.get().selectedProject !== null) rememberProject(storage, store.get().selectedProject ?? '');
  restoreTab(win, kept, popWatch, receive);
  live.start();
  tab.look();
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
      tab.stop();
      clearTimeout(slowTimer);
      unsubscribe();
      windows.closeAll();
      page?.destroy();
      shell.dispose();
      theme.dispose();
    },
  };
}
