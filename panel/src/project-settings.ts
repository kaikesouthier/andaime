// Project settings (`/p/<project>/settings`): the run's goal, done-test and merge-gate checks as they are,
// lifecycle actions (start, new run, archive/unarchive) and the project's activity feed. The
// controller-wide Settings page stays at `/settings`.

import { openDialog } from './dialog.ts';
import { h, setAttr, setHidden, setText } from './dom.ts';
import type { Page, PageContext } from './page.ts';
import { openBriefDialog, openTeamDialog } from './project-dialogs.ts';
import { hasGoal } from './settings-model.ts';
import type { AppState } from './store.ts';
import { createActivityList } from './views/activity-list.ts';
import { createErrorBanner } from './views/banners.ts';
import { createLeadHeader } from './views/page-header.ts';

export function createProjectSettings(ctx: PageContext): Page {
  const header = createLeadHeader('Project settings', ctx.demo);
  const errorBanner = createErrorBanner('Could not load the project settings.', ctx.retry);
  const noAccess = h(
    'section',
    { class: 'panel no-access' },
    h('h2', null, 'You don’t have access to this page'),
    h('p', { class: 'note' }, 'Project settings are for the project’s Operators and Owners.'),
    h('a', { class: 'btn self-start', href: ctx.href('/') }, 'Back to Overview'),
  );

  // Run section.
  const goalDd = h('dd', { class: 'goal' }, h('span', { class: 'skel' }, 'What the run builds, loading.'));
  const doneDd = h('dd', { class: 'mono' }, h('span', { class: 'skel' }, 'done-test'));
  const checksList = h('ul', { class: 'ps-checks' });
  const facts = h('div', { class: 'run-facts' }, h('dl', { class: 'kv' }, h('dt', null, 'Goal'), goalDd, h('dt', null, 'Done-test'), doneDd), h('h3', null, 'Merge gate checks'), checksList);
  const briefBtn = h('button', { class: 'btn', type: 'button' }, 'Edit brief');
  const teamBtn = h('button', { class: 'btn', type: 'button' }, 'Team and internet');
  const later = h('p', { class: 'empty', hidden: true }, 'This project has no brief yet. Write one, then start it.');
  const runSec = h('section', { class: 'panel set-run proj-run', 'aria-labelledby': 'prun-h' }, h('div', { class: 'ph wrap' }, h('h2', { id: 'prun-h' }, 'Run'), h('div', { class: 'life-acts' }, teamBtn, briefBtn)), facts, later);

  // Lifecycle section.
  const startBtn = h('button', { class: 'btn btn-ink', type: 'button' }, 'Start project');
  const runNewBtn = h('button', { class: 'btn', type: 'button' }, 'New run');
  const archiveBtn = h('button', { class: 'btn btn-bad', type: 'button' }, 'Archive project');
  const unarchiveBtn = h('button', { class: 'btn', type: 'button' }, 'Unarchive project');
  const deleteBtn = h('button', { class: 'btn btn-bad', type: 'button' }, 'Delete project');
  const lifecycleNote = h('p', { class: 'note' });
  const lifecycleSec = h(
    'section',
    { class: 'panel proj-life', 'aria-labelledby': 'plife-h' },
    h('h2', { id: 'plife-h' }, 'Lifecycle'),
    h('div', { class: 'life-acts' }, startBtn, runNewBtn, archiveBtn, unarchiveBtn, deleteBtn),
    lifecycleNote,
  );

  // Activity section.
  const activity = createActivityList('Project activity', 'No activity yet.');
  const activitySec = h(
    'section',
    { class: 'panel proj-activity', id: 'activity', 'aria-labelledby': 'pact-h' },
    h('h2', { id: 'pact-h' }, 'Activity'),
    activity.el,
  );

  const el = h('div', { class: 'page page-project-settings' }, header.el, errorBanner.el, runSec, lifecycleSec, activitySec, noAccess);

  let lastState: AppState | null = null;
  let loadedAudit = false;

  const lifecycle = (fn: () => Promise<unknown>, done: string, failed: string): void => {
    if (ctx.demo) {
      ctx.toast('Sample data: actions are off in the demo.');
      return;
    }
    void fn().then(
      () => {
        ctx.toast(done);
        ctx.loadProjects();
      },
      (e: unknown) => {
        ctx.toast(`${failed}: ${e instanceof Error ? e.message : String(e)}`);
      },
    );
  };

  /** Opens a form with what is there: one that opens empty would invite to replace it. */
  const edits = <T>(btn: HTMLElement, what: string, read: (id: string) => Promise<T>, open: (project: { readonly id: string; readonly name: string }, now: T) => void): void => {
    btn.addEventListener('click', () => {
      const id = ctx.project;
      if (id === null || !ctx.can('project.configure')) {
        ctx.toast(id === null ? 'Sample data: actions are off in the demo.' : ctx.deny('project.configure'));
        return;
      }
      void read(id).then(
        (now) => {
          open({ id, name: ctx.projectName ?? id }, now);
        },
        (e: unknown) => {
          ctx.toast(`Could not read the ${what}: ${e instanceof Error ? e.message : String(e)}`);
        },
      );
    });
  };
  edits(briefBtn, 'brief', (id) => ctx.api.brief(id), (project, text) => {
    openBriefDialog(ctx, project, text, ctx.retry);
  });
  edits(teamBtn, 'team', (id) => ctx.api.team(id), (project, team) => {
    openTeamDialog(ctx, project, team, ctx.retry);
  });
  startBtn.addEventListener('click', () => {
    if (ctx.project === null) return;
    const why = !ctx.can('project.start') ? ctx.deny('project.start') : null;
    if (why !== null) {
      ctx.toast(why);
      return;
    }
    lifecycle(() => ctx.api.startProject(ctx.project ?? ''), `Started ${ctx.projectName ?? ctx.project}.`, 'Could not start the project');
  });
  runNewBtn.addEventListener('click', () => {
    if (ctx.project === null) return;
    const why = !ctx.can('project.runNew') ? ctx.deny('project.runNew') : null;
    if (why !== null) {
      ctx.toast(why);
      return;
    }
    lifecycle(() => ctx.api.runNew(ctx.project ?? ''), `Started a new run of ${ctx.projectName ?? ctx.project}.`, 'Could not start a new run');
  });
  archiveBtn.addEventListener('click', () => {
    if (ctx.project === null) return;
    const why = !ctx.can('project.archive') ? ctx.deny('project.archive') : null;
    if (why !== null) {
      ctx.toast(why);
      return;
    }
    openDialog(document, {
      title: `Archive ${ctx.projectName ?? ctx.project}?`,
      text: 'Its pages become read-only for everyone, and new runs cannot start until it is unarchived. History stays readable.',
      submit: {
        label: 'Archive project',
        kind: 'bad',
        run: async () => {
          await ctx.api.archiveProject(ctx.project ?? '');
          ctx.toast(`${ctx.projectName ?? ctx.project} is archived.`);
          ctx.loadProjects();
        },
      },
    });
  });
  unarchiveBtn.addEventListener('click', () => {
    if (ctx.project === null) return;
    const why = !ctx.can('project.unarchive') ? ctx.deny('project.unarchive') : null;
    if (why !== null) {
      ctx.toast(why);
      return;
    }
    lifecycle(() => ctx.api.unarchiveProject(ctx.project ?? ''), `${ctx.projectName ?? ctx.project} is active again.`, 'Could not unarchive the project');
  });
  deleteBtn.addEventListener('click', ctx.deleteProject);

  const render = (state: AppState): void => {
    lastState = state;
    const canViewSettings = ctx.can('project.configure') || ctx.can('audit.view') || (ctx.perms.me?.global_role === 'admin');
    const canSeeActivity = ctx.can('audit.view');
    if (canSeeActivity && !loadedAudit) {
      loadedAudit = true;
      ctx.loadProjectAudit();
    }
    noAccess.hidden = canViewSettings || canSeeActivity;
    runSec.hidden = !canViewSettings;
    lifecycleSec.hidden = !canViewSettings;
    activitySec.hidden = !canSeeActivity;
    header.el.hidden = !noAccess.hidden;
    if (!canViewSettings && !canSeeActivity) return;

    header.setLead(`The goal, checks and lifecycle of ${ctx.projectName ?? ctx.project ?? 'this project'}.`, state.settings === null && state.settingsError === null);

    const settings = state.settings;
    errorBanner.update(state.settingsError);
    const run = settings?.run ?? null;
    el.classList.toggle('busy', run === null && state.settingsError === null);
    if (run !== null) {
      setHidden(facts, !hasGoal(run));
      setHidden(later, hasGoal(run));
      setText(briefBtn, hasGoal(run) ? 'Edit brief' : 'Write the brief');
      setText(goalDd, run.goal);
      setText(doneDd, run.done_test ?? 'None: the masters decide when the run is done.');
      doneDd.classList.toggle('mono', run.done_test !== null);
      checksList.replaceChildren(
        ...(run.checks.length === 0
          ? [h('li', { class: 'empty' }, 'No checks: the gate merges what the done-test passes.')]
          : run.checks.map((c) =>
              h('li', { class: 'ps-check' }, h('strong', null, c.name), h('code', { class: 'mono' }, c.command), h('span', { class: 'note' }, `${String(c.timeout_secs)} s`)),
            )),
      );
    }

    const project = state.projects?.find((p) => p.id === ctx.project) ?? null;
    const status = project?.status ?? 'created';
    const archived = project?.archived === true || status === 'archived';
    setHidden(startBtn, status !== 'created' && status !== 'done' && status !== 'error');
    setHidden(runNewBtn, status !== 'done');
    setHidden(archiveBtn, archived);
    setHidden(unarchiveBtn, !archived);
    setHidden(deleteBtn, !archived);
    for (const [btn, cap] of [
      [briefBtn, 'project.configure'],
      [teamBtn, 'project.configure'],
      [startBtn, 'project.start'],
      [runNewBtn, 'project.runNew'],
      [archiveBtn, 'project.archive'],
      [unarchiveBtn, 'project.unarchive'],
      [deleteBtn, 'project.delete'],
    ] as const) {
      const denied = !ctx.can(cap);
      setAttr(btn, 'aria-disabled', denied ? 'true' : null);
      if (denied) setAttr(btn, 'title', ctx.deny(cap));
    }
    setText(lifecycleNote, archived ? 'This project is archived and read-only. Unarchive it to start new work, or delete it for good.' : 'Lifecycle changes take effect immediately.');
  };

  return {
    el,
    heading: header.heading,
    update(state) {
      render(state);
      const st = lastState;
      if (st === null) return;
      if (ctx.can('audit.view')) {
        activity.update(st.projectAudit, st.projectAuditError, () => {
          ctx.loadProjectAudit();
        });
      }
    },
    destroy() {
      // No timers.
    },
  };
}
