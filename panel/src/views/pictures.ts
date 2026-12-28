// The pictures a tool returned, such as the pages `look` saw: small under the call that made them,
// and large in a dialog on a click or Enter, where the arrow keys go through the call's others.
// The controller keeps pictures for a week: one that is gone says so instead of showing a hole.

import { h, setAttr, setHidden, setText } from '../dom.ts';
import { CLOSE_ICON, icon } from '../icons.ts';
import type { TranscriptPicture } from '../types.ts';

/** Where a picture is read from, by its file name. */
export type PictureUrl = (file: string) => string;

let count = 0;

/** Shows `pictures[at]` large, over the page. Focus goes back to what had it when it closes. */
export function openPicture(doc: Document, pictures: readonly TranscriptPicture[], at: number, url: PictureUrl): void {
  const opener = doc.activeElement instanceof HTMLElement ? doc.activeElement : null;
  const id = `pv-${String(++count)}`;
  const text = h('p', { class: 'pv-t', id, 'aria-live': 'polite' });
  const step = (by: number, name: string, path: string): HTMLButtonElement => {
    const b = h('button', { class: 'fw-x', type: 'button', 'aria-label': name, hidden: pictures.length < 2 }, icon([{ path }], 18));
    b.addEventListener('click', () => {
      show(now + by);
    });
    return b;
  };
  const full = h('a', { class: 'pv-a', target: '_blank', rel: 'noopener' }, 'Full size');
  const close = h('button', { class: 'fw-x', type: 'button', 'aria-label': 'Close the picture', autofocus: true }, icon(CLOSE_ICON));
  const img = h('img', { class: 'pv-i' });
  const el = h(
    'dialog',
    { class: 'pv', 'aria-labelledby': id },
    h('div', { class: 'pv-bar' }, text, full, step(-1, 'Previous picture', 'M15 5l-7 7 7 7'), step(1, 'Next picture', 'M9 5l7 7-7 7'), close),
    img,
  );
  let now = at;
  function show(n: number): void {
    now = (n + pictures.length) % pictures.length;
    const p = pictures[now];
    if (!p) return;
    setText(text, pictures.length > 1 ? `${p.label} (${String(now + 1)} of ${String(pictures.length)})` : p.label);
    setAttr(img, 'src', url(p.file));
    setAttr(img, 'alt', p.label);
    setAttr(full, 'href', url(p.file));
  }
  close.addEventListener('click', () => {
    el.close();
  });
  el.addEventListener('keydown', (ev) => {
    if (ev.key === 'ArrowLeft') show(now - 1);
    else if (ev.key === 'ArrowRight') show(now + 1);
  });
  // The bar and the picture fill the box: a click on the dialog itself is one beside it.
  el.addEventListener('click', (ev) => {
    if (ev.target === el) el.close();
  });
  el.addEventListener('close', () => {
    el.remove();
    if (opener?.isConnected) opener.focus({ preventScroll: true });
  });
  show(at);
  doc.body.append(el);
  el.showModal();
}

/** A call's pictures, small. `update` draws them again only when they are others. */
export function createPictures(url: PictureUrl): { readonly el: HTMLElement; readonly update: (pictures: readonly TranscriptPicture[]) => void } {
  const el = h('div', { class: 'tx-pics', hidden: true });
  let shown: readonly TranscriptPicture[] = [];
  return {
    el,
    update(pictures) {
      if (pictures === shown) return;
      shown = pictures;
      setHidden(el, pictures.length === 0);
      el.replaceChildren(
        ...pictures.map((p, i) => {
          const img = h('img', { src: url(p.file), alt: '', loading: 'lazy', decoding: 'async' });
          const b = h('button', { class: 'tx-pic', type: 'button', title: p.label, 'aria-label': `Open the picture ${p.label}` }, img, h('span', null, p.label));
          b.addEventListener('click', () => {
            openPicture(el.ownerDocument, pictures, i, url);
          });
          img.addEventListener('error', () => {
            img.replaceWith(h('span', { class: 'tx-gone' }, 'No longer kept'));
            setAttr(b, 'aria-label', `${p.label}: this picture is no longer kept`);
            setAttr(b, 'disabled', true);
          });
          return b;
        }),
      );
    },
  };
}
