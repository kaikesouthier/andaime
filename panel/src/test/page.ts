// What the page tests share: a page context with spies, the app state with the demo's data, and
// text helpers.

import { vi } from 'vitest';
import type { PageContext } from '../page.ts';
import { permissionContext } from '../permissions-model.ts';
import { PAGES, pageUrl } from '../routes.ts';
import { INITIAL_STATE } from '../store.ts';
import type { AppState } from '../store.ts';
import { fakeApi } from './api.ts';
import type { FakeApi } from './api.ts';
import { NOW } from './fixtures.ts';
import type { WindowKind } from '../windows.ts';

export interface TestContext extends PageContext {
  readonly api: FakeApi;
  readonly toast: ReturnType<typeof vi.fn<(text: string) => void>>;
  readonly setParam: ReturnType<typeof vi.fn<(name: string, value: string | null) => void>>;
  readonly watch: ReturnType<typeof vi.fn<(detail: string | null) => void>>;
  readonly loadSkills: ReturnType<typeof vi.fn<(name: string | null) => void>>;
  readonly retry: ReturnType<typeof vi.fn<() => void>>;
  readonly signOut: ReturnType<typeof vi.fn<() => void>>;
  readonly openWindow: ReturnType<typeof vi.fn<(kind: WindowKind, id: string) => void>>;
}

export function testContext(
  path: string,
  over: { demo?: boolean; api?: Partial<FakeApi>; search?: string; project?: string | null; projectName?: string | null } = {},
): TestContext {
  const def = PAGES.find((p) => p.path === path) ?? { path, label: path, icon: [] };
  const demo = over.demo ?? false;
  const project = over.project ?? null;
  return {
    def,
    demo,
    api: fakeApi(over.api),
    toast: vi.fn<(text: string) => void>(),
    retry: vi.fn<() => void>(),
    now: () => NOW,
    params: new URLSearchParams(over.search ?? ''),
    setParam: vi.fn<(name: string, value: string | null) => void>(),
    watch: vi.fn<(detail: string | null) => void>(),
    signOut: vi.fn<() => void>(),
    openWindow: vi.fn<(kind: WindowKind, id: string) => void>(),
    project,
    projectName: over.projectName ?? project,
    archived: false,
    perms: permissionContext({ demo, me: null, project }),
    can: () => true,
    deny: () => '',
    href: (path, params) => (params === undefined ? pageUrl(path, demo, {}, project) : pageUrl(path, demo, params, project)),
    loadSkills: vi.fn<(name: string | null) => void>(),
    loadMembers: vi.fn<() => void>(),
    loadProjectInvites: vi.fn<() => void>(),
    loadUsers: vi.fn<() => void>(),
    loadUserInvites: vi.fn<() => void>(),
    loadAccess: vi.fn<() => void>(),
    loadProjectAudit: vi.fn<() => void>(),
    loadAudit: vi.fn<() => void>(),
    loadProjects: vi.fn<() => void>(),
    deleteProject: vi.fn<() => void>(),
    refreshMe: vi.fn<() => void>(),
    openProjectDialog: vi.fn<(kind: 'new' | 'import') => void>(),
    changePassword: vi.fn<() => void>(),
  };
}

export const appState = (patch: Partial<AppState> = {}): AppState => ({ ...INITIAL_STATE, connection: 'open', ...patch });

/** The text of an element, leaving out hidden parts, with elements apart and white space collapsed. */
export function visibleText(el: Element | null | undefined): string {
  const walk = (n: Node): string =>
    n instanceof Element ? (n.hasAttribute('hidden') ? '' : ` ${Array.from(n.childNodes, walk).join('')} `) : (n.textContent ?? '');
  return el ? walk(el).replace(/\s+/g, ' ').trim() : '';
}

/** Whether an element or one of its ancestors is hidden. */
export function isHidden(el: Element | null): boolean {
  return el?.closest('[hidden]') !== null;
}

export function $(root: ParentNode, sel: string): HTMLElement {
  const el = root.querySelector<HTMLElement>(sel);
  if (!el) throw new Error(`no ${sel}`);
  return el;
}

export const $$ = (root: ParentNode, sel: string): HTMLElement[] => Array.from(root.querySelectorAll<HTMLElement>(sel));

/** Lets pending promise callbacks run. */
export const flush = (): Promise<void> => new Promise((r) => setTimeout(r, 0));

/** `v`, or an error when it is missing. */
export function must<T>(v: T | null | undefined, what = 'a value'): T {
  if (v === null || v === undefined) throw new Error(`missing ${what}`);
  return v;
}
