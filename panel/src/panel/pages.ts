// The pages: which one an address opens, what the live socket is told of it, and how pages link.

import { createAccess } from '../access.ts';
import { createAgents } from '../agents.ts';
import { createAll } from '../all.ts';
import { createFindings } from '../findings.ts';
import { createFleet } from '../fleet.ts';
import { createImprove } from '../improve.ts';
import { createMembers } from '../members.ts';
import { createNetwork } from '../network.ts';
import { createOverview } from '../overview.ts';
import type { Page, PageContext } from '../page.ts';
import { createPlaceholder } from '../placeholder.ts';
import { createProjectSettings } from '../project-settings.ts';
import { createProviders } from '../providers.ts';
import { CONTROLLER_NAV, PROJECT_NAV, isProjectPath, pageId, pageUrl, projectPageHref } from '../routes.ts';
import type { PageDef } from '../routes.ts';
import { createSettings } from '../settings.ts';
import { createSkills } from '../skills.ts';
import { createTasks } from '../tasks.ts';

export const OVERVIEW_PAGE: PageDef = PROJECT_NAV[0] ?? { path: '/', label: 'Overview', icon: [], scope: 'project', id: 'overview' };

export function isProjectPage(def: PageDef): boolean {
  return def.scope === 'project';
}

/** What the live socket is told a page shows; pages without data of their own show the overview's. */
export function watchPageOf(def: PageDef): 'overview' | 'agents' | 'tasks' | 'fleet' | 'providers' | 'network' | 'improve' | 'settings' | 'all' {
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

export function createPage(def: PageDef, ctx: PageContext): Page {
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

/** A project-aware link to a page. */
export function projectHref(path: string, project: string | null, isDemoMode: boolean): string {
  if (project === null) return pageUrl(path, isDemoMode, {});
  const def = [...PROJECT_NAV, ...CONTROLLER_NAV].find((p) => p.path === path && p.scope === (path === '/members' ? 'project' : undefined));
  if (path === '/members') {
    const members = PROJECT_NAV.find((p) => pageId(p) === 'members');
    return members === undefined ? path : projectPageHref(members, project, isDemoMode);
  }
  if (def !== undefined) return projectPageHref(def, project, isDemoMode);
  return pageUrl(path, isDemoMode, {}, project);
}

/** The same with query parameters. */
export function projectUrl(path: string, isDemoMode: boolean, params: Readonly<Record<string, string | null>>, project: string | null): string {
  if (project !== null && isProjectPath(path)) {
    return pageUrl(path, isDemoMode, params, project);
  }
  return pageUrl(path, isDemoMode, params);
}
