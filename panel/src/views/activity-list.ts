// One activity/audit list shared by the project Activity section and the Access page: who did
// what, where, and how it ended, newest first.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtWhen } from '../format.ts';
import type { AuditRow } from '../types.ts';

export interface ActivityList {
  readonly el: HTMLElement;
  update(rows: readonly AuditRow[] | null, error: string | null, onRetry: () => void, emptyText?: string): void;
}

const OUTCOME: Readonly<Record<AuditRow['outcome'], string>> = { ok: 'Ok', denied: 'Denied', failed: 'Failed' };

export function createActivityList(label: string, emptyText: string): ActivityList {
  const list = h('ul', { class: 'act-list', 'aria-label': label });
  const keyed = new KeyedList<AuditRow, HTMLLIElement>(list, {
    key: (r) => String(r.id),
    create: () => {
      const time = h('time', { class: 'mono act-time' });
      const actor = h('strong', { class: 'act-actor' });
      const action = h('span', { class: 'mono act-action' });
      const target = h('span', { class: 'act-target' });
      const outcome = h('span', { class: 'badge act-outcome' });
      const detail = h('span', { class: 'act-detail' });
      const li = h(
        'li',
        { class: 'act-row' },
        h('span', { class: 'act-l1' }, time, actor, action, target, outcome),
        detail,
      );
      return li;
    },
    update: (li, r) => {
      const time = li.querySelector<HTMLTimeElement>('.act-time');
      const actor = li.querySelector<HTMLElement>('.act-actor');
      const action = li.querySelector<HTMLElement>('.act-action');
      const target = li.querySelector<HTMLElement>('.act-target');
      const outcome = li.querySelector<HTMLElement>('.act-outcome');
      const detail = li.querySelector<HTMLElement>('.act-detail');
      if (time !== null) {
        setText(time, fmtWhen(r.at, new Date(r.at)));
        setAttr(time, 'datetime', new Date(r.at).toISOString());
      }
      if (actor !== null) {
        setText(actor, r.actor_role === '' ? r.actor_name : `${r.actor_name} (${r.actor_role})`);
      }
      if (action !== null) setText(action, r.action);
      if (target !== null) {
        setText(target, r.target === '' ? '' : `· ${r.target}`);
        setHidden(target, r.target === '');
      }
      if (outcome !== null) {
        setText(outcome, OUTCOME[r.outcome]);
        setAttr(outcome, 'class', `badge act-outcome out-${r.outcome}`);
      }
      if (detail !== null) {
        setText(detail, r.detail);
        setHidden(detail, r.detail === '');
      }
    },
  });
  const skeleton = h('div', { class: 'act-sk', 'aria-hidden': 'true' }, [1, 2, 3].map(() => h('span', { class: 'skel' }, '14:32 · Dana Kim (Operator) · run.pause · ok')));
  const empty = h('p', { class: 'empty' }, emptyText);
  const alert = h('div', { class: 'alert', role: 'alert' });
  setHidden(alert, true);
  const alertText = h('span');
  const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  alert.append(h('strong', null, 'Could not load the activity.'), alertText, retry);
  const el = h('div', { class: 'activity-wrap' }, alert, list, skeleton, empty);
  let retryFn: () => void = () => undefined;
  retry.addEventListener('click', () => {
    retryFn();
  });
  return {
    el,
    update(rows, error, onRetry, text) {
      retryFn = onRetry;
      setHidden(alert, error === null);
      if (error !== null) setText(alertText, error);
      const loading = rows === null && error === null;
      setHidden(skeleton, !loading);
      const count = rows?.length ?? 0;
      setHidden(list, loading || count === 0 || error !== null);
      setHidden(empty, loading || error !== null || !(rows !== null && count === 0));
      if (text !== undefined) setText(empty, text);
      keyed.update(error === null && rows !== null ? rows : []);
    },
  };
}
