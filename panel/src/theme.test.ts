import { describe, expect, it, vi } from 'vitest';
import { THEME_KEY, ThemeController, parseChoice, resolveTheme } from './theme.ts';
import type { ThemeEnv } from './theme.ts';

function fakeMedia(matches: boolean) {
  const target = new EventTarget();
  const media = {
    matches,
    addEventListener: target.addEventListener.bind(target),
    removeEventListener: target.removeEventListener.bind(target),
    flip(to: boolean) {
      media.matches = to;
      target.dispatchEvent(new Event('change'));
    },
  };
  return media;
}

function fakeStorage(initial: Record<string, string> = {}) {
  const data = new Map(Object.entries(initial));
  return {
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => {
      data.set(k, v);
    },
    data,
  };
}

function env(over: Partial<Pick<ThemeEnv, 'storage' | 'media'>> = {}) {
  return { root: document.createElement('div'), events: new EventTarget(), storage: fakeStorage(), media: fakeMedia(false), ...over };
}

describe('theme', () => {
  it('parses saved choices, defaulting to System', () => {
    expect(parseChoice('dark')).toBe('dark');
    expect(parseChoice('light')).toBe('light');
    expect(parseChoice('system')).toBe('system');
    expect(parseChoice(null)).toBe('system');
    expect(parseChoice('blue')).toBe('system');
  });

  it('resolves System from the color-scheme preference', () => {
    expect(resolveTheme('system', true)).toBe('dark');
    expect(resolveTheme('system', false)).toBe('light');
    expect(resolveTheme('light', true)).toBe('light');
    expect(resolveTheme('dark', false)).toBe('dark');
  });

  it('applies the saved choice at once', () => {
    const e = env({ storage: fakeStorage({ [THEME_KEY]: 'dark' }) });
    const t = new ThemeController(e);
    expect(t.choice).toBe('dark');
    expect(e.root.className).toBe('th-dark');
  });

  it('follows the system while the choice is System', () => {
    const media = fakeMedia(false);
    const e = env({ media });
    const t = new ThemeController(e);
    expect(e.root.classList.contains('th-light')).toBe(true);
    media.flip(true);
    expect(t.theme).toBe('dark');
    expect(e.root.classList.contains('th-dark')).toBe(true);
    expect(e.root.classList.contains('th-light')).toBe(false);
    t.set('light');
    media.flip(false);
    media.flip(true);
    expect(e.root.className).toBe('th-light');
  });

  it('saves a new choice and tells listeners', () => {
    const storage = fakeStorage();
    const e = env({ storage });
    const t = new ThemeController(e);
    const seen = vi.fn();
    t.subscribe(seen);
    t.set('dark');
    expect(storage.data.get(THEME_KEY)).toBe('dark');
    expect(seen).toHaveBeenCalledWith('dark', 'dark');
  });

  it('follows a choice made in another tab', () => {
    const storage = fakeStorage();
    const e = env({ storage });
    const t = new ThemeController(e);
    storage.data.set(THEME_KEY, 'dark');
    e.events.dispatchEvent(new StorageEvent('storage', { key: THEME_KEY, newValue: 'dark' }));
    expect(t.choice).toBe('dark');
    storage.data.set(THEME_KEY, 'light');
    e.events.dispatchEvent(new StorageEvent('storage', { key: 'something-else' }));
    expect(t.choice).toBe('dark');
  });

  it('works without storage or matchMedia, and survives storage that throws', () => {
    const t = new ThemeController(env({ storage: null, media: null }));
    expect(t.theme).toBe('light');
    const throwing = {
      getItem: () => {
        throw new Error('blocked');
      },
      setItem: () => {
        throw new Error('blocked');
      },
    };
    const e = env({ storage: throwing });
    const t2 = new ThemeController(e);
    expect(t2.choice).toBe('system');
    t2.set('dark');
    expect(e.root.className).toBe('th-dark');
  });

  it('stops listening when disposed', () => {
    const media = fakeMedia(false);
    const e = env({ media });
    const t = new ThemeController(e);
    t.dispose();
    media.flip(true);
    expect(e.root.className).toBe('th-light');
  });
});
