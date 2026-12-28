// "What works", at a glance: how many of the project's outcomes work, a segment for each, and the
// one that is on now with its steps and who is on it. The whole list is under "Details"
// (outcomes.ts). A pop (`pulse`) bursts the mesh's ring from what just began to work.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { current, goalMarks, goalsLabel, looksText } from '../now-model.ts';
import type { GoalMark } from '../now-model.ts';
import { barLabel, doingText, markOf, stepMarks, taskOf } from '../outcome-model.ts';
import type { StepMark } from '../outcome-model.ts';
import type { OutcomePop } from '../pops.ts';
import type { Outcomes } from '../types.ts';
import { burst } from './outcomes.ts';

export interface ProgressView {
  readonly el: HTMLElement;
  /** Shows the outcomes; no card without any. */
  update(outcomes: Outcomes | undefined): void;
  pulse(pops: readonly { readonly outcome?: OutcomePop }[]): void;
}

function bar(cls: string): { readonly el: HTMLElement; readonly list: KeyedList<StepMark | GoalMark, HTMLSpanElement> } {
  const el = h('div', { class: `oc-bar ${cls}`, role: 'img' });
  const list = new KeyedList<StepMark | GoalMark, HTMLSpanElement>(el, {
    key: (_, i) => String(i),
    create: () => h('span'),
    update: (s, m) => {
      setAttr(s, 'class', `oc-seg sg-${m}`);
    },
  });
  return { el, list };
}

export function createProgress(opts: { readonly taskHref: (id: string) => string; readonly onAll: () => void }): ProgressView {
  const count = h('strong', { class: 'oc-n' });
  const looks = h('p', { class: 'note pg-looks' });
  const goals = bar('pg-all');
  const says = h('p', { class: 'pg-says' });
  const steps = bar('pg-steps');
  const at = h('span');
  const link = h('a');
  const now = h('div', { class: 'pg-now' }, says, steps.el, h('p', { class: 'note pg-at' }, at, link));
  const all = h('button', { class: 'btn self-start', type: 'button' });
  all.addEventListener('click', opts.onAll);
  const el = h('section', { class: 'panel', 'aria-labelledby': 'pg-h' }, h('div', { class: 'ph' }, h('h2', { id: 'pg-h' }, 'What works'), count), goals.el, looks, now, all);
  setHidden(el, true);
  let shown: Outcomes | undefined;
  return {
    el,
    update(o) {
      shown = o;
      const some = o !== undefined && o.list.length > 0;
      setHidden(el, !some);
      if (!some) return;
      setText(count, `${String(o.works)} of ${String(o.total)}`);
      const look = looksText(o);
      setText(looks, look);
      setHidden(looks, look === '');
      goals.list.update(goalMarks(o));
      setAttr(goals.el, 'aria-label', goalsLabel(o));
      const it = current(o);
      setHidden(now, it === null);
      if (it) {
        setText(says, it.says);
        steps.list.update(stepMarks(it));
        setAttr(steps.el, 'aria-label', barLabel(it));
        setHidden(steps.el, it.steps.length === 0);
        const trying = o.running?.id === it.id;
        const doing = trying ? '' : doingText(it);
        const far = markOf(it) === 'untested' && !trying ? 'Not tried yet' : barLabel(it);
        setText(at, `${far}${trying ? ' · being tried now' : doing === '' ? '' : ' · '}`);
        setText(link, doing);
        setHidden(link, doing === '');
        const task = taskOf(it);
        if (task) {
          setAttr(link, 'href', opts.taskHref(task.id));
          setAttr(link, 'title', `${task.id} ${task.title}`);
        }
      }
      setText(all, `See all ${String(o.total)}`);
    },
    pulse(pops) {
      for (const { outcome: p } of pops) {
        if (!p || !shown) continue;
        if (p.works) burst(goals.el.children[Math.max(0, shown.works - 1)]);
        else if (p.id === current(shown)?.id) for (const i of p.steps) burst(steps.el.children[i]);
      }
    },
  };
}
