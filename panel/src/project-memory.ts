// What the panel remembers on this browser about projects: the last one selected and up to eight
// recently used ones. URL is the source of truth; this only picks the fallback and the Recent
// section of the switcher.

export const LAST_PROJECT_KEY = 'andaime-project';
export const RECENT_PROJECTS_KEY = 'andaime-recent';
const RECENT_MAX = 8;

function storageOf(win: { readonly localStorage?: Storage } | null | undefined): Storage | null {
  try {
    return win?.localStorage ?? null;
  } catch {
    return null;
  }
}

export function readLastProject(storage: Storage | null): string | null {
  try {
    const v = storage?.getItem(LAST_PROJECT_KEY);
    return v === null || v === undefined || v === '' ? null : v;
  } catch {
    return null;
  }
}

export function readRecent(storage: Storage | null): readonly string[] {
  try {
    const raw = storage?.getItem(RECENT_PROJECTS_KEY);
    if (raw === null || raw === undefined) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter((x): x is string => typeof x === 'string').slice(0, RECENT_MAX);
  } catch {
    return [];
  }
}

/** Remembers the selected project as the last one and first of the recent list. */
export function rememberProject(storage: Storage | null, id: string): void {
  try {
    storage?.setItem(LAST_PROJECT_KEY, id);
    const next = [id, ...readRecent(storage).filter((p) => p !== id)].slice(0, RECENT_MAX);
    storage?.setItem(RECENT_PROJECTS_KEY, JSON.stringify(next));
  } catch {
    // Storage may be disabled; remembering is a convenience.
  }
}

/** Forgets the project memory on sign-out. */
export function clearProjectMemory(storage: Storage | null): void {
  try {
    storage?.removeItem(LAST_PROJECT_KEY);
    storage?.removeItem(RECENT_PROJECTS_KEY);
  } catch {
    // Nothing to clear.
  }
}

export function memoryStorage(win: { readonly localStorage?: Storage }): Storage | null {
  return storageOf(win);
}
