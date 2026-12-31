// "All work": every project at once. The key numbers, then the full mesh as the stage; under it a row for each project,
// and what needs the owner in any of them, answered here. The controller sends the projects this
// user may see, over the live socket (`all`, then `all_changes`; `all-model.ts` puts them together).

import { RowOrder, headline, needsLine, needsOf } from './all-model.ts';
import { UnauthorizedError } from './api.ts';
import { KeyedList, h, setAttr, setHidden, setText } from './dom.ts';
import { DEMO_NOW } from './format.ts';
import type { Page, PageContext } from './page.ts';
import { can, denyReason, permissionContext } from './permissions-model.ts';
import type { PermissionContext } from './permissions-model.ts';
import type { AppState } from './store.ts';
import type { AllProject } from './types.ts';
import { createAllMesh } from './views/all-mesh.ts';
import { createAllNumbers } from './views/all-numbers.ts';
import { createErrorBanner } from './views/banners.ts';
import { createDeskCards } from './views/desk-cards.ts';
import type { DeskCards } from './views/desk-cards.ts';
import { createWorkRows } from './views/work-rows.ts';

/** How often what says "12 min ago" is written anew. */
const TICK_MS = 20_000;

export function createAll(ctx: PageContext): Page {
  let state: AppState | null = null;
  const order = new RowOrder();
  const now = (): number => (ctx.demo ? DEMO_NOW : ctx.now());
  const hrefOf = (project: string): string => ctx.href(`/p/${encodeURIComponent(project)}/`, {});

  // ---- The top ----
  const heading = h('h1', { tabindex: -1 }, 'All work');
  const sample = h('span', { class: 'sample', title: 'Made-up projects, not this controller’s data', hidden: !ctx.demo }, 'Sample data');
  const lead = h('p', { class: 'ov-now' });
  const needs = h('button', { class: 'ov-pill', type: 'button', hidden: true });
  const header = h('header', { class: 'hdr' }, h('div', { class: 'hdr-l' }, h('div', { class: 'hdr-t' }, heading, sample), lead), h('div', { class: 'hdr-r' }, needs));
  const error = createErrorBanner('Could not load the projects.', ctx.retry);
  const numbers = createAllNumbers();

  // ---- The stage and the rows ----
  const mesh = createAllMesh({
    demo: ctx.demo,
    onProject: (project) => {
      rows.open(project);
    },
    onAgent: (project, id) => {
      ctx.openWindow('agent', id, ctx.demo ? undefined : project);
    },
    onWorker: (id) => {
      if (ctx.can('controller.view')) ctx.openWindow('worker', id);
    },
  });
  const rows = createWorkRows({ hrefOf, onPoint: (project) => {
      mesh.focus(project);
    },
  });
  const waiting = h('div', { class: 'wr-wait', 'aria-hidden': 'true' }, h('span'), h('span'), h('span'));

  // ---- What needs the owner, in any project ----
  const send = (what: string, call: () => Promise<void>): Promise<boolean> => {
    if (ctx.demo) {
      ctx.toast(`Sample data: ${what}`);
      return Promise.resolve(false);
    }
    return call().then(
      () => true,
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return false;
        throw e;
      },
    );
  };
  const permsOn = (project: string): PermissionContext => permissionContext({ demo: ctx.demo, me: state?.me ?? null, project, projects: state?.projects ?? null });
  const cards = new WeakMap<HTMLElement, DeskCards>();
  const desk = new KeyedList<AllProject, HTMLElement>(h('div', { class: 'all-desk' }), {
    key: (p) => p.id,
    create: ({ id }) => {
      const own = createDeskCards({
        demo: ctx.demo,
        prefix: `${id}-`,
        answersLast: true,
        url: (file) => `/api/pictures/${encodeURIComponent(file)}?project=${encodeURIComponent(id)}`,
        decide: (card, option, text) => send(`"${option.label}" would answer "${card.title}".`, () => ctx.api.decide(card.id, option.key, text, id)),
        reply: (ask, text) =>
          send('your answer would go to the machine.', () => ctx.api.answerOutcome(ask.id, text, id)).then((sent) => {
            if (sent) ctx.toast('Got it. The machine works with your answer when it gets there.');
            return sent;
          }),
        gate: { allowed: () => can('desk.answer', permsOn(id)), reason: () => denyReason('desk.answer', permsOn(id)), deny: ctx.toast, describedBy: 'all-you' },
      });
      const box = h('div', { class: 'all-of' }, own.decisions, own.asks);
      cards.set(box, own);
      return box;
    },
    update: (box, p) => {
      cards.get(box)?.update(p.desk.cards, p.desk.asks, new Date(now()), { name: p.head.name, href: hrefOf(p.id) });
    },
  });
  const calm = h('p', { class: 'empty' }, 'Nothing needs you right now.');
  const youHead = h('h2', { id: 'all-you', tabindex: -1 }, 'Needs you');
  const you = h('section', { class: 'panel', 'aria-labelledby': 'all-you' }, youHead, desk.parent, calm);
  needs.addEventListener('click', () => {
    if (typeof you.scrollIntoView === 'function') you.scrollIntoView({ block: 'start', behavior: 'smooth' });
    (you.querySelector<HTMLElement>('button') ?? youHead).focus({ preventScroll: true });
  });

  const el = h('div', { class: 'page' }, header, error.el, numbers.el, mesh.el, h('section', { class: 'panel all-rows', 'aria-label': 'Projects' }, rows.el, waiting), you);

  function render(): void {
    // What nobody sees is drawn once they do.
    if (!state || document.hidden) return;
    const { all } = state;
    const loading = all === null;
    setAttr(el, 'aria-busy', loading && state.allError === null ? 'true' : null);
    error.update(state.allError);
    setText(lead, all ? headline(all) : state.allError === null ? 'Looking at your projects' : '');
    setHidden(waiting, !loading || state.allError !== null);
    setHidden(you, loading);
    mesh.el.classList.toggle('no-wk', !ctx.can('controller.view'));
    // The cards keep their place as a skeleton while loading; an error with nothing to show hides them.
    setHidden(numbers.el, loading && state.allError !== null);
    numbers.update(all);
    mesh.update(all);
    if (!all) return;
    const need = needsLine(all);
    setText(needs, need);
    setHidden(needs, need === '');
    const sorted = order.sort(all.projects, ctx.now(), rows.held());
    rows.update(sorted, now());
    const asking = sorted.filter((p) => needsOf(p) > 0);
    desk.update(asking);
    setHidden(desk.parent as HTMLElement, asking.length === 0);
    setHidden(calm, asking.length > 0);
  }

  const timer = setInterval(render, TICK_MS);
  document.addEventListener('visibilitychange', render);
  return {
    el,
    heading,
    update(next) {
      state = next;
      render();
    },
    destroy() {
      clearInterval(timer);
      document.removeEventListener('visibilitychange', render);
      mesh.destroy();
    },
  };
}
