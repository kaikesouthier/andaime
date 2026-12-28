// The Tasks and merge gate page: the task graph, the scheduler queue, the merge gate and the
// selected task in detail. The data is the controller's (`GET /api/tasks`, then live `tasks`
// pushes); the detail is watched (`?task=T-188` in the address, so a reload keeps it). With
// nothing picked, the task that most needs the owner is shown: a paused one, then one sent back.

import { act, clusterChoices, dialogAct } from './actions.ts';
import { STATE_LABEL } from './agent-model.ts';
import { field, openDialog, select } from './dialog.ts';
import { h, setAttr } from './dom.ts';
import { fmtClock } from './format.ts';
import type { Page, PageContext } from './page.ts';
import { parseAgentsPage } from './schema.ts';
import { SKELETON_TASK } from './skeleton.ts';
import type { AppState } from './store.ts';
import { PRIORITY_LABEL, defaultTask, raised, tasksLead } from './task-model.ts';
import type { AgentRow, TaskDetail } from './types.ts';
import { createErrorBanner } from './views/banners.ts';
import { createGate } from './views/gate.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createQueue } from './views/queue.ts';
import { createTaskDetail, raiseBlocked } from './views/task-detail.ts';
import type { TaskButton, TaskDetailState } from './views/task-detail.ts';
import { createTaskGraph } from './views/task-graph.ts';

/** "a, b\nc" → ["a", "b", "c"] */
function list(text: string): string[] {
  return text
    .split(/[\s,]+/)
    .map((v) => v.trim())
    .filter((v) => v !== '');
}

/** Whether two detail states show the same thing. */
function sameDetail(a: TaskDetailState, b: TaskDetailState): boolean {
  if (a.kind === 'ok' || a.kind === 'loading') return a.kind === b.kind && a.task === b.task;
  return a.kind === b.kind && a.text === b.text;
}

