import { afterEach, describe, expect, it } from 'vitest';
import { ApiError } from './api.ts';
import { createImprove } from './improve.ts';
import { IMPROVE, playbookText } from './test/demo-pages.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { ImprovePage } from './types.ts';

afterEach(() => {
  document.body.replaceChildren();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx: TestContext = testContext('/improve', over);
  const page = createImprove(ctx);
  document.body.replaceChildren(page.el);
  const button = (label: string, root: ParentNode = page.el): HTMLButtonElement =>
    must($$(root, 'button').find((b) => b.textContent === label && !isHidden(b)) as HTMLButtonElement | undefined, `button ${label}`);
  const show = (data: ImprovePage = IMPROVE): void => {
    page.update(appState({ improve: data }));
  };
  return { ctx, page, button, show };
}

const buildWeb = must(IMPROVE.playbooks.find((p) => p.name === 'build-web'));

describe('Playbooks page', () => {
  it('shows grey blocks while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    expect($(t.page.el, '.pb-vers').getAttribute('aria-busy')).toBe('true');
    expect(isHidden($(t.page.el, '.pb-textsec'))).toBe(true);
  });

  it('says what failed and retries', () => {
    const t = setup();
    t.page.update(appState({ improveError: 'Server error' }));
    expect(visibleText($(t.page.el, '.alert'))).toBe('Could not load the playbooks. Server error Retry');
    t.button('Retry', $(t.page.el, '.alert')).click();
    expect(t.ctx.retry).toHaveBeenCalled();
  });

  it('says when a text could not be loaded, and loads it again on Retry', async () => {
    const t = setup();
    let fail = true;
    t.ctx.api.playbookText.mockImplementation((name, hash) => {
      if (!fail || hash !== buildWeb.live) return Promise.resolve(playbookText(name, hash));
      fail = false;
      return Promise.reject(new ApiError('Not found', 404));
    });
    t.show();
    await flush();
    const sec = $(t.page.el, '.pb-textsec');
    expect(visibleText($(sec, '.empty'))).toMatch(/^Could not load build-web [0-9a-f]{8}: Not found$/);
    t.button('Retry', sec).click();
    await flush();
    expect($(sec, '.pb-text').textContent).toMatch(/^Build web pages/);
  });

  describe('playbooks', () => {
    it('shows the first playbook’s live version: its versions, its change and its text', async () => {
      const t = setup({ demo: true });
      t.show();
      const pills = $$(t.page.el, '.pb-pills .pill').filter((p) => !isHidden(p) && !p.classList.contains('skel'));
      expect(pills.map((p) => p.textContent)).toEqual(IMPROVE.playbooks.map((p) => p.name));
      expect(pills[0]?.getAttribute('aria-pressed')).toBe('true');
      expect($(t.page.el, '#pb-h').textContent).toBe('build-web');
      expect(visibleText($(t.page.el, '.pb-vers .ph .note'))).toBe('Used by Storefront, Control panel and Billing.');
      const rows = $$(t.page.el, '.pbv tbody tr');
      expect(rows.map((r) => visibleText(r.querySelector('th')))).toEqual(['v4 Live', 'v3', 'v2', 'v1']);
      expect(visibleText(rows[0])).toBe(`v4 Live ${buildWeb.live} 06:40 141 from andaime.toml, edited`);
      expect(visibleText(rows[3])).toContain('17 Dec, 20:00');
      expect(rows[0]?.classList.contains('is-sel')).toBe(true);
      await flush();
      expect(visibleText($(t.page.el, '.pb-vers h3'))).toBe('What v4 changed');
      expect(visibleText($(t.page.el, '.pb-vers .diff-sum'))).toBe('1 line added');
      expect(visibleText($(t.page.el, '#pbt-h'))).toBe('Text of v4');
      expect($(t.page.el, '.pb-text').textContent).toMatch(/^Build web pages for the hosting site/);
    });

    it('picks a version, keeping it in the address; the first one is all new', async () => {
      const t = setup();
      t.show();
      const first = must(buildWeb.versions.at(-1));
      t.button('v1').click();
      expect(t.ctx.setParam).toHaveBeenCalledWith('version', first.hash);
      expect(t.button('v1').getAttribute('aria-pressed')).toBe('true');
      await flush();
      expect(visibleText($(t.page.el, '.pb-vers .diff-sum'))).toBe('First version: 5 lines');
      expect(isHidden($(t.page.el, '.pb-textsec .badge'))).toBe(true);
    });

    it('picks another playbook, forgetting the version', async () => {
      const t = setup({ search: `playbook=build-web&version=${must(buildWeb.versions[1]).hash}` });
      t.show();
      expect(visibleText($(t.page.el, '.pb-vers h3'))).toBe('What v3 changed');
      must($$(t.page.el, '.pb-pills .pill').find((p) => p.textContent === 'audit')).click();
      expect(t.ctx.setParam).toHaveBeenCalledWith('playbook', 'audit');
      expect(t.ctx.setParam).toHaveBeenCalledWith('version', null);
      expect($(t.page.el, '#pb-h').textContent).toBe('audit');
      expect($$(t.page.el, '.pbv tbody tr')).toHaveLength(2);
      await flush();
      expect(visibleText($(t.page.el, '.pb-vers .diff-sum'))).toBe('1 line added');
    });

    it('says how playbooks come when there are none', () => {
      const t = setup();
      t.show({ playbooks: [] });
      expect(isHidden($(t.page.el, '.pb-vers'))).toBe(true);
      expect(visibleText($(t.page.el, '.pb-row > .empty'))).toMatch(/^No playbooks yet/);
    });
  });
});
