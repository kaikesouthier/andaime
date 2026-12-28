// The Providers and limits page: each provider account's limits and what binds it now, the lanes
// and who calls which model, the day's spend, the bad turns and how they are recovered, and the
// oversight tiers. The data is `GET /api/providers`, then live `providers` pushes; the picked
// account is in the address (`?account=driftwood`), so a reload keeps it.

import { h, setHidden, setText } from './dom.ts';
import { DEMO_NOW, fmtDate } from './format.ts';
import type { Page, PageContext } from './page.ts';
import { defaultAccount, providersLead, spendBanner } from './provider-model.ts';
import type { AppState } from './store.ts';
import { createErrorBanner } from './views/banners.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createAccountCards, createAccountSettings } from './views/provider-account.ts';
import { createBadTurns, createLanes, createOversight, createSpend } from './views/provider-sections.ts';

export function createProviders(ctx: PageContext): Page {
  let state: AppState | null = null;
  let selected = ctx.params.get('account');
  const now = (): number => (ctx.demo ? DEMO_NOW : ctx.now());

  const header = createLeadHeader('Providers and limits', ctx.demo);
  const errorBanner = createErrorBanner('Could not load the providers.', ctx.retry);
  const spendTitle = h('strong');
  const spendDetail = h('span');
  const spendAlert = h('div', { class: 'banner', role: 'status' }, spendTitle, spendDetail);
  setHidden(spendAlert, true);

  const cards = createAccountCards((id) => {
    selected = id;
    ctx.setParam('account', id);
    render();
  });
  const settings = createAccountSettings();
  const lanes = createLanes(ctx.demo);
  const spend = createSpend(() => {
    const at = new Date(now());
    return (t) => fmtDate(t, at, ctx.demo);
  });
  const bad = createBadTurns();
  const oversight = createOversight();

  const el = h(
    'div',
    { class: 'page page-providers' },
    header.el,
    errorBanner.el,
    spendAlert,
    cards.el,
    h('div', { class: 'row' }, settings.el, h('div', { class: 'fl-col' }, lanes.el, spend.el)),
    bad.el,
    oversight.el,
  );

  function render(): void {
    if (!state) return;
    const page = state.providers;
    if (page) {
      if (selected === null) {
        // The default account is shown without writing it in the address.
        selected = defaultAccount(page.accounts);
      } else if (!page.accounts.some((a) => a.id === selected)) {
        // A `?account=` that is no longer on the page falls back to the default account, and
        // the address follows it.
        selected = defaultAccount(page.accounts);
        ctx.setParam('account', selected);
      }
    }
    errorBanner.update(state.providersError);
    header.setLead(page ? providersLead(page) : '', page === null);
    const alert = page ? spendBanner(page.spend) : null;
    setHidden(spendAlert, alert === null);
    if (alert) {
      setText(spendTitle, alert.title);
      setText(spendDetail, alert.detail);
    }
    cards.update(page, selected);
    settings.update(page, page?.accounts.find((a) => a.id === selected) ?? null);
    lanes.update(page);
    spend.update(page);
    bad.update(page);
    oversight.update(page);
  }

  return {
    el,
    heading: header.heading,
    update(next) {
      // The overview's pushes change nothing here.
      const same = next.providers === state?.providers && next.providersError === state.providersError;
      state = next;
      if (!same) render();
    },
    destroy() {
      // Nothing to release: no timers or observers.
    },
  };
}
