// The panel's pages. The controller serves the same shell for each path, so the panel can switch
// between them without reloading. `?demo` (on any page) shows the mockup's sample run.
// Canonical project URLs are `/p/<project>/<page>`; the unprefixed paths remain accepted aliases.

export type IconPart =
  | { readonly path: string }
  | { readonly circle: { readonly cx: number; readonly cy: number; readonly r: number } }
  | { readonly rect: { readonly x: number; readonly y: number; readonly width: number; readonly height: number; readonly rx: number } };

export type PageScope = 'project' | 'controller';

export interface PageDef {
  readonly path: string;
  readonly label: string;
  readonly icon: readonly IconPart[];
  readonly scope?: PageScope;
  /** Stable page id when two pages share a path (controller Settings and Project settings). */
  readonly id?: string;
}

export const PAGES: readonly PageDef[] = [
  { path: '/', label: 'Overview', scope: 'project', id: 'overview', icon: [{ path: 'M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z' }] },
  {
    path: '/agents',
    label: 'Agents',
    scope: 'project',
    id: 'agents',
    icon: [
      { circle: { cx: 9, cy: 8, r: 3.5 } },
      { path: 'M2.5 20c.8-3.6 3.4-5.5 6.5-5.5s5.7 1.9 6.5 5.5M16 4.5a3.5 3.5 0 010 7M18.5 14.8c1.7.8 2.7 2.6 3 5.2' },
    ],
  },
  { path: '/tasks', label: 'Tasks and merge gate', scope: 'project', id: 'tasks', icon: [{ path: 'M9 6h11M9 12h11M9 18h11M4 6l1 1 2-2M4 12l1 1 2-2M4 18l1 1 2-2' }] },
  {
    path: '/fleet',
    label: 'Fleet',
    scope: 'controller',
    id: 'fleet',
    icon: [
      { rect: { x: 3, y: 4, width: 18, height: 7, rx: 2 } },
      { rect: { x: 3, y: 13, width: 18, height: 7, rx: 2 } },
      { path: 'M7 7.5h.01M7 16.5h.01' },
    ],
  },
  {
    path: '/network',
    label: 'Network',
    scope: 'controller',
    id: 'network',
    icon: [
      { circle: { cx: 12, cy: 12, r: 9 } },
      { path: 'M3 12h18M12 3c2.5 2.6 3.8 5.6 3.8 9s-1.3 6.4-3.8 9c-2.5-2.6-3.8-5.6-3.8-9S9.5 5.6 12 3z' },
    ],
  },
  { path: '/providers', label: 'Providers and limits', scope: 'controller', id: 'providers', icon: [{ path: 'M4 18a8 8 0 1116 0M12 18l4-6' }] },
  { path: '/improve', label: 'Playbooks', scope: 'project', id: 'improve', icon: [{ path: 'M4 5a2 2 0 012-2h13v16H6a2 2 0 00-2 2zM4 21V5M8 7h7' }] },
  { path: '/skills', label: 'Skills', scope: 'project', id: 'skills', icon: [{ path: 'M9 18h6M10 21h4M12 3a6 6 0 00-3.6 10.8c.7.6 1.1 1.3 1.1 2.2h5c0-.9.4-1.6 1.1-2.2A6 6 0 0012 3z' }] },
  {
    path: '/settings',
    label: 'Settings and security',
    scope: 'controller',
    id: 'settings',
    icon: [{ path: 'M12 3l8 3v6c0 4.5-3.4 8.3-8 9-4.6-.7-8-4.5-8-9V6z' }, { path: 'M9 12l2 2 4-4' }],
  },
];

export const MEMBERS_PAGE: PageDef = {
  path: '/members',
  label: 'Members',
  scope: 'project',
  id: 'members',
  icon: [
    { circle: { cx: 9, cy: 8, r: 3.5 } },
    { path: 'M2.5 20c.8-3.6 3.4-5.5 6.5-5.5s5.7 1.9 6.5 5.5M17 8v6M14 11h6' },
  ],
};

/** All findings of the project. It is not in the sidebar: most projects have none, and the Overview
 * leads to it where there are some. */
export const FINDINGS_PAGE: PageDef = { path: '/findings', label: 'Found and confirmed', scope: 'project', id: 'findings', icon: [] };

export const PROJECT_SETTINGS_PAGE: PageDef = {
  path: '/settings',
  label: 'Project settings',
  scope: 'project',
  id: 'project-settings',
  icon: [{ path: 'M4 6h16M4 12h16M4 18h16' }, { circle: { cx: 9, cy: 6, r: 2 } }, { circle: { cx: 15, cy: 12, r: 2 } }, { circle: { cx: 9, cy: 18, r: 2 } }],
};

export const ACCESS_PAGE: PageDef = {
  path: '/access',
  label: 'People and access',
  scope: 'controller',
  id: 'access',
  icon: [
    { circle: { cx: 9, cy: 8, r: 3.5 } },
    { path: 'M2.5 20c.8-3.6 3.4-5.5 6.5-5.5s5.7 1.9 6.5 5.5M16 11l2 2 4-4' },
  ],
};

