// The Skills page: how good work of each kind is done, which agents use it, and how that work went
// (`GET /api/skills`). With `?skill=databases` in the address it shows that skill opened
// (`GET /api/skills/databases`). The controller counts at most every half minute and pushes
// nothing here, so the page asks again now and then while somebody looks at it.

import { h, setAttr } from './dom.ts';
import type { Page, PageContext } from './page.ts';
import { skillName } from './skills-model.ts';
import type { AppState } from './store.ts';
import type { SkillDetail, SkillsPage } from './types.ts';
import { createErrorBanner } from './views/banners.ts';
import { createSkillDetail } from './views/skill-detail.ts';
import { createSkillList } from './views/skill-list.ts';

/** How often the page asks again. */
export const AGAIN_MS = 60_000;

export function createSkills(ctx: PageContext): Page {
  const wanted = ctx.params.get('skill');
  const name = wanted === null || wanted.trim() === '' ? null : wanted;
  const load = (): void => {
    ctx.loadSkills(name);
  };

  /** Shows what of the state is this page's; whether there is any yet. */
  let show: (s: AppState) => boolean;
  let heading: HTMLElement;
  let parts: readonly HTMLElement[];
  if (name === null) {
    const view = createSkillList(ctx);
    ({ heading, parts } = view);
    let page: SkillsPage | null = null;
    show = (s) => {
      if (s.skills !== page) view.update((page = s.skills));
      return page !== null;
    };
  } else {
    const view = createSkillDetail(ctx, name);
    ({ heading, parts } = view);
    let detail: SkillDetail | null | undefined;
    show = (s) => {
      // Another skill's answer may still come in; this one stays.
      if (s.skill?.name === name && s.skill.detail !== detail) view.update((detail = s.skill.detail));
      return detail !== undefined;
    };
  }

  const banner = createErrorBanner(name === null ? 'Could not load the skills.' : `Could not load ${skillName(name)}.`, load);
  let error: string | null = null;
  const el = h('div', { class: 'page page-skills', 'aria-busy': 'true' }, parts);
  parts.find((p) => p.contains(heading))?.after(banner.el);

  load();
  const timer = setInterval(() => {
    if (!document.hidden) load();
  }, AGAIN_MS);

  return {
    el,
    heading,
    update(state) {
      if (state.skillsError !== error) {
        error = state.skillsError;
        banner.update(error);
      }
      setAttr(el, 'aria-busy', show(state) ? null : 'true');
    },
    destroy() {
      clearInterval(timer);
    },
  };
}
