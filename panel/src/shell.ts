// The frame around every page. From 900 px: the design's dark sidebar (brand, project switcher,
// pages, and at the bottom the controller's state, the machine, the account and the theme). Below
// that: a top bar with the brand, the project and a menu button that slides the same sidebar in
// as a drawer.

import { Drawer } from './drawer.ts';
import { h, setAttr, setText } from './dom.ts';
import { brandMark } from './brand.ts';
import { CLOSE_ICON, MENU_ICON, icon } from './icons.ts';
import type { ConnectionState } from './live.ts';
import { can, permissionContext } from './permissions-model.ts';
import type { Capability } from './permissions-model.ts';
import { createProjectSwitcher } from './project-switcher.ts';
import type { ProjectSwitcher } from './project-switcher.ts';
import { createRadioGroup } from './radiogroup.ts';
import { ACCESS_PAGE, ALL_PAGE, CONTROLLER_NAV, MEMBERS_PAGE, PAGES, PROJECT_NAV, PROJECT_SETTINGS_PAGE, href, pageId, projectPageHref } from './routes.ts';
import type { PageDef } from './routes.ts';
import { SKELETON } from './skeleton.ts';
import type { AppState } from './store.ts';
import type { ThemeChoice, ThemeController } from './theme.ts';
import type { Toast } from './toast.ts';
import { createUserMenu } from './user-menu.ts';

export const DRAWER_QUERY = '(width < 900px)';

const CONNECTION_TEXT: Readonly<Record<ConnectionState, string>> = {
  connecting: 'Connecting…',
  open: 'Controller healthy',
  reconnecting: 'Reconnecting…',
  stopped: 'Signed out',
};

export interface ShellOptions {
  readonly root: HTMLElement;
  readonly demo: boolean;
  readonly theme: ThemeController;
  readonly toast: Toast;
  readonly toastsEl: HTMLElement;
  /** `DRAWER_QUERY`, or `null` where `matchMedia` is missing (the drawer then always works). */
  readonly drawerMedia: MediaQueryList | null;
  readonly onSignOut: () => void;
  readonly storage: Storage | null;
  readonly onCreateProject: () => void;
  readonly onImportProject: () => void;
  readonly onArchiveProject: () => void;
  readonly onUnarchiveProject: () => void;
  readonly onRetryProjects: () => void;
  readonly onChangePassword: () => void;
}

export interface Shell {
  readonly main: HTMLElement;
  setPage(page: PageDef): void;
  update(state: AppState): void;
  closeDrawer(): void;
  closeOverlays(): void;
  /** Opens the drawer and expands the project switcher (phone top-bar project button). */
  openSwitcher(): void;
  announce(text: string): void;
  dispose(): void;
}

function healthLine(): { readonly el: HTMLElement; set(state: ConnectionState): void } {
  const dot = h('span', { class: 'dot8', 'aria-hidden': 'true' });
  const text = h('span');
  const el = h('p', { class: 'health' }, dot, text);
  return {
    el,
    set(state) {
      setAttr(dot, 'class', `dot8 conn-${state}`);
      setText(text, CONNECTION_TEXT[state]);
    },
  };
}

function navLink(def: PageDef, hrefValue: string): HTMLAnchorElement {
  return h(
    'a',
    { class: 'nv', href: hrefValue, 'data-path': def.path, 'data-page': pageId(def) },
    icon(def.icon),
    def.label,
  );
}

