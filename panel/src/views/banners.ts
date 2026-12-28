// Two banners: what limits the machine right now (from the controller), and the error banner
// with Retry when the panel cannot load the overview.

import { h, setAttr, setHidden, setText } from '../dom.ts';
import { href } from '../routes.ts';
import type { Limit } from '../types.ts';

export interface LimitBanner {
  readonly el: HTMLElement;
  update(limit: Limit | null): void;
}

export function createLimitBanner(demo: boolean): LimitBanner {
  const title = h('strong');
  const detail = h('span');
  const link = h('a', null, 'See limits');
  const el = h('div', { class: 'banner', role: 'status' }, title, detail, link);
  setHidden(el, true);
  return {
    el,
    update(limit) {
      setHidden(el, limit === null);
      if (!limit) return;
      setText(title, limit.title);
      setText(detail, limit.detail);
      const target = limit.link || '/providers';
      setText(link, target === '/providers' ? 'See limits' : 'Open');
      setAttr(link, 'href', href(target, demo));
    },
  };
}

export interface ErrorBanner {
  readonly el: HTMLElement;
  update(error: string | null): void;
}

export function createErrorBanner(title: string, onRetry: () => void): ErrorBanner {
  const message = h('span');
  const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  retry.addEventListener('click', onRetry);
  const el = h('div', { class: 'alert', role: 'alert' }, h('strong', null, title), message, retry);
  setHidden(el, true);
  return {
    el,
    update(error) {
      setHidden(el, error === null);
      if (error !== null) setText(message, error);
    },
  };
}
