// What the tests of the Overview share: the page with its context, the state it shows, and the text
// that can be seen.

import { vi } from 'vitest';
import type { Mock } from 'vitest';
import type { Api } from '../api.ts';
import { createOverview } from '../overview.ts';
import type { PageContext } from '../page.ts';
import { PAGES } from '../routes.ts';
import { INITIAL_STATE } from '../store.ts';
import type { AppState } from '../store.ts';
import type { Overview } from '../types.ts';
import { fakeApi } from './api.ts';
import { NOW } from './fixtures.ts';

/** Pages made by a test, destroyed after it: the sample run's mesh runs a timer. */
const pages: { destroy(): void }[] = [];

/** Destroys the pages of a test, after it. */
export function endPages(): void {
  for (const p of pages.splice(0)) p.destroy();
  localStorage.clear();
}

/** The Overview of a test, and what the test does with it. */
export interface OverviewSetup {
  readonly page: ReturnType<typeof createOverview>;
  readonly ctx: PageContext;
  readonly pause: Mock<Api['pause']>;
  readonly $: (sel: string) => Element;
  readonly $$: (sel: string) => Element[];
}

export function setup(over: Partial<PageContext> = {}): OverviewSetup {
  const pause = vi.fn<Api['pause']>(() => Promise.resolve());
  const api = fakeApi({ pause });
  const ctx: PageContext = {
    def: PAGES[0] ?? { path: '/', label: 'Overview', icon: [] },
    demo: false,
    api,
    toast: vi.fn(),
    retry: vi.fn(),
    now: () => NOW,
    params: new URLSearchParams(),
    setParam: vi.fn(),
    watch: vi.fn(),
    signOut: vi.fn(),
    openWindow: vi.fn(),
    project: null,
    projectName: null,
    archived: false,
    perms: { demo: false, me: null, project: null, projectName: null, archived: false },
    can: () => true,
    deny: () => '',
    href: (path: string) => path,
    loadSkills: vi.fn(),
    loadMembers: vi.fn(),
    loadProjectInvites: vi.fn(),
    loadUsers: vi.fn(),
    loadUserInvites: vi.fn(),
    loadAccess: vi.fn(),
    loadProjectAudit: vi.fn(),
    loadAudit: vi.fn(),
    loadProjects: vi.fn(),
    deleteProject: vi.fn(),
    refreshMe: vi.fn(),
    openProjectDialog: vi.fn(),
    changePassword: vi.fn(),
    ...over,
  };
  const page = createOverview(ctx);
  pages.push(page);
  document.body.replaceChildren(page.el);
  const $ = (sel: string): Element => {
    const el = page.el.querySelector(sel);
    if (!el) throw new Error(`no ${sel}`);
    return el;
  };
  const $$ = (sel: string): Element[] => Array.from(page.el.querySelectorAll(sel));
  return { page, ctx, pause, $, $$ };
}

export const state = (overview: Overview | null, extra: Partial<AppState> = {}): AppState => ({
  ...INITIAL_STATE,
  overview,
  receivedAt: NOW,
  connection: 'open',
  ...extra,
});

/** The text of an element, leaving out hidden parts, with white space collapsed. */
export function text(el: Element | undefined): string {
  const walk = (n: Node): string =>
    n instanceof Element ? (n.hasAttribute('hidden') ? '' : Array.from(n.childNodes, walk).join('')) : (n.textContent ?? '');
  return el ? walk(el).replace(/\s+/g, ' ').trim() : '';
}
