// Light, Dark or System. The choice is kept in localStorage (`andaime-theme`) and shared with the
// other tabs; System follows `prefers-color-scheme`. The resolved theme is a class on <html>
// (`th-light` or `th-dark`), which sets `color-scheme` and so picks each token's side.

export const THEME_KEY = 'andaime-theme';
export const THEME_CHOICES = ['light', 'dark', 'system'] as const;
export type ThemeChoice = (typeof THEME_CHOICES)[number];
export type Theme = 'light' | 'dark';

export function parseChoice(v: string | null | undefined): ThemeChoice {
  return v === 'light' || v === 'dark' || v === 'system' ? v : 'system';
}

export function resolveTheme(choice: ThemeChoice, systemDark: boolean): Theme {
  if (choice === 'system') return systemDark ? 'dark' : 'light';
  return choice;
}

export function applyTheme(root: Element, theme: Theme): void {
  root.classList.toggle('th-dark', theme === 'dark');
  root.classList.toggle('th-light', theme === 'light');
}

/** What the theme needs from the page, so tests can pass fakes. */
export interface ThemeEnv {
  readonly root: Element;
  /** `null` when storage is unavailable (blocked cookies, some private modes). */
  readonly storage: Pick<Storage, 'getItem' | 'setItem'> | null;
  /** `(prefers-color-scheme: dark)`, or `null` without `matchMedia`. */
  readonly media: Pick<MediaQueryList, 'matches' | 'addEventListener' | 'removeEventListener'> | null;
  /** Where `storage` events from other tabs arrive. */
  readonly events: Pick<EventTarget, 'addEventListener' | 'removeEventListener'> | null;
}

type Listener = (choice: ThemeChoice, theme: Theme) => void;

export class ThemeController {
  readonly #env: ThemeEnv;
  readonly #listeners = new Set<Listener>();
  #choice: ThemeChoice;

  constructor(env: ThemeEnv) {
    this.#env = env;
    this.#choice = this.#read();
    this.#apply();
    env.media?.addEventListener('change', this.#onSystem);
    env.events?.addEventListener('storage', this.#onStorage);
  }

  get choice(): ThemeChoice {
    return this.#choice;
  }

  get theme(): Theme {
    return resolveTheme(this.#choice, this.#env.media?.matches ?? false);
  }

  set(choice: ThemeChoice): void {
    try {
      this.#env.storage?.setItem(THEME_KEY, choice);
    } catch {
      // Storage full or blocked: the choice still applies to this page.
    }
    this.#choice = choice;
    this.#apply();
  }

  subscribe(fn: Listener): () => void {
    this.#listeners.add(fn);
    return () => this.#listeners.delete(fn);
  }

  dispose(): void {
    this.#env.media?.removeEventListener('change', this.#onSystem);
    this.#env.events?.removeEventListener('storage', this.#onStorage);
    this.#listeners.clear();
  }

  #read(): ThemeChoice {
    try {
      return parseChoice(this.#env.storage?.getItem(THEME_KEY));
    } catch {
      return 'system';
    }
  }

  #apply(): void {
    const theme = this.theme;
    applyTheme(this.#env.root, theme);
    for (const fn of this.#listeners) fn(this.#choice, theme);
  }

  readonly #onSystem = (): void => {
    if (this.#choice === 'system') this.#apply();
  };

  readonly #onStorage = (ev: Event): void => {
    if (ev instanceof StorageEvent && ev.key !== null && ev.key !== THEME_KEY) return;
    this.#choice = this.#read();
    this.#apply();
  };
}

function safeStorage(win: Window): Storage | null {
  try {
    return win.localStorage;
  } catch {
    return null;
  }
}

/** Applies the saved theme to <html> right away; call it before rendering anything. */
export function startTheme(win: Window = window): ThemeController {
  const media = 'matchMedia' in win ? win.matchMedia('(prefers-color-scheme: dark)') : null;
  return new ThemeController({ root: win.document.documentElement, storage: safeStorage(win), media, events: win });
}
