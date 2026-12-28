// A stand-in for `window.matchMedia`: jsdom answers every query with `matches: false`.

import { vi } from 'vitest';
import { DRAWER_QUERY } from '../shell.ts';

export interface FakeScreen {
  /** Narrows or widens the screen across the drawer breakpoint, telling every listener. */
  setNarrow(narrow: boolean): void;
}

export function fakeScreen(narrow: boolean): FakeScreen {
  const lists: (MediaQueryList & { matches: boolean })[] = [];
  vi.spyOn(window, 'matchMedia').mockImplementation((query) => {
    const list = Object.assign(new EventTarget(), {
      media: query,
      matches: query === DRAWER_QUERY && narrow,
      onchange: null,
      addListener: () => undefined,
      removeListener: () => undefined,
    });
    lists.push(list);
    return list;
  });
  return {
    setNarrow(to) {
      narrow = to;
      for (const list of lists.filter((l) => l.media === DRAWER_QUERY)) {
        list.matches = to;
        list.dispatchEvent(new Event('change'));
      }
    },
  };
}
