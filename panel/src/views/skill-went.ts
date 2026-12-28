// How finished work with a skill, or with one version of it, went: a small bar and its words. The
// bar has no good or bad colour, as the share says more about the tasks than about the skill.

import { h, setHidden, setText, setWidthPct } from '../dom.ts';
import { outcome } from '../skills-model.ts';
import type { SkillWent } from '../types.ts';

export interface WentView {
  readonly el: HTMLElement;
  update(w: SkillWent): void;
}

export function createWent(): WentView {
  const fill = h('span');
  const bar = h('div', { class: 'bar track', 'aria-hidden': 'true' }, fill);
  const text = h('strong');
  const of = h('span');
  const el = h('div', { class: 'sk-went' }, bar, h('p', null, text, ' ', of));
  return {
    el,
    update(w) {
      const o = outcome(w);
      setHidden(bar, o.share === null);
      setWidthPct(fill, o.share ?? 0);
      setText(text, o.text);
      setText(of, o.of);
      el.classList.toggle('is-few', o.share === null);
    },
  };
}
