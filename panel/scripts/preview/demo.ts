// The demo data of `panel/demo/`, which every answer of the preview is made of.
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { AllPage } from '../../src/types.ts';
import { PANEL_DIR } from '../panel-build.ts';

interface DemoFile {
  readonly page: unknown;
  readonly details: Readonly<Record<string, unknown>>;
}

const read = async (name: string): Promise<DemoFile> =>
  JSON.parse(await readFile(join(PANEL_DIR, 'demo', name), 'utf8')) as DemoFile;
export const AGENTS = await read('agents.json');
export const TASKS = await read('tasks.json');
// The Network, Playbooks and Settings pages: a page each, and the playbook texts.
export const PAGE_FILES: Readonly<Record<string, { readonly page: unknown; readonly texts?: Readonly<Record<string, unknown>> }>> = {
  network: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'network.json'), 'utf8')) as { page: unknown },
  improve: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'improve.json'), 'utf8')) as { page: unknown; texts: Record<string, unknown> },
  settings: JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'settings.json'), 'utf8')) as { page: unknown },
};
/** The Skills page, and every skill opened. */
export const SKILLS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'skills.json'), 'utf8')) as { page: unknown; details: Record<string, unknown> };
/** The Fleet and Providers pages' data, as the controller's `fleet` and `providers` pushes carry it. */
export const FLEET = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'fleet.json'), 'utf8')) as { workers: unknown; tokens: unknown; updates: unknown };
export const PROVIDERS: unknown = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'providers.json'), 'utf8'));
/** "All work": five projects. */
export const ALL = (JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'all.json'), 'utf8')) as { page: AllPage }).page;
/** What the project shows of its own work. */
export const PROGRESS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'progress.json'), 'utf8')) as { page: unknown };
export const FINDINGS = await readFile(join(PANEL_DIR, 'demo', 'findings.jsonl'), 'utf8');
/** The floating windows' answers: one transcript for any agent, and the workers' agents. */
export const WINDOWS = JSON.parse(await readFile(join(PANEL_DIR, 'demo', 'windows.json'), 'utf8')) as {
  transcript: { entries: { seq: number }[] };
  workers: Record<string, unknown>;
};
