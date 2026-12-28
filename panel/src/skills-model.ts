// What the Skills page says, computed from the controller's data: names as people write them, how
// agents get a skill, how work with it went, and which of them a search and a filter leave. Pure.

import { fmtCount, plural } from './format.ts';
import type { SkillInfo, SkillWent, SkillsPage } from './types.ts';

/** Below so many finished tasks a share says nothing yet, and none is shown. */
export const ENOUGH = 30;

export const SKILLS_LEAD =
  'Skills say how good work of one kind is done. Agents get the ones that fit their task, and open others when they need them.';

export const SENT_BACK_MEANS =
  'Sent back means that the merge gate asked for changes before the work landed. Harder work is sent back more often, whatever the skill.';

export type SkillFilter = 'all' | 'used' | 'unused';

export const FILTERS: readonly (readonly [SkillFilter, string])[] = [
  ['all', 'All'],
  ['used', 'In use'],
  ['unused', 'Never used'],
];

export const filterOf = (raw: string | null): SkillFilter => (raw === 'used' || raw === 'unused' ? raw : 'all');

/** A folder's name as a person writes it: "visual-design" is "Visual design". */
export function skillName(folder: string): string {
  const words = folder.replace(/[-_]+/g, ' ').trim();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** What a skill is for, in its first sentence. */
export function shortAbout(about: string): string {
  return /^.*?[.!?](?=\s)/.exec(about)?.[0] ?? about;
}

/** How agents get a skill: "Comes with page work". */
export function comesText(s: Pick<SkillInfo, 'comes'>): string {
  switch (s.comes) {
    case 'pages':
      return 'Comes with page work';
    case 'programs':
      return 'Comes with program work';
    case 'research':
      return 'Comes with research';
    case 'files':
      return 'Comes with matching files';
    case 'asked':
      return 'Opened when needed';
  }
}

/** How finished work with a skill went; `share` is null as long as there is too little of it. */
export interface Outcome {
  readonly share: number | null;
  /** "45% sent back at least once" */
  readonly text: string;
  /** "of 104 finished tasks", or how many there are so far. */
  readonly of: string;
}

export function outcome(w: SkillWent): Outcome {
  if (w.landed < ENOUGH) return { share: null, text: 'Too few to tell yet', of: w.landed === 0 ? '· none finished' : `· ${fmtCount(w.landed)} finished` };
  const share = Math.round((w.sent_back / w.landed) * 100);
  return { share, text: `${share}% sent back at least once`, of: `of ${plural(w.landed, 'finished task')}` };
}

/** "6 times opened by the agent itself", or null when it came with every task. */
export function openedText(w: SkillWent): string | null {
  if (w.opened === 0) return null;
  const often = w.opened === 1 ? 'once' : w.opened === w.tasks ? 'each time' : `${fmtCount(w.opened)} times`;
  return `${often} opened by the agent itself`;
}

const byUse = (a: SkillInfo, b: SkillInfo): number => b.went.tasks - a.went.tasks || a.name.localeCompare(b.name);

/** The skills that a filter and a search leave, those in use first by their use. */
export function shownSkills(page: SkillsPage, filter: SkillFilter, search: string): { readonly used: readonly SkillInfo[]; readonly unused: readonly SkillInfo[] } {
  const words = search.toLowerCase().split(/\s+/).filter((w) => w !== '');
  const fits = (s: SkillInfo): boolean => {
    const text = `${skillName(s.name)} ${s.name} ${s.about}`.toLowerCase();
    return words.every((w) => text.includes(w));
  };
  const left = page.skills.filter(fits).sort(byUse);
  return {
    used: filter === 'unused' ? [] : left.filter((s) => s.went.tasks > 0),
    unused: filter === 'used' ? [] : left.filter((s) => s.went.tasks === 0),
  };
}

export function filterCount(page: SkillsPage, filter: SkillFilter): number {
  const used = page.skills.filter((s) => s.went.tasks > 0).length;
  return filter === 'all' ? page.skills.length : filter === 'used' ? used : page.skills.length - used;
}

export interface Figure {
  readonly label: string;
  readonly value: string;
  readonly unit: string;
  readonly note: string;
}

/** The three figures at the top of the page. */
export function figures(page: SkillsPage): readonly Figure[] {
  const [most] = shownSkills(page, 'used', '').used;
  const opened = page.skills.reduce((n, s) => n + s.went.opened, 0);
  const own = page.skills.filter((s) => s.own).length;
  return [
    {
      label: 'In use',
      value: fmtCount(filterCount(page, 'used')),
      unit: `of ${fmtCount(page.skills.length)}`,
      note: own === 0 ? 'All come with Andaime' : `${fmtCount(own)} of this project’s own`,
    },
    { label: 'Used most', value: most ? skillName(most.name) : 'None yet', unit: '', note: most ? `${plural(most.went.tasks, 'task')} had it` : 'No task has had a skill' },
    { label: 'Opened by agents themselves', value: fmtCount(opened), unit: opened === 1 ? 'time' : 'times', note: 'Beyond those that came with the task' },
  ];
}