/** Every project at once: of no project, and above them all in the sidebar. */
export const ALL_PAGE: PageDef = {
  path: '/all',
  label: 'All work',
  scope: 'controller',
  id: 'all',
  icon: [{ circle: { cx: 6, cy: 6, r: 2.5 } }, { circle: { cx: 6, cy: 18, r: 2.5 } }, { circle: { cx: 18, cy: 12, r: 2.5 } }, { path: 'M8.3 7.2l7.4 3.7M8.3 16.8l7.4-3.7' }],
};

/** The pages shown under the project group in the sidebar, in order. */
export const PROJECT_NAV: readonly PageDef[] = [
  PAGES[0] ?? PROJECT_SETTINGS_PAGE,
  PAGES[1] ?? PROJECT_SETTINGS_PAGE,
  PAGES[2] ?? PROJECT_SETTINGS_PAGE,
  PAGES[6] ?? PROJECT_SETTINGS_PAGE,
  PAGES[7] ?? PROJECT_SETTINGS_PAGE,
  MEMBERS_PAGE,
  PROJECT_SETTINGS_PAGE,
];

/** The pages shown under the controller group in the sidebar, in order. */
export const CONTROLLER_NAV: readonly PageDef[] = [
  PAGES[3] ?? ACCESS_PAGE,
  PAGES[4] ?? ACCESS_PAGE,
  PAGES[5] ?? ACCESS_PAGE,
  PAGES[8] ?? ACCESS_PAGE,
  ACCESS_PAGE,
];

const OVERVIEW = PAGES[0] ?? { path: '/', label: 'Overview', icon: [], scope: 'project', id: 'overview' };
const ALL_PAGES: readonly PageDef[] = [...PAGES, MEMBERS_PAGE, FINDINGS_PAGE, PROJECT_SETTINGS_PAGE, ACCESS_PAGE, ALL_PAGE];

/** The page id used by routing and page construction. */
export function pageId(def: PageDef): string {
  return def.id ?? def.path;
}

export function isProjectPage(def: PageDef): boolean {
  return def.scope === 'project';
}

/** The legacy page definitions by path, ignoring trailing slashes. */
export function findPage(pathname: string): PageDef | null {
  const path = pathname.replace(/\/+$/, '') || '/';
  return PAGES.find((p) => p.path === path) ?? (path === '/members' ? MEMBERS_PAGE : path === '/findings' ? FINDINGS_PAGE : path === '/access' ? ACCESS_PAGE : path === ALL_PAGE.path ? ALL_PAGE : null);
}

/** The page for a legacy path, or the Overview for any path the panel does not know. */
export function pageFor(pathname: string): PageDef {
  return findPage(pathname) ?? OVERVIEW;
}

export interface ParsedRoute {
  /** The project in `/p/<project>/...`, or null for an unprefixed path. */
  readonly project: string | null;
  readonly page: PageDef | null;
  /** True when the path starts with `/p/`. */
  readonly canonical: boolean;
}

const PROJECT_SEGMENTS: Readonly<Record<string, PageDef>> = {
  '': OVERVIEW,
  agents: PAGES[1] ?? OVERVIEW,
  tasks: PAGES[2] ?? OVERVIEW,
  improve: PAGES[6] ?? OVERVIEW,
  skills: PAGES[7] ?? OVERVIEW,
  members: MEMBERS_PAGE,
  findings: FINDINGS_PAGE,
  settings: PROJECT_SETTINGS_PAGE,
};

/** Parses `/p/<project>/<page>` and the legacy unprefixed paths. */
export function parseRoute(pathname: string): ParsedRoute {
  if (pathname === '/p' || pathname.startsWith('/p/')) {
    const afterP = pathname.slice(3);
    if (pathname.startsWith('/p/') && afterP.startsWith('/')) {
      // `/p//evil/...` is not a project path.
      return { project: null, page: null, canonical: true };
    }
    const rest = afterP.replace(/\/+$/, '');
    const slash = rest.indexOf('/');
    const rawProject = slash === -1 ? rest : rest.slice(0, slash);
    const restPath = slash === -1 ? '' : rest.slice(slash + 1).replace(/\/+$/, '');
    let project: string;
    try {
      project = decodeURIComponent(rawProject);
    } catch {
      return { project: null, page: null, canonical: true };
    }
    if (project === '') return { project: null, page: null, canonical: true };
    return { project, page: PROJECT_SEGMENTS[restPath] ?? null, canonical: true };
  }
  return { project: null, page: findPage(pathname), canonical: false };
}

/** Whether a legacy path belongs to a project (and so moves under `/p/<project>/`). */
export function isProjectPath(path: string): boolean {
  const clean = path.replace(/\/+$/, '') || '/';
  return ['/', '/agents', '/tasks', '/improve', '/skills', '/members', '/findings'].includes(clean);
}

