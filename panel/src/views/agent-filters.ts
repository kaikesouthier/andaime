// The Agents page's filter pills, with live counts, and the search box.

import { KeyedList, h, setAttr, setText } from '../dom.ts';
import { fmtCount } from '../format.ts';
import type { AgentFilter, FilterPill } from '../agent-model.ts';

export interface AgentFiltersView {
  readonly el: HTMLElement;
  update(pills: readonly FilterPill[], on: AgentFilter, loading: boolean): void;
}

export function createAgentFilters(onFilter: (f: AgentFilter) => void, onSearch: (q: string) => void): AgentFiltersView {
  const counts = new WeakMap<HTMLButtonElement, { readonly label: Text; readonly n: HTMLSpanElement }>();
  let pressed: AgentFilter = 'all';
  const group = h('div', { class: 'pills', role: 'group', 'aria-label': 'Show agents' });
  const pills = new KeyedList<FilterPill, HTMLButtonElement>(group, {
    key: (p) => p.id,
    create: (p) => {
      const label = document.createTextNode('');
      const n = h('span', { class: 'mono pill-n skel' });
      const b = h('button', { class: 'pill', type: 'button' }, label, ' ', n);
      b.addEventListener('click', () => {
        onFilter(p.id);
      });
      counts.set(b, { label, n });
      return b;
    },
    update: (b, p) => {
      const e = counts.get(b);
      if (!e) return;
      setText(e.label, p.label);
      setText(e.n, fmtCount(p.n));
      setAttr(b, 'aria-pressed', p.id === pressed ? 'true' : 'false');
    },
  });
  const input = h('input', {
    class: 'inp search-inp',
    type: 'search',
    placeholder: 'agent, task or worker',
    autocomplete: 'off',
    spellcheck: 'false',
  });
  input.addEventListener('input', () => {
    onSearch(input.value);
  });
  const el = h('div', { class: 'filters' }, group, h('label', { class: 'search' }, 'Search', input));
  return {
    el,
    update(list, on, loading) {
      el.classList.toggle('busy', loading);
      pressed = on;
      pills.update(list);
    },
  };
}
