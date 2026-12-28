// The selected cluster: its master, its agents by state, network, workers, playbook and what it
// is working on.

import { KeyedList, h, setHidden, setText, setWidthPct } from '../dom.ts';
import { fmtCount, fmtStates, pct } from '../format.ts';
import { href } from '../routes.ts';
import type { Cluster } from '../types.ts';

export interface ClusterCard {
  readonly el: HTMLElement;
  update(c: Cluster | null): void;
}

export function createClusterCard(demo: boolean): ClusterCard {
  const name = h('h2', { class: 'sk' });
  const lead = h('span', { class: 'note sk' });
  const segs = (['s-green', 's-blue', 's-gray', 's-orange'] as const).map((c) => h('span', { class: c }));
  const bar = h('div', { class: 'bar8', 'aria-hidden': 'true' }, segs);
  const counts = h('p', { class: 'sel-counts sk' });
  const profile = h('a', { class: 'mono sk', href: href('/network', demo) });
  const workers = h('dd', { class: 'mono sk' });
  const playbook = h('dd', { class: 'mono sk' });
  const kv = h(
    'dl',
    { class: 'kv' },
    h('dt', null, 'Network'),
    h('dd', null, profile),
    h('dt', null, 'Workers'),
    workers,
    h('dt', null, 'Playbook'),
    playbook,
  );
  const tasksEl = h('ul', { class: 'tasks' });
  const tasks = new KeyedList<string, HTMLLIElement>(tasksEl, {
    key: (t) => t,
    create: () => h('li', { class: 'task sk' }),
    update: (li, t) => {
      setText(li, t);
    },
  });
  const none = h('p', { class: 'task none' }, 'Nothing yet');
  const working = h('div', { class: 'working' }, h('h3', { class: 'working-k' }, 'Working on'), tasksEl, none);
  const open = h('a', { class: 'btn self-start', href: href('/agents', demo) }, 'Open these agents');
  const empty = h('p', { class: 'empty' }, 'Clusters are set in andaime.toml.');
  const details = [bar, counts, kv, working, open];
  const el = h('section', { class: 'panel', 'aria-label': 'Selected cluster' }, h('div', { class: 'ph' }, name, lead), ...details, empty);

  return {
    el,
    update(c) {
      setHidden(empty, c !== null);
      for (const d of details) setHidden(d, c === null);
      setHidden(lead, c === null);
      if (!c) {
        setText(name, 'No clusters');
        return;
      }
      setText(name, c.name);
      setText(lead, `led by the ${c.master_label} master`);
      bar.classList.toggle('track', c.n <= 0);
      [c.t, c.w, c.q, c.p].forEach((v, i) => {
        const seg = segs[i];
        if (seg) setWidthPct(seg, pct(v, c.n));
      });
      const rest = Math.max(0, c.n - (c.t + c.w + c.q + c.p));
      setText(counts, rest > 0 ? `${fmtStates(c.t, c.w, c.q, c.p)} · ${fmtCount(rest)} idle/stopped` : fmtStates(c.t, c.w, c.q, c.p));
      bar.classList.toggle('track', c.n <= 0 || rest > 0);
      setText(profile, c.profile);
      setText(workers, c.workers);
      setText(playbook, c.playbook);
      tasks.update(c.tasks);
      setHidden(none, c.tasks.length > 0);
    },
  };
}
