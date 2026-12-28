import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEMO_OFF } from './actions.ts';
import { ApiError } from './api.ts';
import { TOKEN_ROW_H, createSettings } from './settings.ts';
import { SETTINGS } from './test/demo-pages.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO } from './test/fixtures.ts';
import { $, $$, appState, flush, isHidden, must, testContext, visibleText } from './test/page.ts';
import type { TestContext } from './test/page.ts';
import type { SettingsPage } from './types.ts';

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

function setup(over: Parameters<typeof testContext>[1] = {}) {
  const ctx: TestContext = testContext('/settings', over);
  const page = createSettings(ctx);
  document.body.replaceChildren(page.el);
  const box = $(page.el, '.toks .lbox');
  Object.defineProperty(box, 'clientHeight', { configurable: true, value: 8 * TOKEN_ROW_H });
  const button = (label: string, root: ParentNode = page.el): HTMLButtonElement =>
    must($$(root, 'button').find((b) => b.textContent === label && !isHidden(b)) as HTMLButtonElement | undefined, `button ${label}`);
  const show = (data: SettingsPage = SETTINGS): void => {
    page.update(appState({ settings: data, overview: DEMO }));
  };
  const submit = (d: HTMLDialogElement): void => {
    $(d, 'form').dispatchEvent(new Event('submit', { cancelable: true }));
  };
  const input = (d: HTMLElement, label: string): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement => {
    const l = must($$(d, 'label').find((x) => x.textContent === label), `label ${label}`);
    return must(document.getElementById(l.getAttribute('for') ?? '')) as HTMLInputElement;
  };
  return { ctx, page, box, button, show, submit, input };
}

