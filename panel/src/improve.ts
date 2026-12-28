// The Playbooks page: every cluster's playbook, with its versions by content hash. The data is the
// controller's (`GET /api/improve`, then live `improve` pushes); the texts are fetched as they are
// shown and kept (`playbook-texts.ts`). The picked playbook and version are in the address
// (`?playbook=build-web&version=3f2a9c1e`), so a reload keeps them.

import { KeyedList, h, setAttr, setHidden } from './dom.ts';
import { shownPlaybook, shownVersion } from './improve-model.ts';
import type { Page, PageContext } from './page.ts';
import { PlaybookTexts } from './playbook-texts.ts';
import type { AppState } from './store.ts';
import type { ImprovePage, PlaybookInfo } from './types.ts';
import { createErrorBanner } from './views/banners.ts';
import { createLeadHeader } from './views/page-header.ts';
import { createPlaybookView } from './views/playbook-view.ts';
import type { PlaybookViewState } from './views/playbook-view.ts';

const LEAD = 'A playbook tells the agents of a cluster how to work. The texts are built in or come from andaime.toml, which the controller reads when it starts.';

export function createImprove(ctx: PageContext): Page {
  let page: ImprovePage | null = null;
  let error: string | null = null;
  let wantedPlaybook = ctx.params.get('playbook');
  let wantedVersion = ctx.params.get('version');
  const utc = ctx.demo;

  const texts = new PlaybookTexts(
    ctx.api,
    () => {
      renderPlaybook();
    },
    ctx.request ?? null,
  );
  const text = (name: string, hash: string): ReturnType<PlaybookTexts['get']> => texts.get(name, hash);
  const retryTexts = (): void => {
    texts.retry();
  };

  const header = createLeadHeader('Playbooks', ctx.demo);
  const errorBanner = createErrorBanner('Could not load the playbooks.', ctx.retry);

  const pills = h('div', { class: 'pills', role: 'group', 'aria-label': 'Playbook' });
  const pillList = new KeyedList<PlaybookInfo, HTMLButtonElement>(pills, {
    key: (pb) => pb.name,
    create: (pb) => {
      const b = h('button', { class: 'pill mono', type: 'button' }, pb.name);
      b.addEventListener('click', () => {
        wantedPlaybook = pb.name;
        wantedVersion = null;
        ctx.setParam('playbook', pb.name);
        ctx.setParam('version', null);
        renderPlaybook();
      });
      return b;
    },
    update: (b, pb) => {
      setAttr(b, 'aria-pressed', pb.name === shownName() ? 'true' : 'false');
    },
  });
  const pillsSk = h('div', { class: 'pills', 'aria-hidden': 'true' }, ['build-web', 'research', 'audit'].map((n) => h('span', { class: 'pill skel' }, n)));
  const pillsWrap = h('div', { class: 'pb-pills' }, pills, pillsSk);

  const toSkills = h(
    'p',
    { class: 'note' },
    'What good work of one kind looks like, whoever does it, is in the ',
    h('a', { href: ctx.href('/skills') }, 'skills'),
    '.',
  );

  const playbook = createPlaybookView({
    now: ctx.now,
    utc,
    text,
    onPickVersion: (hash) => {
      wantedVersion = hash;
      ctx.setParam('version', hash);
      renderPlaybook();
    },
    onRetryText: retryTexts,
  });

  const el = h(
    'div',
    { class: 'page page-improve' },
    header.el,
    errorBanner.el,
    h('div', { class: 'pb-sec' }, toSkills, pillsWrap),
    playbook.el,
  );

  function shownName(): string | null {
    return page ? (shownPlaybook(page, wantedPlaybook)?.name ?? null) : null;
  }

  function renderPlaybook(): void {
    const p = page;
    pillsWrap.classList.toggle('busy', p === null);
    setHidden(pillsSk, p !== null);
    setHidden(pills, p === null || p.playbooks.length === 0);
    pillList.update(p?.playbooks ?? []);
    const pb = p ? shownPlaybook(p, wantedPlaybook) : null;
    const v = pb ? shownVersion(pb, wantedVersion) : null;
    const s: PlaybookViewState = p === null ? { kind: 'loading' } : pb && v ? { kind: 'ok', playbook: pb, version: v } : { kind: 'empty' };
    playbook.update(s);
  }

  function render(): void {
    const p = page;
    errorBanner.update(error);
    header.setLead(LEAD, p === null);
    renderPlaybook();
  }

  // The loading state, until the first update brings data.
  render();

  return {
    el,
    heading: header.heading,
    update(state: AppState) {
      if (state.improve === page && state.improveError === error) return;
      page = state.improve;
      error = state.improveError;
      render();
    },
    destroy() {
      texts.stop();
    },
  };
}
