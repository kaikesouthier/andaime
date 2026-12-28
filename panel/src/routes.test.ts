import { describe, expect, it } from 'vitest';
import { ACCESS_PAGE, CONTROLLER_NAV, FINDINGS_PAGE, MEMBERS_PAGE, PAGES, PROJECT_NAV, PROJECT_SETTINGS_PAGE, findPage, href, isDemo, loginUrl, pageFor, pageUrl, parseRoute, projectPageHref, safeNext } from './routes.ts';

describe('routes', () => {
  it('has the pages of the mockup in its order, and the skills beside the playbooks', () => {
    expect(PAGES.map((p) => [p.path, p.label])).toEqual([
      ['/', 'Overview'],
      ['/agents', 'Agents'],
      ['/tasks', 'Tasks and merge gate'],
      ['/fleet', 'Fleet'],
      ['/network', 'Network'],
      ['/providers', 'Providers and limits'],
      ['/improve', 'Playbooks'],
      ['/skills', 'Skills'],
      ['/settings', 'Settings and security'],
    ]);
  });

  it('finds pages, ignoring a trailing slash', () => {
    expect(findPage('/fleet')?.label).toBe('Fleet');
    expect(findPage('/fleet/')?.label).toBe('Fleet');
    expect(findPage('/nope')).toBeNull();
    expect(pageFor('/nope').path).toBe('/');
  });

  it('keeps demo mode in links', () => {
    expect(isDemo('?demo')).toBe(true);
    expect(isDemo('?demo=1')).toBe(true);
    expect(isDemo('?x=1')).toBe(false);
    expect(href('/agents', true)).toBe('/agents?demo');
    expect(href('/agents', false)).toBe('/agents');
  });

  it('sends the owner back to the page they were on after signing in', () => {
    expect(loginUrl({ pathname: '/', search: '' })).toBe('/login');
    expect(loginUrl({ pathname: '/fleet', search: '?demo' })).toBe('/login?next=%2Ffleet%3Fdemo');
  });

  it('only follows `next` to the panel’s own pages', () => {
    expect(safeNext('/fleet')).toBe('/fleet');
    expect(safeNext('/fleet?demo')).toBe('/fleet?demo');
    expect(safeNext('/')).toBe('/');
    expect(safeNext(null)).toBe('/');
    expect(safeNext('//evil.example/x')).toBe('/');
    expect(safeNext('/\\evil.example')).toBe('/');
    expect(safeNext('https://evil.example/fleet')).toBe('/');
    expect(safeNext('javascript:alert(1)')).toBe('/');
    expect(safeNext('/api/logout')).toBe('/');
    expect(safeNext('/fleet?next=//evil')).toBe('/fleet');
  });
});

describe('pageUrl', () => {
  it('keeps ?demo first, encodes the values and leaves out the empty ones', () => {
    expect(pageUrl('/agents', true, { agent: 'builder-17' })).toBe('/agents?demo&agent=builder-17');
    expect(pageUrl('/tasks', false, { task: 'T 1/2' })).toBe('/tasks?task=T%201%2F2');
    expect(pageUrl('/tasks', false, { task: null })).toBe('/tasks');
    expect(pageUrl('/', true, {})).toBe('/?demo');
  });

  it('builds canonical project links only for project pages', () => {
    expect(pageUrl('/tasks', false, { task: 'T-1' }, 'hostforge')).toBe('/p/hostforge/tasks?task=T-1');
    expect(href('/agents', true, 'hostforge')).toBe('/p/hostforge/agents?demo');
    expect(href('/', false, 'hostforge')).toBe('/p/hostforge/');
    expect(href('/fleet', false, 'hostforge')).toBe('/fleet');
    expect(pageUrl('/findings', false, { state: 'found' }, 'hostforge')).toBe('/p/hostforge/findings?state=found');
    expect(href('/members', false, 'hostforge')).toBe('/p/hostforge/members');
    expect(projectPageHref(PROJECT_SETTINGS_PAGE, 'hostforge', false)).toBe('/p/hostforge/settings');
    expect(projectPageHref(MEMBERS_PAGE, 'hostforge', false)).toBe('/p/hostforge/members');
    expect(projectPageHref(ACCESS_PAGE, 'hostforge', false)).toBe('/access');
    expect(projectPageHref(PROJECT_NAV[0] ?? PROJECT_SETTINGS_PAGE, 'hostforge', false)).toBe('/p/hostforge/');
  });
});

