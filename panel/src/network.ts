// The Network page: the profiles as cards, the picked one in detail, the requests refused in the
// last hour, and which cluster uses which profile. The data is the controller's
// (`GET /api/network`, then live `network` pushes); the picked profile is in the address
// (`?profile=builders-allowlist`), so a reload keeps it.
//
// The page only shows: profiles, and which cluster uses which, are set in andaime.toml.

import { h } from './dom.ts';
import { plural } from './format.ts';
import { blockedSentence, howToAllow, networkLead, shownProfile, target } from './network-model.ts';
import { clockSecs } from './moment.ts';
import type { Page, PageContext } from './page.ts';
import type { AppState } from './store.ts';
import type { BlockedRequest, NetworkPage } from './types.ts';
import { createErrorBanner } from './views/banners.ts';
import { createListbox } from './views/listbox.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createProfileCards } from './views/profile-cards.ts';
import { createProfileDetail } from './views/profile-detail.ts';
import type { ProfileDetailState } from './views/profile-detail.ts';
import { createProfileMatrix } from './views/profile-matrix.ts';

/** Row height of the blocked requests: two lines. */
export const BLOCKED_ROW_H = 56;

export function createNetwork(ctx: PageContext): Page {
  let page: NetworkPage | null = null;
  let error: string | null = null;
  let wanted = ctx.params.get('profile');

  const header = createLeadHeader('Network', ctx.demo);
  const errorBanner = createErrorBanner('Could not load the network profiles.', ctx.retry);

  const pickProfile = (name: string): void => {
    wanted = name;
    ctx.setParam('profile', name);
    render();
  };
  const cards = createProfileCards(pickProfile);
  const detail = createProfileDetail();

  const utc = ctx.demo;
  const blockedCount = h('span', { class: 'note' });
  const blocked = createListbox<BlockedRequest>({
    label: 'Blocked requests, newest first',
    idPrefix: 'blk',
    className: 'blk',
    rowHeight: BLOCKED_ROW_H,
    heads: [],
    cells: [
      { cls: 'c-host mono', text: target },
      { cls: 'c-time mono', text: (b) => clockSecs(b.at, utc) },
      { cls: 'c-who', text: (b) => `${b.agent} · ${b.profile}` },
    ],
    key: (b) => b.id,
    rowLabel: (b) => blockedSentence(b, utc),
    onPick: (b) => {
      if (page) ctx.toast(howToAllow(b, page.profiles.find((x) => x.name === b.profile)?.kind ?? null));
    },
    skeleton: ['api.example.com:443', '00:00:00', 'builder-00 · a-profile'],
  });
  const blockedHint = h('p', { class: 'note' }, 'Pick a request to read how to let its host through.');
  const blockedSec = h(
    'section',
    { class: 'panel blk-sec', 'aria-labelledby': 'blk-h' },
    h('div', { class: 'ph wrap' }, h('h2', { id: 'blk-h' }, 'Blocked requests'), blockedCount),
    blocked.el,
    blockedHint,
  );

  const matrix = createProfileMatrix();

  const el = h(
    'div',
    { class: 'page page-network' },
    header.el,
    errorBanner.el,
    cards.el,
    h('div', { class: 'row' }, detail.el, blockedSec),
    matrix.el,
  );

  function render(): void {
    const p = page;
    errorBanner.update(error);
    header.setLead(p ? networkLead(p) : '', p === null);
    const shown = p ? shownProfile(p, wanted) : null;
    cards.update(p?.profiles ?? null, shown?.name ?? null);
    const d: ProfileDetailState =
      p === null
        ? { kind: 'loading' }
        : shown === null
          ? { kind: 'empty' }
          : { kind: 'ok', profile: shown, clusters: p.clusters, alwaysBlocked: p.always_blocked };
    detail.update(d);
    blocked.update(
      p?.blocked ?? null,
      p?.enforced === false
        ? 'Nothing is blocked or counted while the profiles are not enforced.'
        : 'Nothing was blocked in the last hour.',
    );
    blockedCount.textContent = p ? `${plural(p.blocked.length, 'request')} in the last hour` : '';
    blockedHint.hidden = p === null || p.blocked.length === 0;
    matrix.update(p?.clusters ?? null, p?.profiles.map((x) => x.name) ?? []);
  }

  // The loading state, until the first update brings data.
  render();

  return {
    el,
    heading: header.heading,
    update(state: AppState) {
      if (state.network === page && state.networkError === error) return;
      page = state.network;
      error = state.networkError;
      render();
    },
    destroy() {
      blocked.destroy();
    },
  };
}