export function createTasks(ctx: PageContext): Page {
  let state: AppState | null = null;
  let selected = ctx.params.get('task');
  const busy = new Set<TaskButton>();
  /** The detail on screen, so a push that leaves it as it is does not redraw it. */
  let drawn: { readonly s: TaskDetailState; readonly busy: string; readonly gate: string } | null = null;

  const header = createLeadHeader('Tasks and merge gate', ctx.demo);
  const addTask = h('button', { class: 'btn', type: 'button' }, 'Add task');
  header.right.append(addTask);
  const syncGuards = (): void => {
    const denied = !ctx.can('task.add');
    setAttr(addTask, 'aria-disabled', denied ? 'true' : null);
    if (denied) {
      setAttr(addTask, 'title', ctx.deny('task.add'));
      setAttr(addTask, 'aria-describedby', 'ro-note');
    } else {
      setAttr(addTask, 'title', null);
      setAttr(addTask, 'aria-describedby', null);
    }
  };
  addTask.addEventListener('click', () => {
    if (!ctx.can('task.add')) ctx.toast(ctx.deny('task.add'));
  });
  const errorBanner = createErrorBanner('Could not load the tasks.', ctx.retry);

  const pick = (id: string): void => {
    selected = id;
    ctx.setParam('task', id);
    ctx.watch(id);
    render();
  };
  const graph = createTaskGraph(pick);
  const queue = createQueue(ctx.demo);
  const gate = createGate();
  const detail = createTaskDetail(
    (b) => {
      onAction(b);
    },
    ctx.retry,
    {
      can: (cap) => ctx.can(cap),
      reason: (cap) => ctx.deny(cap),
      describedBy: 'ro-note',
    },
  );

  const el = h(
    'div',
    { class: 'page page-tasks' },
    header.el,
    errorBanner.el,
    h('div', { class: 'row' }, graph.el, queue.el),
    h('div', { class: 'row' }, gate.el, detail.el),
  );

  const clock = (at: number): string => fmtClock(at, new Date(ctx.now()), ctx.demo);

  /** The detail on screen, when it is the selected task's. */
  const shown = (): TaskDetail | null => {
    const t = state?.task;
    return t?.id === selected ? t : null;
  };

  const detailState = (s: AppState): TaskDetailState => {
    if (selected === null) {
      if (s.tasks === null) return { kind: 'loading', task: SKELETON_TASK };
      return { kind: 'empty', text: 'No tasks yet. The plan master turns the project’s goal into tasks in Discover.' };
    }
    const t = shown();
    if (t) return { kind: 'ok', task: t, clock };
    if (s.detailError !== null) return { kind: 'error', text: `Could not load ${selected}: ${s.detailError}` };
    return { kind: 'loading', task: SKELETON_TASK };
  };

  function render(): void {
    if (!state) return;
    syncGuards();
    // Watching the default task can update the store, which renders again: read the state after.
    if (selected === null && state.tasks) {
      const first = defaultTask(state.tasks.tasks);
      if (first !== null) {
        selected = first;
        ctx.watch(first);
      }
    }
    const s = state;
    const page = s.tasks;
    // A selected task that is on screen keeps its detail, so its error shows here.
    errorBanner.update(s.tasksError ?? (shown() === null ? null : s.detailError));
    header.setLead(page ? tasksLead(page.counts) : '', page === null);
    graph.update(page?.tasks ?? null, selected);
    queue.update(page);
    gate.update(page?.gate ?? null, clock);
    const next = { s: detailState(s), busy: [...busy].join(), gate: gateKey() };
    if (!drawn || !sameDetail(drawn.s, next.s) || drawn.busy !== next.busy || drawn.gate !== next.gate) {
      drawn = next;
      detail.update(next.s, busy);
    }
  }

  /** Changes when the signed-in role or project archived state changes, so controls re-render. */
  const gateKey = (): string => [ctx.can('task.reassign'), ctx.can('task.priority'), ctx.can('task.split')].join(',');

  addTask.addEventListener('click', () => {
    if (!ctx.can('task.add')) return;
    const choices = clusterChoices(state?.overview ?? null, state?.agents?.agents ?? []);
    if (choices.length === 0) {
      ctx.toast('There is no cluster to give a task to yet: clusters are set in andaime.toml.');
      return;
    }
    const title = h('input', { class: 'inp', type: 'text', required: true, maxlength: 200, autocomplete: 'off' });
    const description = h('textarea', { class: 'inp', rows: 3 });
    const cluster = select(choices);
    const doneTest = h('input', { class: 'inp mono', type: 'text', autocomplete: 'off', spellcheck: 'false' });
    const files = h('textarea', { class: 'inp mono', rows: 2, spellcheck: 'false' });
    const deps = h('input', { class: 'inp mono', type: 'text', autocomplete: 'off', spellcheck: 'false' });
    openDialog(document, {
      title: 'Add task',
      text: 'It becomes ready when everything it depends on is merged, and goes to an idle agent of its cluster.',
      fields: [
        field('Title', title),
        field('Description', description),
        field('Cluster', cluster),
        field('Done-test', doneTest, 'The test that proves it is done, such as e2e/checkout.spec.ts.'),
        field('Files', files, 'The file lease: globs, one per line.'),
        field('Depends on', deps, 'Task ids, separated by commas.'),
      ],
      submit: {
        label: 'Add task',
        kind: 'ink',
        run: () =>
          dialogAct(ctx, async () => {
            const id = await ctx.api.addTask({
              title: title.value.trim(),
              description: description.value.trim(),
              cluster: cluster.value,
              done_test: doneTest.value.trim(),
              files: list(files.value),
              deps: list(deps.value),
            });
            pick(id);
            return `Added ${id}.`;
          }),
      },
    });
  });

  const run = (b: TaskButton, call: () => Promise<unknown>, done: string, failed: string): void => {
    busy.add(b);
    render();
    void act(ctx, call, done, failed).finally(() => {
      busy.delete(b);
      render();
    });
  };

  const reassignDialog = (t: TaskDetail, agents: readonly AgentRow[]): void => {
    const mates = agents.filter((a) => a.cluster === t.cluster && a.id !== t.owner);
    const agent = select([['', 'Any idle agent'], ...mates.map((a) => [a.id, `${a.id} · ${STATE_LABEL[a.state]}`] as const)]);
    openDialog(document, {
      title: `Reassign ${t.id}`,
      text: t.owner === null ? 'Nobody has it yet.' : `${t.owner} has it now; it keeps its branch and history.`,
      fields: [field('Give it to', agent)],
      submit: {
        label: 'Reassign',
        kind: 'ink',
        run: () =>
          dialogAct(ctx, async () => {
            await ctx.api.reassign(t.id, agent.value);
            return agent.value === '' ? `${t.id} goes to the next idle agent.` : `${t.id} goes to ${agent.value}.`;
          }),
      },
    });
  };

  function onAction(b: TaskButton): void {
    const t = shown();
    if (!t || busy.has(b)) return;
    const cap = b === 'raise' ? 'task.priority' : b === 'reassign' ? 'task.reassign' : 'task.split';
    if (!ctx.can(cap)) {
      ctx.toast(ctx.deny(cap));
      return;
    }
    switch (b) {
      case 'raise': {
        const to = raised(t.priority);
        const why = raiseBlocked(t);
        if (to === null || why !== null) {
          ctx.toast(why ?? 'It has the highest priority already.');
          return;
        }
        run(b, () => ctx.api.setPriority(t.id, to), `${t.id} raised to ${PRIORITY_LABEL[to]}.`, `Could not raise ${t.id}`);
        return;
      }
      case 'reassign': {
        const known = state?.agents?.agents;
        if (known) {
          reassignDialog(t, known);
          return;
        }
        busy.add(b);
        render();
        const agents =
          ctx.request === undefined
            ? ctx.api.agents()
            : ctx.request('agents').then(parseAgentsPage, () => ctx.api.agents());
        agents.then(
          (p) => {
            reassignDialog(t, p.agents);
          },
          () => {
            reassignDialog(t, []);
          },
        ).finally(() => {
          busy.delete(b);
          render();
        });
        return;
      }
      case 'split': {
        const how = h('textarea', { class: 'inp', rows: 4, required: true, maxlength: 4000 });
        openDialog(document, {
          title: `Split ${t.id}`,
          text: 'The plan master splits it along these lines; the new tasks keep its contract and dependencies.',
          fields: [field('How to split it', how)],
          submit: {
            label: 'Split',
            kind: 'ink',
            run: () =>
              dialogAct(ctx, async () => {
                await ctx.api.split(t.id, how.value.trim());
                return `${t.id} goes to the plan master to be split.`;
              }),
          },
        });
        return;
      }
    }
  }

  if (selected !== null) ctx.watch(selected);

  return {
    el,
    heading: header.heading,
    update(next) {
      state = next;
      render();
    },
    destroy() {
      // Nothing to release: the views hold no timers or observers.
    },
  };
}
