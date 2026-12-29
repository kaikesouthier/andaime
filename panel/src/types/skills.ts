// The Skills page: the list, and one skill in detail.

import type { TaskState } from './tasks.ts';

// The Skills page (`GET /api/skills` and `/api/skills/{name}`): counted at most every half minute,
// over the projects its viewer may see. It is asked for and never pushed.

/** How work with a skill, or with one version of it, went. */
export interface SkillWent {
  /** Tasks that had it. */
  readonly tasks: number;
  /** Of `tasks`, those whose agent opened it itself. */
  readonly opened: number;
  /** Of `tasks`, those that landed. */
  readonly landed: number;
  /** Of `landed`, those that the merge gate sent back at least once before. */
  readonly sent_back: number;
  readonly last_at: number | null;
}

/** Which tasks a skill comes with; `asked`: with none, agents open it. */
export type SkillComes = 'pages' | 'programs' | 'research' | 'files' | 'asked';

export interface SkillInfo {
  /** Its folder: "visual-design". */
  readonly name: string;
  readonly about: string;
  /** The project's own, from its repository; else one that comes with Andaime. */
  readonly own: boolean;
  readonly comes: SkillComes;
  /** With `files`: the patterns that the files of a task must fit. */
  readonly patterns: readonly string[];
  readonly version: string;
  /** The names of its parts, `references/<part>.md`. */
  readonly parts: readonly string[];
  readonly went: SkillWent;
}

export interface SkillsPage {
  /** When its numbers were counted. */
  readonly at: number;
  /** Of how many projects. */
  readonly projects: number;
  readonly skills: readonly SkillInfo[];
}

export interface SkillVersion {
  readonly version: string;
  readonly went: SkillWent;
}

/** A task that had the skill. */
export interface SkillWork {
  readonly project: string;
  readonly id: string;
  readonly title: string;
  readonly state: TaskState;
  readonly at: number;
  readonly opened: boolean;
  readonly sent_back: boolean;
}

export interface SkillDetail {
  readonly skill: SkillInfo;
  readonly text: string;
  readonly parts: readonly { readonly name: string; readonly text: string }[];
  /** The one agents get now first, then those with the latest work. */
  readonly versions: readonly SkillVersion[];
  readonly recent: readonly SkillWork[];
}
