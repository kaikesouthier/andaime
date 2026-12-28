// The selected task: its state, owner, contract, done-test, file lease and worktree, its history,
// and what the owner can do with it.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtCount, isoWhen } from '../format.ts';
import { PRIORITY_LABEL, TASK_STATE_LABEL, TONE, raised } from '../task-model.ts';
import type { HistoryItem, TaskDetail } from '../types.ts';

export type TaskDetailState =
  | { readonly kind: 'loading'; readonly task: TaskDetail }
  | { readonly kind: 'ok'; readonly task: TaskDetail; readonly clock: (at: number) => string }
  | { readonly kind: 'empty'; readonly text: string }
  | { readonly kind: 'error'; readonly text: string };

export type TaskButton = 'reassign' | 'split' | 'raise';
export type TaskCap = 'task.reassign' | 'task.priority' | 'task.split';

/** Permission gate for the task's workflow actions. */
export interface TaskGate {
  readonly can: (cap: TaskCap) => boolean;
  readonly reason: (cap: TaskCap) => string;
  readonly describedBy?: string;
}

export interface TaskDetailView {
  readonly el: HTMLElement;
  update(s: TaskDetailState, busy: ReadonlySet<TaskButton>): void;
}

/** Why Raise priority is off, or `null` when it can raise. */
export function raiseBlocked(t: TaskDetail): string | null {
  if (raised(t.priority) !== null) return null;
  return t.priority === 'path' ? 'It is on the critical path already, the highest priority for a task.' : 'It has the highest priority already.';
}

