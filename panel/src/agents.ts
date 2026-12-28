// The Agents page: every agent of the run, filtered by state and searched, and the selected one in
// detail. The list is the controller's (`GET /api/agents`, then live `agents` pushes); the detail
// is watched (`?agent=builder-17` in the address, so a reload keeps it). With nothing picked, the
// first paused agent is shown, as it is the one most likely to need the owner.

import { act, clusterChoices, dialogAct } from './actions.ts';
import { agentsLead, defaultAgent, filterAgents, filterPills } from './agent-model.ts';
import type { AgentFilter } from './agent-model.ts';
import { field, openDialog, select } from './dialog.ts';
import { h, setAttr } from './dom.ts';
import { fmtClock } from './format.ts';
import type { Page, PageContext } from './page.ts';
import { SKELETON_AGENT } from './skeleton.ts';
import type { AppState } from './store.ts';
import type { AgentCounts, AgentDetail } from './types.ts';
import { createAgentDetail } from './views/agent-detail.ts';
import type { AgentButton, AgentDetailState } from './views/agent-detail.ts';
import { createAgentFilters } from './views/agent-filters.ts';
import { createAgentList } from './views/agent-list.ts';
import { createErrorBanner } from './views/banners.ts';
import { createLeadHeader } from './views/page-header.ts';

const NO_COUNTS: AgentCounts = { all: 0, thinking: 0, tool: 0, queued: 0, paused: 0, idle: 0 };

/** Whether two detail states show the same thing. */
function sameDetail(a: AgentDetailState, b: AgentDetailState): boolean {
  if (a.kind === 'ok' || a.kind === 'loading') return a.kind === b.kind && a.agent === b.agent;
  return a.kind === b.kind && a.text === b.text;
}

