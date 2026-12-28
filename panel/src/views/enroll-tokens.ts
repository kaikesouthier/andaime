// "Enrollment tokens": the tokens that can still enroll a worker, with their uses and expiry, and
// how many more are spent, expired or revoked. One is made on the Settings page, or with the
// controller's command.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { expiryText, usableTokens, usesText } from '../fleet-model.ts';
import { plural } from '../format.ts';
import type { TokenRow } from '../types.ts';

/** At most this many tokens are listed; the rest are counted. */
export const TOKENS_SHOWN = 12;

export interface TokensView {
  readonly el: HTMLElement;
  /** `tokens: null` while loading. */
  update(tokens: readonly TokenRow[] | null, now: number): void;
}

interface RowEls {
  readonly label: HTMLSpanElement;
  readonly uses: HTMLSpanElement;
  readonly expiry: HTMLSpanElement;
}

/** `settings`: the address of the Settings page. */
export function createTokens(settings: string): TokensView {
  const parts = new WeakMap<HTMLElement, RowEls>();
  let now = 0;
  const listEl = h('ul', { class: 'toks', 'aria-label': 'Usable tokens' });
  const list = new KeyedList<TokenRow, HTMLLIElement>(listEl, {
    key: (t) => t.id,
    create: () => {
      const label = h('span', { class: 'tok-l' });
      const uses = h('span', { class: 'tok-n' });
      const expiry = h('span', { class: 'tok-e' });
      const li = h('li', { class: 'tok' }, label, uses, expiry);
      parts.set(li, { label, uses, expiry });
      return li;
    },
    update: (li, t) => {
      const e = parts.get(li);
      if (!e) return;
      setText(e.label, t.label === '' ? t.id : t.label);
      setAttr(e.label, 'title', t.id);
      setText(e.uses, usesText(t));
      setText(e.expiry, expiryText(t, now));
    },
  });
  const sk = h(
    'ul',
    { class: 'toks', 'aria-hidden': 'true' },
    [0, 1].map(() => h('li', { class: 'tok' }, h('span', { class: 'skel' }, 'a token label'), h('span', { class: 'skel' }, '0 of 0 used'), h('span', { class: 'skel' }, 'expires in 0 days'))),
  );
  const none = h('p', { class: 'note' }, 'No usable token: every one is spent, expired or revoked.');
  const more = h('p', { class: 'note' });
  const el = h(
    'section',
    { class: 'panel tokens', id: 'tokens', tabindex: -1, 'aria-labelledby': 'tokens-h' },
    h('div', { class: 'ph' }, h('h2', { id: 'tokens-h' }, 'Enrollment tokens'), h('a', { class: 'btn', href: settings }, 'Make one in Settings')),
    h(
      'p',
      { class: 'aw-note' },
      'A worker enrolls once with a token, then keeps its own certificate. A token may enroll several workers and expires; spent, expired and revoked ones are not listed.',
    ),
    sk,
    listEl,
    none,
    more,
    h(
      'pre',
      { class: 'callbox mono', tabindex: 0, 'aria-label': 'Command to create a token' },
      '# on the controller, as its user\nandaime token create --uses 5 \\\n    --ttl-hours 72 --label <name>',
    ),
  );
  return {
    el,
    update(tokens, at) {
      now = at;
      const loading = tokens === null;
      el.classList.toggle('busy', loading);
      setAttr(el, 'aria-busy', loading ? 'true' : null);
      setHidden(sk, !loading);
      const { shown, hidden } = usableTokens(tokens ?? [], at);
      list.update(shown.slice(0, TOKENS_SHOWN));
      setHidden(listEl, loading || shown.length === 0);
      setHidden(none, loading || shown.length > 0);
      const extra = Math.max(0, shown.length - TOKENS_SHOWN);
      const parts_ = [
        extra > 0 ? `${plural(extra, 'more usable token')} not listed` : '',
        hidden > 0 ? `${plural(hidden, 'token')} spent, expired or revoked` : '',
      ].filter((t) => t !== '');
      setText(more, parts_.length === 0 ? '' : `${parts_.join('; ')}. andaime token list shows them all.`);
      setHidden(more, loading || parts_.length === 0);
    },
  };
}