describe('project routes and deep links', () => {
  it('parses canonical /p/<project>/<page> paths and legacy aliases', () => {
    expect(parseRoute('/p/hostforge/')).toMatchObject({ project: 'hostforge', canonical: true });
    expect(parseRoute('/p/hostforge').project).toBe('hostforge');
    expect(parseRoute('/p/hostforge/agents').page?.label).toBe('Agents');
    expect(parseRoute('/p/hostforge/agents/').page?.label).toBe('Agents');
    expect(parseRoute('/p/hostforge/tasks').page?.path).toBe('/tasks');
    expect(parseRoute('/p/hostforge/improve').page?.label).toBe('Playbooks');
    expect(parseRoute('/p/hostforge/skills').page?.label).toBe('Skills');
    expect(parseRoute('/p/hostforge/members').page).toBe(MEMBERS_PAGE);
    expect(parseRoute('/p/hostforge/settings').page).toBe(PROJECT_SETTINGS_PAGE);
    expect(parseRoute('/p/hostforge/nope').page).toBeNull();
    expect(parseRoute('/p/')).toMatchObject({ project: null, page: null, canonical: true });
    expect(parseRoute('/agents')).toMatchObject({ project: null, canonical: false });
    expect(parseRoute('/agents').page?.label).toBe('Agents');
    expect(parseRoute('/members').page).toBe(MEMBERS_PAGE);
    expect(parseRoute('/findings').page).toBe(FINDINGS_PAGE);
    expect(parseRoute('/p/hostforge/findings').page).toBe(FINDINGS_PAGE);
    expect(parseRoute('/access').page).toBe(ACCESS_PAGE);
    expect(parseRoute('/settings').page?.id).toBe('settings');
    expect(parseRoute('/nope').page).toBeNull();
    // Namespaced navigation groups keep the controller pages out of project scope.
    expect(PROJECT_NAV.map((p) => p.id)).toEqual(['overview', 'agents', 'tasks', 'improve', 'skills', 'members', 'project-settings']);
    expect(CONTROLLER_NAV.map((p) => p.id)).toEqual(['fleet', 'network', 'providers', 'settings', 'access']);
  });

  it('safeNext accepts canonical project paths with their query and invite links', () => {
    expect(safeNext('/p/hostforge/agents?agent=builder-17')).toBe('/p/hostforge/agents?agent=builder-17');
    expect(safeNext('/p/hostforge/tasks?task=T-188&next=//evil')).toBe('/p/hostforge/tasks?task=T-188');
    expect(safeNext('/p/hostforge/skills?skill=databases&part=locks')).toBe('/p/hostforge/skills?skill=databases&part=locks');
    expect(safeNext('/p/hostforge/findings?state=confirmed&q=mail')).toBe('/p/hostforge/findings?state=confirmed&q=mail');
    expect(safeNext('/p/hostforge/')).toBe('/p/hostforge/');
    expect(safeNext('/p/hostforge/settings')).toBe('/p/hostforge/settings');
    expect(safeNext('/p/hostforge/fleet')).toBe('/');
    expect(safeNext('/invite#token=abc_123')).toBe('/invite#token=abc_123');
    expect(safeNext('/invite/abc_123')).toBe('/invite/abc_123');
    expect(safeNext('/p//evil/agents')).toBe('/');
    expect(safeNext('//evil.example/p/x/agents')).toBe('/');
    expect(safeNext('/access')).toBe('/access');
  });
});
