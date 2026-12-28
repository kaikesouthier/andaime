// How the project's pages looked when they were last looked at, each page once: "Newest pages", and
// the pages a question on the owner's desk is about. A click opens the picture large, where the arrow
// keys go through all of them.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtAgo } from '../format.ts';
import { columnsOf, pageName, phonePicture } from '../now-model.ts';
import type { Shot, TranscriptPicture } from '../types.ts';
import { openPicture } from './pictures.ts';
import type { PictureUrl } from './pictures.ts';

export interface ShotsView {
  readonly el: HTMLElement;
  /** Shows the pages; no card without any. */
  update(shots: readonly Shot[] | undefined, now: number): void;
}

export interface ShotList {
  readonly el: HTMLElement;
  update(shots: readonly Shot[], now: number): void;
}

interface ShotEls {
  readonly img: HTMLImageElement;
  /** How it looks on a phone, in its frame; null where that is not shown. */
  readonly phone: PhoneFrame | null;
  readonly name: HTMLSpanElement;
  readonly ago: HTMLSpanElement;
}

interface PhoneFrame {
  readonly img: HTMLImageElement;
  readonly frame: HTMLSpanElement;
}

/** Hidden while there is no picture for it. */
function phoneFrame(): PhoneFrame {
  const img = h('img', { alt: '', decoding: 'async' });
  const frame = h('span', { class: 'shot-i shot-p', hidden: true }, img);
  img.addEventListener('error', () => {
    setHidden(frame, true);
  });
  return { img, frame };
}

/** The pages as a list of pictures. `phone`: how each looks on a phone shows beside it. */
export function createShotList(url: PictureUrl, phone: boolean): ShotList {
  const parts = new WeakMap<HTMLLIElement, ShotEls>();
  let shown: readonly Shot[] = [];
  let now = 0;
  const open = (page: string): void => {
    const all: TranscriptPicture[] = [];
    let at = 0;
    for (const s of shown) {
      if (s.page === page) at = all.length;
      all.push(...s.pictures);
    }
    if (all.length > 0) openPicture(document, all, at, url);
  };
  const list = new KeyedList<Shot, HTMLLIElement>(h('ul', { class: phone ? 'shots with-phone' : 'shots' }), {
    key: (s) => s.page,
    create: (s) => {
      const img = h('img', { alt: '', decoding: 'async' });
      const name = h('span', { class: 'shot-n' });
      const ago = h('span', { class: 'note' });
      const small = phone ? phoneFrame() : null;
      const wide = h('span', { class: 'shot-i' }, img);
      const pictures = small ? h('span', { class: 'shot-r' }, wide, small.frame) : wide;
      const button = h('button', { class: 'shot', type: 'button' }, pictures, name, ago);
      button.addEventListener('click', () => {
        open(s.page);
      });
      const li = h('li', null, button);
      // One the controller no longer keeps leaves no hole.
      img.addEventListener('error', () => {
        setHidden(li, true);
      });
      img.addEventListener('load', () => {
        setHidden(li, false);
      });
      parts.set(li, { img, phone: small, name, ago });
      return li;
    },
    update: (li, s) => {
      const e = parts.get(li);
      const first = s.pictures[0];
      if (!e || !first) return;
      setAttr(e.img, 'src', url(first.file));
      // A long page is laid out in columns: its first one is the top of the page.
      e.img.style.width = `${String(columnsOf(first.label) * 100)}%`;
      if (e.phone) {
        const narrow = phonePicture(s.pictures);
        const src = narrow ? url(narrow.file) : null;
        if (e.phone.img.getAttribute('src') !== src) {
          setAttr(e.phone.img, 'src', src);
          e.phone.img.style.width = `${String(columnsOf(narrow?.label ?? '') * 100)}%`;
          setHidden(e.phone.frame, src === null);
        }
      }
      setText(e.name, pageName(s.page));
      setText(e.ago, fmtAgo(now - s.at));
      setAttr(li.firstElementChild ?? li, 'title', `${s.page}, seen by ${s.agent}${s.task === undefined ? '' : ` for ${s.task}`}`);
    },
  });
  return {
    el: list.parent as HTMLElement,
    update(shots, at) {
      shown = shots;
      now = at;
      list.update(shown);
    },
  };
}

/** "Newest pages". */
export function createShots(url: PictureUrl): ShotsView {
  const list = createShotList(url, false);
  const el = h('section', { class: 'panel ov-shots', 'aria-labelledby': 'sh-h' }, h('h2', { id: 'sh-h' }, 'Newest pages'), list.el);
  setHidden(el, true);
  return {
    el,
    update(shots, at) {
      setHidden(el, !shots?.length);
      list.update(shots ?? [], at);
    },
  };
}
