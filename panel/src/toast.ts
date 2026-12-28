// The stack in the corner: short messages (`show`), and pops (`pop`): a task merged, an agent
// paused, a worker gone. A pop fades out after a few seconds; hovering or focusing the stack
// holds them all, and its × dismisses one. At most `max` show; older ones fold into "+N more"
// and still time out. A newer pop with the same key replaces the older one in place of adding.
// Screen readers hear each message, and each batch of pops as one sentence, from a polite live
// region that exists from the start (some screen readers ignore regions that appear with their
// content); the visible stack itself is not live, so nothing is read twice.

import { h, setHidden, setText } from './dom.ts';
import { CLOSE_ICON, icon } from './icons.ts';
import type { IconPart } from './routes.ts';
import { popHref } from './pops.ts';
import type { Pop, PopTarget, PopTone } from './pops.ts';

export type Toast = (message: string) => void;

export interface ToastOptions {
  /** How long a message shows. */
  readonly messageMs?: number;
  /** How long a pop shows. */
  readonly popMs?: number;
  /** Toasts shown at most; older ones fold into "+N more". */
  readonly max?: number;
  /** Sample data: page links keep `?demo`. */
  readonly demo?: boolean;
  /** Opens an agent's or a worker's window. A page link is followed as a link. */
  readonly open?: (kind: 'agent' | 'worker', id: string) => void;
}

export interface Toasts {
  readonly el: HTMLElement;
  readonly show: Toast;
  readonly pop: (pops: readonly Pop[]) => void;
}

/** How long a fading toast takes to go (app.css: .toast.out). */
const FADE_MS = 200;

const TONE_ICON: Readonly<Record<PopTone, readonly IconPart[]>> = {
  good: [{ path: 'M5 12.5l4.5 4.5L19 7.5' }],
  bad: [{ path: 'M12 7v6' }, { path: 'M12 16.5v.5' }, { circle: { cx: 12, cy: 12, r: 9.5 } }],
  info: [{ path: 'M12 11v6' }, { path: 'M12 7.5v.5' }, { circle: { cx: 12, cy: 12, r: 9.5 } }],
};

/** What a screen reader hears before a pop's title. */
const TONE_LABEL: Readonly<Record<PopTone, string>> = { good: 'Done', bad: 'Failed', info: 'News' };

interface Item {
  readonly el: HTMLElement;
  readonly key: string | null;
  /** Milliseconds left before it fades. */
  left: number;
  started: number;
  timer: ReturnType<typeof setTimeout> | null;
}

/** A batch of pops as one sentence: "Done: T-074 merged. Failed: builder-03 paused: loops." */
export function popSentence(pops: readonly Pop[]): string {
  return pops.map((p) => `${TONE_LABEL[p.tone]}: ${p.title}${p.detail ? `: ${p.detail}` : ''}.`).join(' ');
}

export function createToasts(opts: ToastOptions = {}): Toasts {
  const messageMs = opts.messageMs ?? 4000;
  const popMs = opts.popMs ?? 6000;
  const max = opts.max ?? 5;
  const announcer = h('div', { class: 'sr-only', role: 'status', 'aria-live': 'polite' });
  const more = h('p', { class: 'toast-more', hidden: true });
  const el = h('section', { class: 'toasts', 'aria-label': 'Notifications' }, announcer, more);
  const items: Item[] = [];
  let held = false;

  const announce = (text: string): void => {
    // A new node each time, so the same words twice are read twice.
    announcer.replaceChildren(h('p', null, text));
  };

  const arm = (it: Item): void => {
    if (held || it.timer !== null) return;
    it.started = Date.now();
    it.timer = setTimeout(() => {
      it.timer = null;
      drop(it, true);
    }, Math.max(0, it.left));
  };
  const halt = (it: Item): void => {
    if (it.timer === null) return;
    clearTimeout(it.timer);
    it.timer = null;
    it.left -= Date.now() - it.started;
  };

  /** Shows the newest `max`, and how many older ones are folded. */
  const layout = (): void => {
    const folded = Math.max(0, items.length - max);
    items.forEach((it, i) => {
      setHidden(it.el, i < folded);
    });
    setText(more, `+${String(folded)} more`);
    setHidden(more, folded === 0);
  };

  function drop(it: Item, fade: boolean): void {
    const i = items.indexOf(it);
    if (i < 0) return;
    items.splice(i, 1);
    halt(it);
    if (fade && !it.el.hidden) {
      it.el.classList.add('out');
      setTimeout(() => {
        it.el.remove();
      }, FADE_MS);
    } else {
      it.el.remove();
    }
    layout();
  }

  const add = (node: HTMLElement, key: string | null, ms: number): Item => {
    const had = key === null ? undefined : items.find((it) => it.key === key);
    if (had) drop(had, false);
    const it: Item = { el: node, key, left: ms, started: 0, timer: null };
    items.push(it);
    el.append(node);
    node.addEventListener('pointerenter', hold);
    node.addEventListener('pointerleave', release);
    arm(it);
    layout();
    return it;
  };

  function hold(): void {
    held = true;
    items.forEach(halt);
  }
  function release(): void {
    held = false;
    items.forEach(arm);
  }
  // Keyboard users hold the stack while they are in it.
  el.addEventListener('focusin', hold);
  el.addEventListener('focusout', (ev) => {
    if (!(ev.relatedTarget instanceof Node && el.contains(ev.relatedTarget))) release();
  });

  const show: Toast = (message) => {
    add(h('p', { class: 'toast' }, message), null, messageMs);
    announce(message);
  };

  const body = (p: Pop, target: PopTarget, done: () => void): HTMLElement => {
    const inner = [
      h('span', { class: 'pop-ic' }, icon(TONE_ICON[p.tone], 16)),
      h(
        'span',
        { class: 'pop-txt' },
        h('span', { class: 'sr-only' }, `${TONE_LABEL[p.tone]}: `),
        h('strong', { class: 'pop-t' }, p.title),
        p.detail ? h('span', { class: 'pop-d' }, p.detail) : null,
      ),
    ];
    if (target.kind === 'page') {
      const a = h('a', { class: 'pop-main', href: popHref(target, opts.demo === true) }, inner);
      a.addEventListener('click', done);
      return a;
    }
    const b = h('button', { class: 'pop-main', type: 'button' }, inner);
    b.addEventListener('click', () => {
      opts.open?.(target.kind, target.id);
      done();
    });
    return b;
  };

  const pop = (pops: readonly Pop[]): void => {
    if (pops.length === 0) return;
    for (const p of pops) {
      const x = h('button', { class: 'pop-x', type: 'button', 'aria-label': `Dismiss: ${p.title}` }, icon(CLOSE_ICON, 14));
      const node = h('div', { class: `toast pop pop-${p.tone}` });
      const it = add(node, p.key, popMs);
      const done = (): void => {
        drop(it, true);
        // A removed toast gets no pointerleave or focusout: let the others time out again.
        release();
      };
      node.append(body(p, p.target, done), x);
      x.addEventListener('click', done);
    }
    announce(popSentence(pops));
  };

  return { el, show, pop };
}