export function createTaskDetail(onAction: (b: TaskButton) => void, onRetry: () => void, gate?: TaskGate): TaskDetailView {
  const head = h('span', { class: 'mono td-id skel' });
  const title = h('h2', { class: 'skel' });
  const badge = h('span', { class: 'badge' });
  const badgeText = h('span', { class: 'skel' });
  badge.append(badgeText);
  const desc = h('p', { class: 'td-desc skel' });
  const dd = (): HTMLElement => h('dd', { class: 'mono skel' });
  const owner = dd();
  const parent = dd();
  const helpers = dd();
  const contract = dd();
  const doneTest = dd();
  const files = dd();
  const leaseMode = dd();
  const reads = dd();
  const exclusive = dd();
  const changed = dd();
  const worktree = dd();
  const priority = dd();
  const testsDt = h('dt', null, 'Tests');
  const tests = dd();
  const dl = h(
    'dl',
    { class: 'tdl' },
    h('dt', null, 'Owner'),
    owner,
    h('dt', null, 'Parent'),
    parent,
    h('dt', null, 'Helpers'),
    helpers,
    h('dt', null, 'Contract'),
    contract,
    h('dt', null, 'Done-test'),
    doneTest,
    h('dt', null, 'Files'),
    files,
    h('dt', null, 'Lease mode'),
    leaseMode,
    h('dt', null, 'Reads'),
    reads,
    h('dt', null, 'Exclusive'),
    exclusive,
    h('dt', null, 'Changed files'),
    changed,
    h('dt', null, 'Worktree'),
    worktree,
    h('dt', null, 'Priority'),
    priority,
    testsDt,
    tests,
  );

  let clock: (at: number) => string = () => '00:00';
  const histParts = new WeakMap<HTMLLIElement, { readonly time: HTMLTimeElement; readonly text: HTMLSpanElement }>();
  const histEl = h('ol', { class: 'hist' });
  const history = new KeyedList<HistoryItem, HTMLLIElement>(histEl, {
    key: (x) => `${x.at}|${x.text}`,
    create: () => {
      const time = h('time', { class: 'mono skel' });
      const text = h('span', { class: 'skel' });
      const li = h('li', null, time, text);
      histParts.set(li, { time, text });
      return li;
    },
    update: (li, x) => {
      const e = histParts.get(li);
      if (!e) return;
      setText(e.time, clock(x.at));
      setAttr(e.time, 'datetime', isoWhen(x.at));
      setText(e.text, x.text);
    },
  });
  const noHistory = h('p', { class: 'empty' }, 'Nothing has happened to it yet.');

  const button = (b: TaskButton, label: string): HTMLButtonElement => {
    const el = h('button', { class: 'btn', type: 'button' }, label);
    el.addEventListener('click', () => {
      onAction(b);
    });
    return el;
  };
  const reassign = button('reassign', 'Reassign');
  const split = button('split', 'Split');
  const raise = button('raise', 'Raise priority');
  const buttons: Readonly<Record<TaskButton, HTMLButtonElement>> = { reassign, split, raise };

  const body = h(
    'div',
    { class: 'td-body' },
    h('div', { class: 'td-head' }, head, title, badge),
    desc,
    dl,
    h('div', { class: 'td-hist' }, h('h3', { class: 'td-k' }, 'History'), histEl, noHistory),
    h('div', { class: 'ad-actions' }, reassign, split, raise),
  );
  const messageText = h('p', { class: 'empty' });
  const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  retry.addEventListener('click', onRetry);
  const messageEl = h('div', { class: 'ad-msg' }, messageText, retry);
  const el = h('section', { class: 'panel tdetail', 'aria-label': 'Task detail' }, body, messageEl);

  const fill = (t: TaskDetail): void => {
    setText(head, `${t.id} · ${t.cluster_short}`);
    setAttr(head, 'title', t.cluster);
    setText(title, t.title);
    setAttr(badge, 'class', `badge tb-${TONE[t.state]}`);
    setText(badgeText, TASK_STATE_LABEL[t.state]);
    setText(desc, t.description);
    setHidden(desc, t.description === '' || t.description === t.title);
    setText(owner, t.owner ?? 'unclaimed');
    setText(parent, t.parent === '' ? '—' : t.parent);
    setText(
      helpers,
      t.helpers.length > 0
        ? t.helpers.map((h) => `${h.id} ${TASK_STATE_LABEL[h.state].toLowerCase()} — ${h.title}`).join('; ')
        : '—',
    );
    setText(contract, t.contract === '' ? '—' : t.contract);
    setText(doneTest, t.done_test === '' ? '—' : t.done_test);
    setText(files, t.files.length > 0 ? t.files.join(', ') : '—');
    setText(leaseMode, t.lease_mode);
    setText(reads, t.reads.length > 0 ? t.reads.join(', ') : '—');
    setText(exclusive, t.exclusive.length > 0 ? t.exclusive.join(', ') : '—');
    setText(changed, t.actual_files.length > 0 ? t.actual_files.join(', ') : '—');
    setText(worktree, t.worktree === '' ? '—' : t.worktree);
    setText(priority, PRIORITY_LABEL[t.priority]);
    setHidden(testsDt, t.tests === null);
    setHidden(tests, t.tests === null);
    if (t.tests) setText(tests, `${fmtCount(t.tests.passed)} passed, ${fmtCount(t.tests.failed)} failed`);
    history.update(t.history);
    setHidden(histEl, t.history.length === 0);
    setHidden(noHistory, t.history.length > 0);
  };

  return {
    el,
    update(s, busy) {
      const shown = s.kind === 'ok' || s.kind === 'loading';
      setHidden(body, !shown);
      setHidden(messageEl, shown);
      el.classList.toggle('busy', s.kind === 'loading');
      setAttr(el, 'aria-busy', s.kind === 'loading' ? 'true' : null);
      if (s.kind === 'empty' || s.kind === 'error') {
        setText(messageText, s.text);
        setHidden(retry, s.kind === 'empty');
        return;
      }
      clock = s.kind === 'ok' ? s.clock : () => '00:00';
      fill(s.task);
      const blocked = raiseBlocked(s.task);
      const caps: Readonly<Record<TaskButton, TaskCap>> = {
        reassign: 'task.reassign',
        split: 'task.split',
        raise: 'task.priority',
      };
      for (const [b, el] of Object.entries(buttons) as [TaskButton, HTMLButtonElement][]) {
        const cap = caps[b];
        const deniedReason = gate !== undefined && !gate.can(cap) ? gate.reason(cap) : null;
        const off = s.kind === 'loading' || busy.has(b) || (b === 'raise' && blocked !== null) || deniedReason !== null;
        setAttr(el, 'aria-disabled', off ? 'true' : null);
        if (deniedReason !== null) {
          setAttr(el, 'title', deniedReason);
          setAttr(el, 'aria-describedby', gate?.describedBy ?? 'ro-note');
        } else {
          setAttr(el, 'aria-describedby', null);
          setAttr(el, 'title', b === 'raise' ? blocked : null);
        }
      }
    },
  };
}
