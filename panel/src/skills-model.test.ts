import { describe, expect, it } from 'vitest';
import { ENOUGH, comesText, figures, filterCount, filterOf, openedText, outcome, shortAbout, shownSkills, skillName } from './skills-model.ts';
import { SKILLS } from './test/demo-pages.ts';
import type { SkillInfo, SkillWent, SkillsPage } from './types.ts';

const went = (over: Partial<SkillWent> = {}): SkillWent => ({ tasks: 40, opened: 0, landed: ENOUGH, sent_back: 6, last_at: 1, ...over });
const skill = (name: string, over: Partial<SkillInfo> = {}): SkillInfo => ({
  name,
  about: 'What it is for.',
  own: false,
  comes: 'asked',
  patterns: [],
  version: '0a1b2c3d',
  parts: [],
  went: went(),
  ...over,
});
const page = (...skills: SkillInfo[]): SkillsPage => ({ at: 1, projects: 1, skills });

describe('the words of the Skills page', () => {
  it('writes a folder’s name as a person does', () => {
    expect(['visual-design', 'tests', 'existing-code'].map(skillName)).toEqual(['Visual design', 'Tests', 'Existing code']);
  });

  it('takes the first sentence of what a skill is for', () => {
    expect(shortAbout('Tables and queries. For any change.')).toBe('Tables and queries.');
    expect(shortAbout('Node.js 24 and later')).toBe('Node.js 24 and later');
    expect(shortAbout('One sentence.')).toBe('One sentence.');
  });

  it('says how agents get each', () => {
    expect((['pages', 'programs', 'research', 'files', 'asked'] as const).map((comes) => comesText({ comes }))).toEqual([
      'Comes with page work',
      'Comes with program work',
      'Comes with research',
      'Comes with matching files',
      'Opened when needed',
    ]);
  });

  it('gives a share only when enough tasks are finished', () => {
    expect(outcome(went())).toEqual({ share: 20, text: '20% sent back at least once', of: 'of 30 finished tasks' });
    expect(outcome(went({ landed: ENOUGH - 1, sent_back: 29 }))).toEqual({ share: null, text: 'Too few to tell yet', of: '· 29 finished' });
    expect(outcome(went({ landed: 0, sent_back: 0 })).of).toBe('· none finished');
    expect(outcome(went({ sent_back: 0 })).share).toBe(0);
  });

  it('says who opened it', () => {
    expect(openedText(went())).toBeNull();
    expect(openedText(went({ opened: 1 }))).toBe('once opened by the agent itself');
    expect(openedText(went({ opened: 40 }))).toBe('each time opened by the agent itself');
  });
});

describe('the skills shown', () => {
  const some = page(
    skill('visual-design', { went: went({ tasks: 0, landed: 0, sent_back: 0, last_at: null }) }),
    skill('tests', { went: went({ tasks: 5 }) }),
    skill('backend', { went: went({ tasks: 9, opened: 2 }), about: 'Services and jobs. For behaviour.' }),
    skill('audits', { went: went({ tasks: 5, opened: 5 }), own: true }),
  );
  const names = (l: readonly SkillInfo[]): string[] => l.map((s) => s.name);

  it('are sorted by their use, those nobody used apart', () => {
    const all = shownSkills(some, 'all', '');
    expect([names(all.used), names(all.unused)]).toEqual([['backend', 'audits', 'tests'], ['visual-design']]);
    expect(shownSkills(some, 'unused', '').used).toEqual([]);
    expect(shownSkills(some, 'used', '').unused).toEqual([]);
    expect((['all', 'used', 'unused'] as const).map((f) => filterCount(some, f))).toEqual([4, 3, 1]);
    expect(['used', 'unused', 'x', null].map(filterOf)).toEqual(['used', 'unused', 'all', 'all']);
  });

  it('are found by the words of their name and what they are for', () => {
    expect(names(shownSkills(some, 'all', 'Visual DESIGN').unused)).toEqual(['visual-design']);
    expect(names(shownSkills(some, 'all', ' behaviour  jobs ').used)).toEqual(['backend']);
    expect(shownSkills(some, 'all', 'cooking')).toEqual({ used: [], unused: [] });
  });

  it('are summed up in three figures', () => {
    expect(figures(some).map((f) => `${f.value} ${f.unit} ${f.note}`)).toEqual(['3 of 4 1 of this project’s own', 'Backend  9 tasks had it', '7 times Beyond those that came with the task']);
    expect(figures(page()).map((f) => f.value)).toEqual(['0', 'None yet', '0']);
    expect(figures(SKILLS)[0]?.unit).toBe(`of ${SKILLS.skills.length}`);
  });
});
