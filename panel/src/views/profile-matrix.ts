// "Who uses which profile": a row per cluster, a column per profile, and a mark where the two meet.
// The mark has its text for screen readers beside it, as an icon alone says nothing to them.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { plural } from '../format.ts';
import { CHECK_ICON, icon } from '../icons.ts';
import { WHERE_SET } from '../network-model.ts';
import type { NetworkCluster } from '../types.ts';

export interface ProfileMatrixView {
  readonly el: HTMLElement;
  /** `clusters: null` while loading. */
  update(clusters: readonly NetworkCluster[] | null, profiles: readonly string[]): void;
}

interface RowEls {
  readonly name: Text;
  readonly agents: HTMLElement;
  /** One per profile, in the columns' order. */
  readonly marks: readonly HTMLElement[];
}

export function createProfileMatrix(): ProfileMatrixView {
  const parts = new WeakMap<HTMLTableRowElement, RowEls>();
  let columns: readonly string[] = [];

  const headRow = h('tr');
  const body = h('tbody');
  const rows = new KeyedList<NetworkCluster, HTMLTableRowElement>(body, {
    // A new set of profiles makes new rows, with a cell per profile.
    key: (c) => `${c.id}\n${columns.join('\n')}`,
    create: () => {
      const name = document.createTextNode('');
      const agents = h('span', { class: 'mx-n' });
      const marks = columns.map(() => h('span', { class: 'mx-on' }, icon(CHECK_ICON, 18), h('span', { class: 'sr-only' }, 'Used')));
      const tr = h('tr', null, h('th', { scope: 'row' }, name, ' ', agents), marks.map((m) => h('td', { class: 'mx-c' }, m)));
      parts.set(tr, { name, agents, marks });
      return tr;
    },
    update: (tr, c) => {
      const e = parts.get(tr);
      if (!e) return;
      setText(e.name, c.name);
      setText(e.agents, plural(c.agents, 'agent'));
      e.marks.forEach((m, i) => {
        setHidden(m, columns[i] !== c.profile);
      });
    },
  });
  const table = h('table', { class: 't mx' }, h('thead', null, headRow), body);
  const skeleton = h('div', { class: 'mx-sk', 'aria-hidden': 'true' }, h('span', { class: 'skel' }, 'Who uses which profile, loading'));
  const empty = h('p', { class: 'empty' }, 'No clusters. They are set in andaime.toml ([[clusters]]).');
  const wrap = h('div', { class: 'tbl-x' }, table);
  const el = h(
    'section',
    { class: 'panel mx-sec', 'aria-labelledby': 'mx-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'mx-h' }, 'Who uses which profile')),
    h('p', { class: 'note' }, WHERE_SET),
    wrap,
    skeleton,
    empty,
  );

  return {
    el,
    update(clusters, profiles) {
      const loading = clusters === null;
      el.classList.toggle('busy', loading);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      setHidden(skeleton, !loading);
      setHidden(wrap, loading || clusters.length === 0);
      setHidden(empty, loading || clusters.length > 0);
      if (profiles.join('\n') !== columns.join('\n')) {
        columns = profiles;
        headRow.replaceChildren(
          h('th', { scope: 'col', class: 'mx-cl' }, 'Cluster'),
          ...profiles.map((p) => h('th', { scope: 'col', class: 'mx-p mono' }, p)),
        );
      }
      rows.update(clusters ?? []);
    },
  };
}