/** The project-scoped segment of a page: Overview is `/p/<id>/`, the others `/p/<id>/<path>`. */
function projectPath(project: string, page: PageDef): string {
  const id = pageId(page);
  const tail = id === 'overview' ? '' : id === 'project-settings' ? 'settings' : id === 'members' ? 'members' : page.path.replace(/^\/+/, '');
  return `/p/${encodeURIComponent(project)}/${tail}`;
}

export function isDemo(search: string): boolean {
  return new URLSearchParams(search).has('demo');
}

/** A panel link that keeps demo mode. With a project, project pages move under `/p/<project>/`. */
export function href(path: string, demo: boolean, project?: string | null): string {
  const base = project !== undefined && project !== null && isProjectPath(path) ? hrefForProject(project, path) : path;
  return demo ? `${base}?demo` : base;
}

function hrefForProject(project: string, path: string): string {
  const clean = path.replace(/\/+$/, '') || '/';
  if (clean === '/') return `/p/${encodeURIComponent(project)}/`;
  const def = ALL_PAGES.find((p) => p.scope === 'project' && p.path === clean && p.id !== 'project-settings');
  return def ? projectPath(project, def) : `/p/${encodeURIComponent(project)}${clean}`;
}

/** The canonical href of a page for a project (or the legacy path without one). */
export function projectPageHref(page: PageDef, project: string | null, demo: boolean): string {
  const base = project !== null && isProjectPage(page) ? projectPath(project, page) : page.path === '/members' || page.id === 'project-settings' ? '/' : page.path;
  return demo ? `${base}?demo` : base;
}

/** A panel link with query parameters, keeping demo mode: `/agents?demo&agent=builder-17`. */
export function pageUrl(
  path: string,
  demo: boolean,
  params: Readonly<Record<string, string | null>>,
  project?: string | null,
): string {
  const base = project !== undefined && project !== null && isProjectPath(path) ? hrefForProject(project, path) : path;
  const parts = demo ? ['demo'] : [];
  for (const [k, v] of Object.entries(params)) if (v !== null) parts.push(`${encodeURIComponent(k)}=${encodeURIComponent(v)}`);
  return parts.length > 0 ? `${base}?${parts.join('&')}` : base;
}

/** The login page, remembering where to come back to. */
export function loginUrl(loc: Pick<Location, 'pathname' | 'search'>): string {
  const back = `${loc.pathname}${loc.search}`;
  return back === '/' ? '/login' : `/login?next=${encodeURIComponent(back)}`;
}

const NEXT_PARAMS: ReadonlySet<string> = new Set([
  'demo',
  'project',
  'agent',
  'task',
  'worker',
  'profile',
  'playbook',
  'version',
  'skill',
  'part',
  'show',
  'cluster',
  'state',
  'group',
  'result',
  'q',
  'question',
  'sort',
]);

/**
 * Where to go after signing in: a panel page (with `?demo` and detail parameters kept), an invite
 * link, never anything else, so the login page cannot be used to send someone to another site.
 */
export function safeNext(raw: string | null): string {
  if (raw === null || !raw.startsWith('/') || raw.startsWith('//')) return '/';
  let url: URL;
  try {
    url = new URL(raw, 'http://panel.invalid');
  } catch {
    return '/';
  }
  if (url.origin !== 'http://panel.invalid') return '/';
  if (url.pathname === '/invite' || url.pathname.startsWith('/invite/')) {
    const token = url.pathname.startsWith('/invite/') ? url.pathname.slice('/invite/'.length) : '';
    if (token !== '' && !/^[A-Za-z0-9._~-]+$/.test(token)) return '/';
    return `${url.pathname}${url.search}${url.hash}`;
  }
  const route = parseRoute(url.pathname);
  if (!route.page) return '/';
  const params = new URLSearchParams(url.search);
  const kept: Record<string, string | null> = {};
  for (const k of NEXT_PARAMS) {
    if (!params.has(k)) continue;
    kept[k] = params.get(k);
  }
  const demo = isDemo(url.search);
  if (route.canonical) {
    if (route.project === null || !isProjectPage(route.page)) return '/';
    const base = projectPath(route.project, route.page);
    const parts: string[] = [];
    if (demo) parts.push('demo');
    for (const [k, v] of Object.entries(kept)) {
      if (k === 'demo' || v === null) continue;
      parts.push(`${encodeURIComponent(k)}=${encodeURIComponent(v)}`);
    }
    return parts.length > 0 ? `${base}?${parts.join('&')}` : base;
  }
  const base = route.page.path;
  const rest: Record<string, string | null> = {};
  for (const [k, v] of Object.entries(kept)) if (k !== 'demo') rest[k] = v;
  if (base === '/members') {
    // A legacy project page without a project id cannot be resolved here; let the shell pick it.
    return '/members';
  }
  return pageUrl(base, demo, rest);
}
