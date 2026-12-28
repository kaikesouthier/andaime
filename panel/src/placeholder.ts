// A page that has nothing of its own to show: the shell, the page's header and a note.

import { h, setAttr } from './dom.ts';
import type { Page, PageContext } from './page.ts';
import { href } from './routes.ts';
import { SKELETON } from './skeleton.ts';
import { createErrorBanner } from './views/banners.ts';
import { createPageHeader } from './views/page-header.ts';

export function createPlaceholder(ctx: PageContext): Page {
  const label = ctx.def.label;
  const header = createPageHeader(label, ctx.demo);
  const errorBanner = createErrorBanner('Could not reach the controller.', ctx.retry);
  const el = h(
    'div',
    { class: 'page' },
    header.el,
    errorBanner.el,
    h(
      'section',
      { class: 'panel placeholder', 'aria-labelledby': 'ph-h' },
      h('h2', { id: 'ph-h' }, 'Nothing to see here'),
      h(
        'p',
        { class: 'empty' },
        `${label} has no content in this version of the panel.`,
      ),
      h('a', { class: 'btn self-start', href: href('/', ctx.demo) }, 'Back to the Overview'),
    ),
  );
  return {
    el,
    heading: header.heading,
    update(state) {
      setAttr(el, 'aria-busy', state.overview === null ? 'true' : null);
      header.update(state.overview ?? SKELETON);
      errorBanner.update(state.error);
    },
    destroy() {
      // Nothing to release.
    },
  };
}
