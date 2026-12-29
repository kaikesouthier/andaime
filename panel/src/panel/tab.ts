// The browser's tab around the panel: whether somebody sees it, and what it kept when the browser
// threw it away.

import { forgetKept, keep, takeKept } from '../kept.ts';
import type { PopWatch } from '../pops.ts';
import { parseLiveMessage } from '../schema.ts';
import type { AppState } from '../store.ts';
import type { LiveMessage } from '../types.ts';
import { here } from './shared.ts';
import type { Shared } from './shared.ts';

/** How long the tab is hidden before the controller is told: a short look elsewhere changes nothing. */
const HIDDEN_AFTER_MS = 10_000;

/** This tab's own storage, if the browser gives it any. */
export function tabStorage(win: Window): Storage | null {
  try {
    return win.sessionStorage;
  } catch {
    return null;
  }
}

/** What the pages show, by the live message that brings it. */
const SHOWN = ['me', 'projects', 'overview', 'agents', 'agent', 'tasks', 'task', 'fleet', 'providers', 'network', 'improve', 'settings', 'all'] as const;

function shownMessages(s: AppState): object[] {
  return SHOWN.flatMap((type) => (s[type] === null ? [] : [{ type, project: s.selectedProject ?? undefined, data: s[type] }]));
}

/** Follows whether the tab is seen: `look` does so at once, `stop` ends it. */
export function watchTab(
  { win, demo, store, live }: Shared,
  kept: Storage | null,
  popWatch: PopWatch,
  showConnection: () => void,
): { readonly look: () => void; readonly stop: () => void } {
  const doc = win.document;
  // A tab nobody sees keeps its socket and tells the controller, which then sends it little. Seen
  // again, it is brought up to date at once. A browser counts a window under others as hidden too.
  let hiddenTimer: ReturnType<typeof setTimeout> | undefined;
  const onVisibility = (): void => {
    clearTimeout(hiddenTimer);
    if (doc.hidden) {
      if (!demo && !store.get().sessionExpired) keep(kept, here(win), shownMessages(store.get()));
      hiddenTimer = setTimeout(() => {
        live.setHidden(true);
        popWatch.leave();
      }, HIDDEN_AFTER_MS);
      return;
    }
    forgetKept(kept);
    // The question first: its answer then does not wait for what changed.
    live.wake();
    live.setHidden(false);
    showConnection();
  };
  // Each may be the first sign of life after a sleep, a frozen tab or a lost network.
  const onWake = (): void => {
    live.wake();
  };
  win.addEventListener('online', onWake);
  win.addEventListener('focus', onWake);
  win.addEventListener('pageshow', onWake);
  doc.addEventListener('resume', onWake);
  doc.addEventListener('visibilitychange', onVisibility);
  return {
    look: onVisibility,
    stop() {
      win.removeEventListener('online', onWake);
      win.removeEventListener('focus', onWake);
      win.removeEventListener('pageshow', onWake);
      doc.removeEventListener('resume', onWake);
      doc.removeEventListener('visibilitychange', onVisibility);
      clearTimeout(hiddenTimer);
    },
  };
}

/** The browser threw this tab away while it was hidden: it shows what it had until news comes. */
export function restoreTab(win: Window, kept: Storage | null, popWatch: PopWatch, receive: (msg: LiveMessage) => void): void {
  const before = takeKept(kept, here(win));
  if ('wasDiscarded' in win.document && win.document.wasDiscarded === true) {
    for (const text of before) {
      try {
        const msg = parseLiveMessage(text);
        if (msg) receive(msg);
      } catch {
        // From before an update of the panel: the controller sends it as it is now.
      }
    }
    popWatch.reset();
  }
}
