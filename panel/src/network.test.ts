import { afterEach, describe, expect, it } from 'vitest';
import { BLOCKED_ROW_H, createNetwork } from './network.ts';
import { NETWORK } from './test/demo-pages.ts';
import { $, $$, appState, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { NetworkPage } from './types.ts';

afterEach(() => {
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx: TestContext = testContext('/network', over);
  const page = createNetwork(ctx);
  document.body.replaceChildren(page.el);
  // jsdom does no layout: give the blocked list a height, so it renders rows.
  const box = $(page.el, '.blk .lbox');
  Object.defineProperty(box, 'clientHeight', { configurable: true, value: 8 * BLOCKED_ROW_H });
  const button = (label: string, root: ParentNode = page.el): HTMLButtonElement =>
    must($$(root, 'button').find((b) => b.textContent === label) as HTMLButtonElement | undefined, `button ${label}`);
  const card = (name: string): HTMLElement => must($$(page.el, '.pcard').find((c) => c.querySelector('strong')?.textContent === name), `card ${name}`);
  const show = (data: NetworkPage = NETWORK): void => {
    page.update(appState({ network: data }));
  };
  return { ctx, page, box, button, card, show };
}

describe('Network page', () => {
  it('shows grey blocks in the page’s layout while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect($(t.page.el, '.pcards-sec').getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.pdetail').getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.mx-sec').getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.blk').getAttribute('aria-busy')).toBe('true');
    expect($$(t.page.el, '.pcard').filter((c) => !isHidden(c))).toHaveLength(4);
  });

  it('says what failed and retries', () => {
    const t = setup();
    t.page.update(appState({ networkError: 'The controller is unreachable.' }));
    const alert = $(t.page.el, '.alert');
    expect(isHidden(alert)).toBe(false);
    expect(visibleText(alert)).toBe('Could not load the network profiles. The controller is unreachable. Retry');
    t.button('Retry', alert).click();
    expect(t.ctx.retry).toHaveBeenCalled();
    t.show();
    expect(isHidden(alert)).toBe(true);
  });

  it('shows the profiles as cards, the first one in detail', () => {
    const t = setup();
    t.show();
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/^Profiles decide what agents may reach/);
    const cards = $$(t.page.el, '.pcard').filter((c) => !isHidden(c));
    expect(cards.map((c) => c.getAttribute('aria-pressed'))).toEqual(['true', 'false', 'false', 'false', 'false']);
    expect(visibleText(t.card('builders-allowlist'))).toBe('builders-allowlist 24 blocked Allowlist 14 hosts 4 clusters · 74 agents');
    expect(visibleText(t.card('direct'))).toBe('direct Nothing blocked Direct any host No cluster uses it');
    expect($(t.page.el, '#pd-h').textContent).toBe('research-pool');
  });

  it('picks a profile from its card and keeps it in the address', () => {
    const t = setup();
    t.show();
    t.card('builders-allowlist').click();
    expect(t.ctx.setParam).toHaveBeenCalledWith('profile', 'builders-allowlist');
    expect(t.card('builders-allowlist').getAttribute('aria-pressed')).toBe('true');
    expect(t.card('research-pool').getAttribute('aria-pressed')).toBe('false');
    const detail = $(t.page.el, '.pdetail');
    expect($(detail, '#pd-h').textContent).toBe('builders-allowlist');
    expect($$(detail, '.hosts li')).toHaveLength(14);
    expect(visibleText(detail)).toContain('Storefront, Control panel, Billing and Architecture: 74 agents.');
    expect(visibleText(detail)).toContain('24 blocked in the last hour.');
    expect(visibleText(detail)).toContain('Always blocked, in every profile');
  });

  it('opens the profile the address names', () => {
    const t = setup({ search: 'profile=offline' });
    t.show();
    const detail = $(t.page.el, '.pdetail');
    expect($(detail, '#pd-h').textContent).toBe('offline');
    expect(visibleText(detail)).toContain('loopback only');
    expect(isHidden($(detail, '.hosts'))).toBe(true);
    expect(visibleText(detail)).toContain('Audit: 18 agents.');
  });

  it('keeps its elements when new data comes, patching what changed', () => {
    const t = setup();
    t.show();
    const card = t.card('offline');
    const row = $(t.page.el, '#blk-blk-0036');
    t.show({ ...NETWORK, profiles: NETWORK.profiles.map((p) => (p.name === 'offline' ? { ...p, blocked_hour: 9 } : p)) });
    expect(t.card('offline')).toBe(card);
    expect(visibleText(card)).toContain('9 blocked');
    expect($(t.page.el, '#blk-blk-0036')).toBe(row);
  });

  it('says when the profiles are not enforced', () => {
    const t = setup();
    t.show({ ...NETWORK, enforced: false, blocked: [], profiles: NETWORK.profiles.map((p) => ({ ...p, blocked_hour: null })) });
    expect(visibleText($(t.page.el, '.lead'))).toMatch(/They are not enforced now, because sandboxes are off/);
    expect(visibleText(t.card('offline'))).toContain('Not enforced');
    expect(visibleText($(t.page.el, '.lbox-empty'))).toBe('Nothing is blocked or counted while the profiles are not enforced.');
  });

  it('says how profiles come when there are none', () => {
    const t = setup();
    t.show({ ...NETWORK, profiles: [], clusters: [], blocked: [] });
    expect(visibleText($(t.page.el, '.pdetail'))).toMatch(/^No profiles yet/);
    expect(visibleText($(t.page.el, '.mx-sec'))).toContain('No clusters.');
  });

  it('marks each cluster’s profile, in words too', () => {
    const t = setup();
    t.show();
    const rows = $$(t.page.el, '.mx tbody tr');
    expect(rows).toHaveLength(9);
    expect(visibleText(must(rows[1]).querySelector('th'))).toBe('Storefront 26 agents');
    expect($$(t.page.el, '.mx thead th').map((th) => th.textContent)).toEqual(['Cluster', 'research-pool', 'builders-allowlist', 'wg-staging', 'offline', 'direct']);
    const used = (row: HTMLElement | undefined): string[] => $$(must(row), 'td').map((td) => visibleText(td));
    expect(used(rows[1])).toEqual(['', 'Used', '', '', '']);
    t.show({ ...NETWORK, clusters: NETWORK.clusters.map((c) => (c.id === 'store' ? { ...c, profile: 'offline' } : c)) });
    expect($$(t.page.el, '.mx tbody tr')[1]).toBe(rows[1]);
    expect(used(rows[1])).toEqual(['', '', '', 'Used', '']);
    expect(visibleText($(t.page.el, '.mx-sec > .note'))).toMatch(/network_profile in andaime\.toml/);
  });

  describe('blocked requests', () => {
    it('lists the last hour’s, newest first, each read as a sentence', () => {
      const t = setup({ demo: true });
      t.show();
      expect(visibleText($(t.page.el, '.blk-sec .ph'))).toBe('Blocked requests 36 requests in the last hour');
      const first = $(t.box, '#blk-blk-0036');
      expect(first.getAttribute('aria-label')).toBe('14:41:07: builder-17 to api.stripe.com:443, refused by builders-allowlist');
      expect(visibleText(first)).toBe('api.stripe.com:443 14:41:07 builder-17 · builders-allowlist');
      expect(isHidden($(t.page.el, '.blk-sec > .note'))).toBe(false);
    });

    it('says how to let a refused host through', () => {
      const t = setup();
      t.show();
      t.box.dispatchEvent(new FocusEvent('focus'));
      t.box.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', cancelable: true }));
      expect(t.ctx.toast).toHaveBeenLastCalledWith('To let builder-17 reach api.stripe.com, add it to the hosts of builders-allowlist in andaime.toml, then restart the controller.');
    });

    it('explains a request no host list can open', () => {
      const t = setup();
      t.show();
      // The third is an auditor's, refused by the offline profile.
      $(t.box, '#blk-blk-0034').click();
      expect(t.ctx.toast).toHaveBeenLastCalledWith(
        'offline lets no host through. To let auditor-03 reach pypi.org, give its cluster another profile.',
      );
      t.show({ ...NETWORK, blocked: [{ ...must(NETWORK.blocked[0]), profile: 'research-pool' }] });
      $(t.box, '#blk-blk-0036').click();
      expect(t.ctx.toast).toHaveBeenLastCalledWith('api.stripe.com is on the always-blocked list, which no profile can open.');
    });
  });
});
