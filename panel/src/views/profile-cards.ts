// The Network page's profile cards: one button per profile with its kind, what it lets through,
// who uses it and what it refused in the last hour. The pressed card is the profile shown below.
// Cards follow their profile by name; an update rewrites only the texts that changed.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { KIND_LABEL, blockedBadge, reach, usage } from '../network-model.ts';
import type { NetworkProfile } from '../types.ts';

export interface ProfileCardsView {
  readonly el: HTMLElement;
  /** `profiles: null` while loading. */
  update(profiles: readonly NetworkProfile[] | null, selected: string | null): void;
}

interface CardEls {
  readonly name: HTMLElement;
  readonly badge: HTMLElement;
  readonly kind: HTMLElement;
  readonly reach: HTMLElement;
  readonly usage: HTMLElement;
}

const SKELETON_CARDS = 4;

function skeletonCard(): HTMLElement {
  const line = (cls: string, text: string): HTMLElement => h('span', { class: cls }, h('span', { class: 'skel' }, text));
  return h(
    'div',
    { class: 'pcard' },
    line('pc-top', 'a-profile-name'),
    line('pc-kind', 'Allowlist'),
    line('pc-reach mono', '14 hosts'),
    line('pc-use', '4 clusters · 74 agents'),
  );
}

export function createProfileCards(onPick: (name: string) => void): ProfileCardsView {
  const parts = new WeakMap<HTMLButtonElement, CardEls>();
  let selected: string | null = null;
  const grid = h('div', { class: 'pcards' });
  const cards = new KeyedList<NetworkProfile, HTMLButtonElement>(grid, {
    key: (p) => p.name,
    create: (p) => {
      const name = h('strong', { class: 'mono' });
      const badge = h('span', { class: 'badge' });
      const kind = h('span', { class: 'pc-kind' });
      const reachEl = h('span', { class: 'pc-reach mono' });
      const usageEl = h('span', { class: 'pc-use' });
      const b = h('button', { class: 'pcard', type: 'button' }, h('span', { class: 'pc-top' }, name, badge), kind, reachEl, usageEl);
      b.addEventListener('click', () => {
        onPick(p.name);
      });
      parts.set(b, { name, badge, kind, reach: reachEl, usage: usageEl });
      return b;
    },
    update: (b, p) => {
      const e = parts.get(b);
      if (!e) return;
      const badge = blockedBadge(p);
      setText(e.name, p.name);
      setText(e.badge, badge.text);
      setAttr(e.badge, 'class', badge.cls);
      setText(e.kind, KIND_LABEL[p.kind]);
      setText(e.reach, reach(p));
      setText(e.usage, usage(p));
      setAttr(b, 'aria-pressed', p.name === selected ? 'true' : 'false');
    },
  });
  const skeleton = h('div', { class: 'pcards', 'aria-hidden': 'true' }, Array.from({ length: SKELETON_CARDS }, skeletonCard));
  const el = h('section', { class: 'pcards-sec', 'aria-label': 'Profiles' }, grid, skeleton);
  return {
    el,
    update(profiles, sel) {
      selected = sel;
      el.classList.toggle('busy', profiles === null);
      setAttr(el, 'aria-busy', profiles === null ? 'true' : null);
      setHidden(skeleton, profiles !== null);
      setHidden(grid, profiles === null);
      cards.update(profiles ?? []);
    },
  };
}