describe('Settings page', () => {
  it('shows grey blocks while loading', () => {
    const t = setup();
    t.page.update(appState());
    expect($(t.page.el, '.hdr').classList.contains('busy')).toBe(true);
    for (const sel of ['.set-run', '.set-budget', '.set-roles', '.set-search', '.toks']) expect($(t.page.el, sel).getAttribute('aria-busy')).toBe('true');
    expect($(t.page.el, '.set-owner').classList.contains('busy')).toBe(true);
    expect(isHidden(t.button('Sign out'))).toBe(false);
  });

  it('says what failed and retries', () => {
    const t = setup();
    t.page.update(appState({ settingsError: 'Bad answer' }));
    expect(visibleText($(t.page.el, '.alert'))).toBe('Could not load the settings. Bad answer Retry');
    t.button('Retry', $(t.page.el, '.alert')).click();
    expect(t.ctx.retry).toHaveBeenCalled();
  });

  it('shows the run, the budget, the models and the owner', () => {
    const t = setup();
    t.show();
    const run = $(t.page.el, '.set-run');
    expect(visibleText($(run, 'dl'))).toMatch(/^Project hostforge Goal A full web hosting company site.* Done-test pnpm e2e$/);
    expect($$(run, 'tbody tr').map((r) => visibleText(r))).toEqual([
      'Build pnpm build 600 s',
      'Unit pnpm test --run 900 s',
      'End to end pnpm e2e --affected 1,800 s',
      'Contract pnpm contract:check 600 s',
    ]);
    const budget = $(t.page.el, '.set-budget .budget');
    expect(visibleText(budget)).toBe('deepseek Under target $4.12 of $5.00 today Target $5.00 · cap $20.00 · balance $37.50');
    expect($(budget, '.bg-fill').style.width).toBe('20.6%');
    expect($(budget, '.bg-target').style.insetInlineStart).toBe('25%');
    expect($(budget, '.bg-bar').getAttribute('aria-label')).toBe('deepseek: $4.12 of $5.00 today, Target $5.00 · cap $20.00 · balance $37.50');
    expect($$(t.page.el, '.roles tbody tr').map((r) => visibleText(r))).toEqual([
      'Overseer Looks over the whole run, and steps in when something is stuck. deepseek · deepseek-v4-pro — —',
      'Masters Plan each cluster’s tasks and review its merges. deepseek · deepseek-v4-pro driftwood · qwen-3.8-max —',
      'Watchdog Watches the agents and pauses one that loops. deepseek · deepseek-flash — —',
      'Workers The agents that build: most of the calls. driftwood · qwen-3.8-max — deepseek · deepseek-v4-pro',
    ]);
    expect($$(t.page.el, '.set-run button, .set-budget button, .set-roles button')).toEqual([]);
    expect(visibleText($(t.page.el, '.set-owner .pd-text'))).toBe('Signed in as owner · token.');
    t.button('Sign out').click();
    expect(t.ctx.signOut).toHaveBeenCalled();
  });

  it('shows the web browsing proxy without credentials and badges it as configured', () => {
    const t = setup();
    t.show();
    const web = $(t.page.el, '.set-web');
    expect(visibleText(web)).toContain('proxy.example.net:8080 · 600s sticky sessions · from WEB_PROXY_URL');
    expect(visibleText($(web, '.badge'))).toBe('Configured');
    expect($(web, '.badge').className).toBe('badge b-thinking');
    t.show({ ...SETTINGS, web_proxy: { configured: false, host: null, port: null, env: 'WEB_PROXY_URL', session_ttl_secs: 600 } });
    expect(visibleText($(web, '.badge'))).toBe('Not configured');
    expect($(web, '.badge').className).toBe('badge');
  });

  it('shows the web search backends and says when none is set', () => {
    const t = setup();
    t.show();
    const search = $(t.page.el, '.set-search');
    expect(visibleText($(search, 'dl'))).toBe('Asked first search.example, OWN_SEARCH_KEY (set) SearXNG searx.example API key SEARXNG_API_KEY (set) Brave Search Not configured');
    expect(visibleText(search)).toContain('Keys come from the controller’s environment, never from andaime.toml.');
    t.show({ ...SETTINGS, search: { first_host: '', first_api_key_env: null, first_api_key_set: false, searxng_host: '', searxng_api_key_env: null, searxng_api_key_set: false, brave_configured: true } });
    expect(visibleText($(search, 'dl'))).toBe('Asked first Not configured SearXNG Not configured API key No API key Brave Search Configured');
  });

  it('says what an empty run, budget and token list mean', () => {
    const t = setup();
    t.show({ ...SETTINGS, run: { ...SETTINGS.run, done_test: null, checks: [] }, budget: [], tokens: [] });
    expect(visibleText($(t.page.el, '.set-run dl'))).toContain('None: the masters decide when the run is done.');
    expect(visibleText($(t.page.el, '.set-run'))).toContain('No checks');
    expect(visibleText($(t.page.el, '.set-budget'))).toContain('No budget set');
    expect(visibleText($(t.page.el, '.lbox-empty'))).toBe('No tokens yet. Make one to enroll a worker.');
  });

  it('says that a project has no brief, in place of its goal and checks', () => {
    const t = setup();
    t.show({ ...SETTINGS, run: { ...SETTINGS.run, goal: '', done_test: null, checks: [] } });
    const shown = (sel: string): boolean => $(t.page.el, sel).closest('[hidden]') === null;
    expect(visibleText($(t.page.el, '.set-run'))).toContain('This project has no brief yet.');
    expect(['.set-run dl', '.set-budget', '.set-roles', '.set-search'].map(shown)).toEqual([false, true, true, true]);
    t.show();
    expect(visibleText($(t.page.el, '.set-run'))).not.toContain('no brief yet');
    expect(['.set-run dl', '.set-budget', '.set-roles'].map(shown)).toEqual([true, true, true]);
  });

  it('keeps its rows when new data comes, patching what changed', () => {
    const t = setup();
    t.show();
    const role = must($$(t.page.el, '.roles tbody tr')[0]);
    const check = must($$(t.page.el, '.set-run tbody tr')[1]);
    t.show({
      ...SETTINGS,
      run: { ...SETTINGS.run, checks: SETTINGS.run.checks.map((c) => (c.name === 'Unit' ? { ...c, timeout_secs: 60 } : c)) },
      budget: SETTINGS.budget.map((b) => ({ ...b, dollars: 19, state: 'warn' as const })),
    });
    expect(must($$(t.page.el, '.roles tbody tr')[0])).toBe(role);
    expect(must($$(t.page.el, '.set-run tbody tr')[1])).toBe(check);
    expect(visibleText(check)).toBe('Unit pnpm test --run 60 s');
    expect(visibleText($(t.page.el, '.set-budget .badge'))).toBe('Over target');
    expect($(t.page.el, '.bg-fill').className).toBe('bg-fill bg-warn');
  });

  describe('enrollment tokens', () => {
    it('list newest first in the demo, read at the sample run’s moment', () => {
      const t = setup({ demo: true });
      t.show();
      const first = $(t.box, '#tok-01kcr8g4m2pq7v3x9t5b6n1yza');
      expect(visibleText(first)).toBe('compose-lab Active 2 of 5 uses Expires in 7 days');
      expect(first.getAttribute('aria-label')).toBe('compose-lab: Active, 2 of 5 uses, expires in 7 days, made 12:30');
      expect(visibleText($(t.box, '#tok-01kch2q8r5t1y4u7i0o3p6a9sf'))).toBe('laptop test Revoked 0 of 1 use Expired 2 days ago');
      expect(visibleText($(t.box, '#tok-01kckh5v2n9c4x7z1a8s3d6fgd'))).toMatch(/^No label \(01kckh5v\) Expired/);
    });

    it('make a token after checking the fields, then show it once with Copy', async () => {
      const t = setup();
      t.show();
      const writeText = vi.fn(() => Promise.resolve());
      vi.stubGlobal('navigator', { userAgent: navigator.userAgent, clipboard: { writeText } });
      const newToken = t.button('New token');
      newToken.focus();
      newToken.click();
      const d = openDialogEl();
      t.input(d, 'Label').value = 'x'.repeat(65);
      t.input(d, 'Uses').value = '0';
      t.input(d, 'Valid for, hours').value = '9000';
      t.submit(d);
      await flush();
      expect(visibleText($(d, '.dlg-err'))).toBe('3 fields need a change.');
      expect(t.ctx.api.createEnrollToken).not.toHaveBeenCalled();
      t.input(d, 'Label').value = ' rack-3 ';
      t.input(d, 'Uses').value = '2';
      t.input(d, 'Valid for, hours').value = '0.5';
      t.submit(d);
      await flush();
      expect(t.ctx.api.createEnrollToken).toHaveBeenCalledWith({ label: 'rack-3', uses: 2, ttl_hours: 0.5 });
      expect(d.isConnected).toBe(false);
      const shown = openDialogEl();
      expect(visibleText($(shown, 'h2'))).toBe('Token new');
      expect((t.input(shown, 'Token') as HTMLTextAreaElement).value).toBe('andaime-enroll-v1.0123456789abcdef');
      expect((t.input(shown, 'Token') as HTMLTextAreaElement).readOnly).toBe(true);
      t.button('Copy', shown).click();
      await flush();
      expect(writeText).toHaveBeenCalledWith('andaime-enroll-v1.0123456789abcdef');
      expect(t.ctx.toast).toHaveBeenLastCalledWith('Copied the token.');
      t.submit(shown);
      await flush();
      expect(document.querySelector('dialog[open]')).toBeNull();
      expect(document.activeElement).toBe(newToken);
    });

    it('say how to copy where the page may not', async () => {
      const t = setup();
      t.show();
      // An object without `clipboard`, as a page served over plain HTTP sees it.
      vi.stubGlobal('navigator', { userAgent: navigator.userAgent });
      t.button('New token').click();
      t.submit(openDialogEl());
      await flush();
      const shown = openDialogEl();
      t.button('Copy', shown).click();
      await flush();
      expect(visibleText($(shown, '.dlg-err'))).toMatch(/the token is selected, copy it with Ctrl\+C\.$/);
    });

    it('make nothing in the demo', async () => {
      const t = setup({ demo: true });
      t.show();
      t.button('New token').click();
      t.submit(openDialogEl());
      await flush();
      expect(t.ctx.api.createEnrollToken).not.toHaveBeenCalled();
      expect(t.ctx.toast).toHaveBeenLastCalledWith(DEMO_OFF);
      expect(document.querySelector('dialog[open]')).toBeNull();
    });

    it('revoke an active token from its row', async () => {
      const t = setup();
      t.show();
      t.box.dispatchEvent(new FocusEvent('focus'));
      t.box.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', cancelable: true }));
      const d = openDialogEl();
      expect(visibleText($(d, 'h2'))).toBe('Token compose-lab');
      expect(visibleText($(d, 'dl'))).toContain('Id 01kcr8g4m2pq7v3x9t5b6n1yza');
      t.ctx.api.revokeEnrollToken.mockRejectedValueOnce(new ApiError('No such token.', 404));
      t.submit(d);
      await flush();
      expect(visibleText($(d, '.dlg-err'))).toBe('No such token.');
      t.submit(d);
      await flush();
      expect(t.ctx.api.revokeEnrollToken).toHaveBeenLastCalledWith('01kcr8g4m2pq7v3x9t5b6n1yza');
      expect(t.ctx.toast).toHaveBeenLastCalledWith('Revoked compose-lab.');
    });

    it('offer a new token like one that can no longer enroll', () => {
      const t = setup({ demo: true });
      t.show();
      $(t.box, '#tok-01kcf0b3n6m9k2j5h8g1f4d7sg').click();
      const d = openDialogEl();
      expect($$(d, 'button').map((b) => b.textContent)).toEqual(['Cancel', 'New token like it']);
      expect(visibleText($(d, 'dl'))).toContain('State Used up');
      t.submit(d);
      return flush().then(() => {
        const next = openDialogEl();
        expect(visibleText($(next, 'h2'))).toBe('New enrollment token');
        expect(t.input(next, 'Label').value).toBe('first workers');
        expect(t.input(next, 'Uses').value).toBe('6');
      });
    });
  });
});
