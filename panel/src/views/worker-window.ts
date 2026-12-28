// A worker's floating window: its state and what it has (system, CPUs, memory, slots), and the
// agents placed on it, each with its state, the task it is on and for how long. Choosing an agent
// opens that agent's window.

import { STATE_LABEL } from '../agent-model.ts';
import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtSpan } from '../format.ts';
import type { AgentState, WorkerAgent, WorkerWindow } from '../types.ts';

export interface WorkerWindowView {
  update(w: WorkerWindow, now: number): void;
  fail(text: string): void;
}

interface AgentEls {
  readonly dot: HTMLElement;
  readonly id: HTMLElement;
  readonly role: HTMLElement;
  readonly task: HTMLElement;
  readonly since: HTMLElement;
  readonly doing: HTMLElement;
}

/** A worker's state dot, in the agents' colours: online green, draining amber, offline grey, revoked red. */
const WORKER_DOT: Readonly<Record<WorkerWindow['state'], AgentState>> = { online: 'thinking', draining: 'paused', offline: 'idle', revoked: 'stopped' };

/** "T-203 · DNS zone editor API", or what the agent does without a task. */
function taskLine(a: WorkerAgent): string {
  if (a.task === null) return 'no task';
  return a.task_title === '' ? a.task : `${a.task} · ${a.task_title}`;
}

/** Fills a window's title area and body; the title becomes the worker's name once known. */
export function createWorkerWindow(
  { head, name, body }: { readonly head: HTMLElement; readonly name: HTMLElement; readonly body: HTMLElement },
  openAgent: (id: string) => void,
): WorkerWindowView {
  const dot = h('span', { class: 'dot8 fd-idle', 'aria-hidden': 'true' });
  const badge = h('span', { class: 'fw-role' });
  head.prepend(dot);
  head.append(badge);

  const facts = h('p', { class: 'fw-sub' });
  const error = h('p', { class: 'fw-err', role: 'status', hidden: true });
  const listEl = h('ul', { class: 'ww', 'aria-label': 'Agents on this worker' });
  const empty = h('p', { class: 'fw-empty' }, 'Loading…');
  body.append(facts, error, h('div', { class: 'tx' }, listEl, empty));

  const parts = new WeakMap<HTMLElement, AgentEls>();
  const list = new KeyedList<WorkerAgent & { readonly for: string }, HTMLElement>(listEl, {
    key: (a) => a.id,
    create: (a) => {
      const e: AgentEls = {
        dot: h('span', { class: 'dot8', 'aria-hidden': 'true' }),
        id: h('strong', { class: 'mono' }),
        role: h('span', { class: 'ww-m' }),
        task: h('span', { class: 'ww-t' }),
        since: h('span', { class: 'ww-m' }),
        doing: h('span', { class: 'ww-d mono' }),
      };
      const btn = h('button', { class: 'ww-a', type: 'button' }, h('span', { class: 'ww-l' }, e.dot, e.id, e.role, e.since), e.task, e.doing);
      btn.addEventListener('click', () => {
        openAgent(a.id);
      });
      const li = h('li', null, btn);
      parts.set(li, e);
      return li;
    },
    update: (li, a) => {
      const e = parts.get(li);
      if (!e) return;
      setAttr(e.dot, 'class', `dot8 fd-${a.state}`);
      setText(e.id, a.id);
      setText(e.role, `${a.role} · ${STATE_LABEL[a.state]}`);
      setText(e.task, taskLine(a));
      setText(e.since, a.for);
      setText(e.doing, a.doing);
      setHidden(e.doing, a.doing === '');
      setAttr(li.firstElementChild ?? li, 'aria-label', `${a.id}, ${a.role}, ${STATE_LABEL[a.state]}: ${taskLine(a)}${a.for === '' ? '' : `, ${a.for}`}. Open its window.`);
    },
  });

  return {
    update(w, now) {
      setHidden(error, true);
      setAttr(dot, 'class', `dot8 fd-${WORKER_DOT[w.state]}`);
      setText(name, w.name);
      setText(badge, w.name === w.id ? w.state : `${w.id} · ${w.state}`);
      const busy = w.slots > 0 ? ` · ${String(w.running)} of ${String(w.slots)} slots busy` : '';
      setText(facts, `${w.facts.join(' · ')}${busy}`);
      list.update(w.agents.map((a) => ({ ...a, for: a.since === null ? '' : `for ${fmtSpan(now - a.since)}` })));
      setHidden(empty, w.agents.length > 0);
      setText(empty, 'No agents on this worker now.');
    },
    fail(text) {
      setText(error, text);
      setHidden(error, false);
      setText(empty, text);
    },
  };
}