export function createShell(opts: ShellOptions): Shell {
  const { root, demo, theme } = opts;
  let state: AppState | null = null;
  let currentPage: PageDef = PAGES[0] ?? PROJECT_SETTINGS_PAGE;
  const projectOf = (): string | null => state?.selectedProject ?? null;
  const perms = (): ReturnType<typeof permissionContext> =>
    permissionContext({
      demo,
      me: state?.me ?? null,
      project: state?.selectedProject ?? null,
      projects: state?.projects ?? null,
    });
  const allowed = (cap: Capability): boolean => can(cap, perms());

  // Top bar (narrow screens).
  const topChip = h('span', { class: 'top-proj-txt sk' }, SKELETON.project.chip);
  const topProj: HTMLElement = demo
    ? h('span', { class: 'top-proj' }, topChip)
    : h('button', { class: 'top-proj', type: 'button', 'aria-label': 'Switch project' }, topChip);
  const topDot = h('span', { class: 'dot8', 'aria-hidden': 'true' });
  const topState = h('span', { class: 'sr-only' });
  const menu = h('button', { class: 'menu-btn', type: 'button' }, icon(MENU_ICON, 20), h('span', { class: 'sr-only' }, 'Menu'));
  const brand = h('a', { class: 'brand', href: href('/', demo) }, brandMark(), h('span', null, 'andaime'));
  const topbar = h(
    'div',
    { class: 'topbar' },
    brand,
    topProj,
    h('span', { class: 'top-live' }, topDot, topState),
    menu,
  );

  // Sidebar, and the drawer on narrow screens.
  const close = h('button', { class: 'drawer-close', type: 'button' }, icon(CLOSE_ICON, 20), h('span', { class: 'sr-only' }, 'Close menu'));

  const switcher: ProjectSwitcher = createProjectSwitcher({
    doc: root.ownerDocument,
    demo,
    storage: opts.storage,
    hrefFor: (id) => projectPageHref(currentPage.scope === 'project' ? currentPage : (PAGES[0] ?? PROJECT_SETTINGS_PAGE), id, demo),
    canCreate: () => allowed('project.create'),
    canArchive: () => state?.selectedProject !== null && state?.selectedProject !== undefined && allowed('project.archive'),
    canUnarchive: () => state?.selectedProject !== null && state?.selectedProject !== undefined && allowed('project.unarchive'),
    onCreate: opts.onCreateProject,
    onImport: opts.onImportProject,
    onArchive: opts.onArchiveProject,
    onUnarchive: opts.onUnarchiveProject,
    onRetry: opts.onRetryProjects,
    onOpen: opts.onRetryProjects,
    onClose: () => undefined,
  });

  // Legacy / demo navigation: the eight flat links, exactly as before.
  const legacyLinks: HTMLAnchorElement[] = PAGES.map((p) => navLink(p, href(p.path, demo)));
  const legacyNav = h('nav', { 'aria-label': 'Main', 'data-nav': 'legacy' }, h('ul', { class: 'navlist' }, legacyLinks.map((a) => h('li', null, a))));

  // Multi-project navigation: project and controller groups.
  const makeLinks = (defs: readonly PageDef[]): HTMLAnchorElement[] => defs.map((d) => navLink(d, projectPageHref(d, null, demo)));
  const projectLinks = makeLinks(PROJECT_NAV);
  const controllerLinks = makeLinks(CONTROLLER_NAV);
  const projectGroup = h(
    'div',
    { class: 'nav-group', 'data-nav': 'project' },
    h('p', { class: 'nav-k' }, 'Project'),
    h('ul', { class: 'navlist' }, projectLinks.map((a) => h('li', null, a))),
  );
  const navSep = h('hr', { class: 'nav-sep' });
  const controllerGroup = h(
    'div',
    { class: 'nav-group', 'data-nav': 'controller' },
    h('p', { class: 'nav-k' }, 'Controller'),
    h('ul', { class: 'navlist' }, controllerLinks.map((a) => h('li', null, a))),
  );
  const groupNav = h('nav', { 'aria-label': 'Main', 'data-nav': 'groups' }, projectGroup, navSep, controllerGroup);

  // Above both: every project at once, for who may see more than one.
  const allLink = navLink(ALL_PAGE, href(ALL_PAGE.path, demo));
  const allNav = h('nav', { 'aria-label': 'All projects', 'data-nav': 'all', hidden: !demo }, h('ul', { class: 'navlist' }, h('li', null, allLink)));

  const health = healthLine();
  const machine = h('p', { class: 'mono sk' }, '0 cores · 0 GB · v0.0.0');
  // Legacy single-owner footer (kept when no principal is loaded).
  const signedIn = h('span', { class: 'sk' }, `Signed in as ${SKELETON.controller.signed_in}`);
  const legacySignOut = h('button', { class: 'linkbtn', type: 'button' }, 'Sign out');
  legacySignOut.addEventListener('click', opts.onSignOut);
  const legacyFoot = h('p', { class: 'foot-legacy' }, signedIn, ' · ', legacySignOut);
  const sampleFoot = h('p', { class: 'foot-sample' }, 'Sample data');
  const userMenu = createUserMenu({
    demo,
    membersHref: () => (allowed('members.view') && projectOf() !== null ? projectPageHref(MEMBERS_PAGE, projectOf(), demo) : null),
    accessHref: () => (allowed('access.view') ? projectPageHref(ACCESS_PAGE, null, demo) : null),
    activityHref: () => (allowed('audit.view') && projectOf() !== null ? `${projectPageHref(PROJECT_SETTINGS_PAGE, projectOf(), demo)}#activity` : null),
    onChangePassword: opts.onChangePassword,
    onSignOut: opts.onSignOut,
  });
  const themes = createRadioGroup<ThemeChoice>({
    label: 'Theme',
    className: 'themes',
    options: [
      { value: 'light', label: 'Light' },
      { value: 'dark', label: 'Dark' },
      { value: 'system', label: 'System' },
    ],
    value: theme.choice,
    onChange: (v) => {
      theme.set(v);
    },
  });
  const unsubscribeTheme = theme.subscribe((choice) => {
    themes.set(choice);
  });
  const side = h(
    'div',
    { class: 'side', id: 'sidebar' },
    h('div', { class: 'side-head' }, h('div', { class: 'brand' }, brandMark(), h('span', null, 'andaime')), close),
    switcher.trigger,
    switcher.panel,
    allNav,
    legacyNav,
    groupNav,
    h('div', { class: 'foot' }, health.el, machine, legacyFoot, sampleFoot, userMenu.el, themes.el),
  );

  // The backdrop sits between the top bar and the drawer, in the masthead's stacking context.
  const backdrop = h('div', { class: 'backdrop', 'aria-hidden': 'true' });
  const masthead = h('header', { class: 'masthead' }, topbar, backdrop, side);
  const main = h('main', { class: 'main', id: 'main', tabindex: -1 });
  // Connection changes after the first are announced; the first "healthy" is not news.
  const announcer = h('p', { class: 'sr-only', role: 'status' });
  root.replaceChildren(masthead, main, opts.toastsEl, announcer);

  const drawer = new Drawer({
    panel: side,
    toggle: menu,
    close,
    backdrop,
    outside: [topbar, main],
    media: opts.drawerMedia,
    root: root.ownerDocument.documentElement,
  });

  if (!demo) {
    topProj.addEventListener('click', () => {
      drawer.open();
      switcher.open();
      switcher.focusCurrent();
    });
  }
  legacySignOut.addEventListener('click', opts.onSignOut);

  let connection: ConnectionState | null = null;
  const setConnection = (stateName: ConnectionState): void => {
    if (stateName === connection) return;
    const before = connection;
    connection = stateName;
    health.set(stateName);
    setAttr(topDot, 'class', `dot8 conn-${stateName}`);
    setText(topState, CONNECTION_TEXT[stateName]);
    if (before !== null && before !== 'connecting') setText(announcer, CONNECTION_TEXT[stateName]);
  };
  setConnection('connecting');

  const updateHrefs = (s: AppState): void => {
    const project = s.selectedProject;
    setAttr(brand, 'href', project !== null && !demo ? `/p/${encodeURIComponent(project)}/` : href('/', demo));
    for (const a of legacyLinks) {
      const path = a.dataset['path'] ?? '/';
      setAttr(a, 'href', href(path, demo));
    }
    for (const a of [...projectLinks, ...controllerLinks]) {
      const id = a.dataset['page'];
      const def = [...PROJECT_NAV, ...CONTROLLER_NAV].find((p) => pageId(p) === id);
      if (def !== undefined) setAttr(a, 'href', projectPageHref(def, project, demo));
    }
  };

  const setOverlayVisibility = (s: AppState): void => {
    const multi = s.me !== null || s.projects !== null;
    const legacy = !multi;
    legacyNav.hidden = !legacy;
    groupNav.hidden = legacy;
    const projectHas = projectLinks.filter((a) => a.closest('li')?.hidden !== true).length > 0;
    const controllerHas = controllerLinks.some((a) => a.closest('li')?.hidden !== true);
    // Labels appear only when both groups have content; a lone list reads as the plain nav.
    projectGroup.querySelector('.nav-k')?.toggleAttribute('hidden', !controllerHas);
    controllerGroup.querySelector('.nav-k')?.toggleAttribute('hidden', !projectHas);
    navSep.toggleAttribute('hidden', !(projectHas && controllerHas));
    projectGroup.toggleAttribute('hidden', !projectHas);
    controllerGroup.toggleAttribute('hidden', !controllerHas);
  };

  return {
    main,
    setPage(page) {
      currentPage = page;
      for (const a of [allLink, ...legacyLinks, ...projectLinks, ...controllerLinks]) {
        setAttr(a, 'aria-current', a.dataset['page'] === pageId(page) ? 'page' : null);
      }
    },
    update(next) {
      state = next;
      const o = next.overview ?? SKELETON;
      const selected = next.selectedProject === null ? null : (next.projects?.find((p) => p.id === next.selectedProject) ?? null);
      const demoChip = o.project.chip;
      if (demo) {
        setText(topChip, demoChip);
        topChip.classList.remove('sk');
      } else {
        const label = selected !== null
          ? (selected.run > 0 ? `${selected.name} · run ${String(selected.run)}` : selected.name)
          : next.projects?.length === 0
            ? 'No projects'
            : demoChip;
        setText(topChip, label);
        topChip.classList.toggle('sk', selected === null && next.projects === null && next.me !== null);
        setAttr(topProj, 'aria-label', `Switch project, current: ${selected?.name ?? label}`);
        setAttr(topProj, 'disabled', next.projects?.length === 0 ? '' : null);
      }
      const c = o.controller;
      const memory = c.mem_gb === null ? [] : [`${c.mem_gb} GB`];
      setText(machine, [`${c.cores} cores`, ...memory, `v${c.version}`].join(' · '));
      // It comes with a project's Overview: before the first project there is none.
      machine.hidden = next.overview === null && next.projects?.length === 0;
      setText(signedIn, `Signed in as ${c.signed_in}`);
      // Account footer: legacy line, sample label, or the account menu.
      const me = next.me;
      legacyFoot.hidden = demo || me !== null;
      sampleFoot.hidden = !demo;
      userMenu.update(next);

      // Nav visibility in multi-project mode.
      const pctx = perms();
      const hasSelected = next.selectedProject !== null;
      for (const a of projectLinks) {
        const li = a.closest('li');
        if (!li) continue;
        const id = a.dataset['page'];
        const allowed =
          id === 'members'
            ? can('members.view', pctx)
            : id === 'project-settings'
              ? can('project.configure', pctx) || can('members.view', pctx) || can('audit.view', pctx)
              : can('project.view', pctx);
        // Until the project list arrives, keep links visible; once it is known to be empty,
        // only a selected project unlocks them.
        li.hidden = !(allowed && (hasSelected || next.projects === null));
      }
      for (const a of controllerLinks) {
        const id = a.dataset['page'];
        const li = a.closest('li');
        if (!li) continue;
        if (id === 'access') li.hidden = !can('access.view', pctx);
        else li.hidden = !can('controller.view', pctx);
      }
      projectGroup.toggleAttribute('data-empty', !hasSelected);
      allNav.hidden = !demo && (next.projects?.length ?? 0) < 2;
      updateHrefs(next);
      setOverlayVisibility(next);
      switcher.update(next);
      setConnection(next.connection);
    },
    closeDrawer() {
      switcher.close(false);
      userMenu.close(false);
      drawer.close(false);
    },
    closeOverlays() {
      switcher.close(false);
      userMenu.close(false);
    },
    openSwitcher() {
      drawer.open();
      switcher.open();
      switcher.focusCurrent();
    },
    announce(text) {
      setText(announcer, text);
    },
    dispose() {
      drawer.dispose();
      unsubscribeTheme();
      switcher.dispose();
      userMenu.dispose();
    },
  };
}
