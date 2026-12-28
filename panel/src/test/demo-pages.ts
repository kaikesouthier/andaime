// The sample run of the Network, Playbooks, Skills, Settings and All work pages
// (`demo/network.json`, `improve.json`, `skills.json`, `settings.json`, `all.json`), read through the
// schema as the panel reads the controller's answers, so a demo file that drifts from the contract
// fails here.

import allJson from '../../demo/all.json?raw';
import improveJson from '../../demo/improve.json?raw';
import networkJson from '../../demo/network.json?raw';
import settingsJson from '../../demo/settings.json?raw';
import skillsJson from '../../demo/skills.json?raw';
import { parseAllPage, parseImprovePage, parseNetworkPage, parsePlaybookText, parseSettingsPage, parseSkillDetail, parseSkillsPage } from '../schema.ts';
import type { AllPage, ImprovePage, NetworkPage, PlaybookText, SettingsPage, SkillDetail, SkillsPage } from '../types.ts';
import { DEMO } from './fixtures.ts';

interface PageFile {
  readonly page: unknown;
}

interface ImproveFile extends PageFile {
  readonly texts: Readonly<Record<string, unknown>>;
}

interface SkillsFile extends PageFile {
  readonly details: Readonly<Record<string, unknown>>;
}

export const networkFile = JSON.parse(networkJson) as PageFile;
export const improveFile = JSON.parse(improveJson) as ImproveFile;
export const settingsFile = JSON.parse(settingsJson) as PageFile;
export const skillsFile = JSON.parse(skillsJson) as SkillsFile;

export const allFile = JSON.parse(allJson) as PageFile;

/** "All work": five projects, one of them paused, one that waits for the owner, one with nobody at work. */
export const ALL: AllPage = parseAllPage(allFile.page);
export const NETWORK: NetworkPage = parseNetworkPage(networkFile.page);
export const IMPROVE: ImprovePage = parseImprovePage(improveFile.page);
export const SETTINGS: SettingsPage = parseSettingsPage(settingsFile.page);
export const SKILLS: SkillsPage = parseSkillsPage(skillsFile.page);

/** A skill of the sample run; throws for one it does not have. */
export function skillDetail(name: string): SkillDetail {
  const d = skillsFile.details[name];
  if (d === undefined) throw new Error(`no demo skill ${name}`);
  return parseSkillDetail(d);
}

/** A playbook text of the sample run; throws for one it does not have, as the controller 404s. */
export function playbookText(name: string, hash: string): PlaybookText {
  const t = improveFile.texts[`${name}/${hash}`];
  if (t === undefined) throw new Error(`no demo text ${name}/${hash}`);
  return parsePlaybookText(t);
}

const json = (status: number, body: unknown): Response => new Response(JSON.stringify(body), { status });

/**
 * The controller of the sample run, for a panel started in a test: these pages' endpoints, the
 * playbook texts, sign-out, and the Overview's sample run for anything else.
 */
export function pagesApi(url: string): Response {
  const path = url.replace(/\?.*$/, '');
  if (path === '/api/all') return json(200, ALL);
  if (path === '/api/network') return json(200, NETWORK);
  if (path === '/api/improve') return json(200, IMPROVE);
  if (path === '/api/settings') return json(200, SETTINGS);
  if (path === '/api/skills') return json(200, SKILLS);
  const skill = /^\/api\/skills\/([^/]+)$/.exec(path)?.[1];
  if (skill !== undefined) return skill in skillsFile.details ? json(200, skillDetail(skill)) : json(404, { error: 'no such skill' });
  if (path === '/api/logout') return json(200, { ok: true });
  const text = /^\/api\/playbooks\/([^/]+)\/([^/]+)$/.exec(path);
  if (text) return json(200, playbookText(decodeURIComponent(text[1] ?? ''), decodeURIComponent(text[2] ?? '')));
  return json(200, DEMO);
}
