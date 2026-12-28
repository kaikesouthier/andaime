// The profile shown on the Network page: its kind and what that means, its allowed hosts, who
// uses it, what it refused in the last hour, and what every profile blocks. Built once; an update
// rewrites only what changed. While the page loads, the same layout shows grey blocks.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { plural } from '../format.ts';
import { KIND_LABEL, KIND_TEXT, blockedLine } from '../network-model.ts';
import type { NetworkCluster, NetworkProfile } from '../types.ts';

export type ProfileDetailState =
  | { readonly kind: 'loading' }
  | { readonly kind: 'empty' }
  | {
      readonly kind: 'ok';
      readonly profile: NetworkProfile;
      readonly clusters: readonly NetworkCluster[];
      readonly alwaysBlocked: readonly string[];
    };

export interface ProfileDetailView {
  readonly el: HTMLElement;
  update(s: ProfileDetailState): void;
}

/** "Storefront, Control panel and Billing" */
export function names(list: readonly string[]): string {
  if (list.length <= 1) return list.join('');
  return `${list.slice(0, -1).join(', ')} and ${list.at(-1) ?? ''}`;
}

export function createProfileDetail(): ProfileDetailView {
  const name = h('h2', { class: 'mono', id: 'pd-h' }, h('span', { class: 'skel' }, 'a-profile-name'));
  const nameText = name.firstElementChild ?? name;
  const meta = h('p', { class: 'pd-meta' }, h('span', { class: 'skel' }, 'Allowlist · package registries and git only'));
  const metaText = meta.firstElementChild ?? meta;
  const kindText = h('p', { class: 'pd-text' }, h('span', { class: 'skel' }, 'What the profile lets agents reach, in a sentence about this long.'));
  const kindTextEl = kindText.firstElementChild ?? kindText;

  const hostsList = h('ul', { class: 'hosts', 'aria-label': 'Allowed hosts' });
  const hosts = new KeyedList<string, HTMLLIElement>(hostsList, {
    key: (host) => host,
    create: (host) => h('li', { class: 'mono' }, host),
    update: () => undefined,
  });
  const noHosts = h('p', { class: 'empty' }, 'No hosts yet: this profile lets nothing through.');
  const hostsSec = h('div', { class: 'pd-sec' }, h('h3', null, 'Allowed hosts'), hostsList, noHosts);

  const usedBy = h('p', { class: 'pd-text' });
  const blocked = h('p', { class: 'pd-text' });
  const always = h('ul', { class: 'always' });
  const alwaysItems = new KeyedList<string, HTMLLIElement>(always, {
    key: (t) => t,
    create: (t) => h('li', null, t),
    update: () => undefined,
  });
  const alwaysEl = h('div', { class: 'always-box' }, h('strong', null, 'Always blocked, in every profile'), always);

  const body = h(
    'div',
    { class: 'pd-body' },
    h('div', { class: 'pd-head' }, h('div', { class: 'pd-title' }, name, meta)),
    kindText,
    hostsSec,
    h('div', { class: 'pd-sec' }, h('h3', null, 'Used by'), usedBy),
    h('div', { class: 'pd-sec' }, h('h3', null, 'Last hour'), blocked),
    alwaysEl,
  );
  const empty = h(
    'p',
    { class: 'empty' },
    'No profiles yet. Each cluster names its profile in andaime.toml (network_profile); the profiles show here once a cluster is set.',
  );
  const el = h('section', { class: 'panel pdetail', 'aria-labelledby': 'pd-h' }, body, empty);

  return {
    el,
    update(s) {
      const loading = s.kind === 'loading';
      el.classList.toggle('busy', loading);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      setHidden(body, s.kind === 'empty');
      setHidden(empty, s.kind !== 'empty');
      setAttr(el, 'aria-labelledby', s.kind === 'empty' ? null : 'pd-h');
      setAttr(el, 'aria-label', s.kind === 'empty' ? 'Profile' : null);
      if (s.kind !== 'ok') {
        setHidden(alwaysEl, true);
        return;
      }
      const p = s.profile;
      setText(nameText, p.name);
      setText(metaText, [KIND_LABEL[p.kind], p.description].filter((x) => x !== '').join(' · '));
      setText(kindTextEl, KIND_TEXT[p.kind]);
      const allow = p.kind === 'allowlist';
      setHidden(hostsSec, !allow);
      hosts.update(allow ? p.hosts : []);
      setHidden(hostsList, p.hosts.length === 0);
      setHidden(noHosts, p.hosts.length > 0);
      const users = s.clusters.filter((c) => p.clusters.includes(c.id)).map((c) => c.name);
      setText(usedBy, users.length === 0 ? 'No cluster uses it.' : `${names(users)}: ${plural(p.agents, 'agent')}.`);
      setText(blocked, blockedLine(p));
      setHidden(alwaysEl, s.alwaysBlocked.length === 0);
      alwaysItems.update(s.alwaysBlocked);
    },
  };
}