export function createAgents(ctx: PageContext): Page {
  let state: AppState | null = null;
  let filter: AgentFilter = 'all';
  let query = '';
  let selected = ctx.params.get('agent');
  const busy = new Set<AgentButton>();
  /** The detail on screen, so a push that leaves it as it is does not redraw it. */
  let drawn: { readonly s: AgentDetailState; readonly busy: string; readonly gate: string } | null = null;

  const header = createLeadHeader('Agents', ctx.demo);
  const newAgent = h('button', { class: 'btn', type: 'button' }, 'New agent');
  const pauseCluster = h('button', { class: 'btn', type: 'button' }, 'Pause a cluster');
  header.right.append(newAgent, pauseCluster);
  const syncGuards = (): void => {
    const createDenied = !ctx.can('agent.create');
    setAttr(newAgent, 'aria-disabled', createDenied ? 'true' : null);
    if (createDenied) {
      setAttr(newAgent, 'title', ctx.deny('agent.create'));
      setAttr(newAgent, 'aria-describedby', 'ro-note');
    } else {
      setAttr(newAgent, 'title', null);
      setAttr(newAgent, 'aria-describedby', null);
    }
    const clusterDenied = !ctx.can('cluster.pause');
    setAttr(pauseCluster, 'aria-disabled', clusterDenied ? 'true' : null);
    if (clusterDenied) {
      setAttr(pauseCluster, 'title', ctx.deny('cluster.pause'));
      setAttr(pauseCluster, 'aria-describedby', 'ro-note');
    } else {
      setAttr(pauseCluster, 'title', null);
      setAttr(pauseCluster, 'aria-describedby', null);
    }
  };
  newAgent.addEventListener('click', () => {
    if (!ctx.can('agent.create')) {
      ctx.toast(ctx.deny('agent.create'));
      return;
    }
  });
  pauseCluster.addEventListener('click', () => {
    if (!ctx.can('cluster.pause')) {
      ctx.toast(ctx.deny('cluster.pause'));
      return;
    }
  });
  const errorBanner = createErrorBanner('Could not load the agents.', ctx.retry);
  const filters = createAgentFilters(
    (f) => {
      filter = f;
      render();
    },
    (q) => {
      query = q;
      render();
    },
  );

  const pick = (id: string): void => {
    selected = id;
    ctx.setParam('agent', id);
    ctx.watch(id);
    render();
  };
  const list = createAgentList((id) => {
    pick(id);
    ctx.openWindow('agent', id);
  });
  const detail = createAgentDetail(
    ctx.demo,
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
    { class: 'page page-agents' },
    header.el,
    errorBanner.el,
    filters.el,
    h('div', { class: 'row' }, list.el, detail.el),
  );

  /** The detail on screen, when it is the selected agent's. */
  const shown = (): AgentDetail | null => {
    const a = state?.agent;
    return a?.id === selected ? a : null;
  };

  const detailState = (s: AppState): AgentDetailState => {
    if (selected === null) {
      if (s.agents === null) return { kind: 'loading', agent: SKELETON_AGENT };
      return { kind: 'empty', text: 'No agents yet. They begin when the project is started.' };
    }
    const a = shown();
    if (a) return { kind: 'ok', agent: a, clock: (at) => fmtClock(at, new Date(ctx.now()), ctx.demo) };
    if (s.detailError !== null) return { kind: 'error', text: `Could not load ${selected}: ${s.detailError}` };
    return { kind: 'loading', agent: SKELETON_AGENT };
  };

  function render(): void {
    if (!state) return;
    syncGuards();
    // Watching the default agent can update the store, which renders again with the newer state:
    // read the state only after it.
    if (selected === null && state.agents) {
      const first = defaultAgent(state.agents.agents);
      if (first !== null) {
        selected = first;
        ctx.watch(first);
      }
    }
    const s = state;
    const page = s.agents;
    // A selected agent that is on screen keeps its detail, so its error shows here.
    errorBanner.update(s.agentsError ?? (shown() === null ? null : s.detailError));
    header.setLead(page ? agentsLead(page) : '', page === null);
    filters.update(filterPills(page?.counts ?? NO_COUNTS), filter, page === null);
    const rows = page ? filterAgents(page.agents, filter, query) : null;
    const empty =
      page && page.agents.length > 0
        ? `No agent matches${query.trim() === '' ? ' this filter' : ` “${query.trim()}”`}.`
        : 'No agents yet. They begin when the project is started.';
    list.update(rows, page?.counts.all ?? 0, selected, empty);
    const next = { s: detailState(s), busy: [...busy].join(), gate: gateKey() };
    if (!drawn || !sameDetail(drawn.s, next.s) || drawn.busy !== next.busy || drawn.gate !== next.gate) {
      drawn = next;
      detail.update(next.s, busy);
    }
  }

  /** Changes when the signed-in role or project archived state changes, so controls re-render. */
  const gateKey = (): string =>
    [ctx.can('agent.pause'), ctx.can('agent.resume'), ctx.can('agent.restart'), ctx.can('agent.stop'), ctx.can('agent.message')].join(',');

  const clusters = (): readonly (readonly [string, string])[] => clusterChoices(state?.overview ?? null, state?.agents?.agents ?? []);

  newAgent.addEventListener('click', () => {
    if (!ctx.can('agent.create')) return;
    const choices = clusters();
    if (choices.length === 0) {
      ctx.toast('There is no cluster to start an agent in yet: clusters are set in andaime.toml.');
      return;
    }
    const cluster = select(choices, shown()?.cluster_id);
    openDialog(document, {
      title: 'New agent',
      text: 'It joins the cluster with the cluster’s role, playbook and network profile, and takes the next ready task.',
      fields: [field('Cluster', cluster)],
      submit: {
        label: 'Start agent',
        kind: 'ink',
        run: () =>
          dialogAct(ctx, async () => {
            const id = await ctx.api.newAgent(cluster.value);
            pick(id);
            return `Started ${id}.`;
          }),
      },
    });
  });

  pauseCluster.addEventListener('click', () => {
    if (!ctx.can('cluster.pause')) return;
    const choices = clusters();
    if (choices.length === 0) {
      ctx.toast('There is no cluster to pause yet: clusters are set in andaime.toml.');
      return;
    }
    const cluster = select(choices, shown()?.cluster_id);
    const name = (): string => choices.find(([id]) => id === cluster.value)?.[1] ?? cluster.value;
    const set = (paused: boolean): Promise<void> =>
      dialogAct(ctx, async () => {
        await ctx.api.pauseCluster(cluster.value, paused);
        return paused ? `${name()} paused.` : `${name()} resumed.`;
      });
    openDialog(document, {
      title: 'Pause a cluster',
      text: 'Its agents stop after their current turn and keep their state. Resume starts them again.',
      fields: [field('Cluster', cluster)],
      more: [{ label: 'Resume', run: () => set(false) }],
      submit: { label: 'Pause', kind: 'ink', run: () => set(true) },
    });
  });

  const run = (b: AgentButton, call: () => Promise<unknown>, done: string, failed: string): void => {
    busy.add(b);
    render();
    void act(ctx, call, done, failed).finally(() => {
      busy.delete(b);
      render();
    });
  };

  function onAction(b: AgentButton): void {
    const a = shown();
    if (!a || busy.has(b)) return;
    const id = a.id;
    const cap =
      b === 'message'
        ? 'agent.message'
        : b === 'toggle'
          ? a.state === 'paused' || a.state === 'stopped'
            ? 'agent.resume'
            : 'agent.pause'
          : b === 'restart'
            ? 'agent.restart'
            : 'agent.stop';
    if (!ctx.can(cap)) {
      ctx.toast(ctx.deny(cap));
      return;
    }
    switch (b) {
      case 'toggle': {
        const resume = a.state === 'paused' || a.state === 'stopped';
        run(b, () => ctx.api.agentAction(id, resume ? 'resume' : 'pause'), resume ? `${id} resumed.` : `${id} paused.`, `Could not ${resume ? 'resume' : 'pause'} ${id}`);
        return;
      }
      case 'restart':
        run(b, () => ctx.api.agentAction(id, 'restart'), `${id} restarts from its checkpoint.`, `Could not restart ${id}`);
        return;
      case 'message': {
        const text = h('textarea', { class: 'inp', rows: 4, required: true, maxlength: 4000 });
        openDialog(document, {
          title: `Message ${id}`,
          text: 'It reads the message at the start of its next turn.',
          fields: [field('Message', text)],
          submit: {
            label: 'Send',
            kind: 'ink',
            run: () =>
              dialogAct(ctx, async () => {
                await ctx.api.messageAgent(id, text.value.trim());
                return `Message sent to ${id}.`;
              }),
          },
        });
        return;
      }
      case 'stop':
        if (a.state === 'stopped') return;
        openDialog(document, {
          title: `Stop ${id}?`,
          text: 'It stops after its current turn and keeps its state; its task goes back to the queue. Resume starts it again.',
          submit: {
            label: 'Stop agent',
            kind: 'bad',
            run: () =>
              dialogAct(ctx, async () => {
                await ctx.api.agentAction(id, 'stop');
                return `${id} stopped.`;
              }),
          },
        });
        return;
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
      list.destroy();
    },
  };
}

