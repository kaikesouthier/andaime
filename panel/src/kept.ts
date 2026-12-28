// What a hidden tab showed, kept for the browser that throws the tab away to save memory
// ("discards" it) and loads its page anew when it is looked at: the panel then shows that at once,
// and the live socket brings it up to date. Kept as live messages, so it is read as strictly as
// what the controller sends. Only for this tab, and only while it is hidden: a tab that is seen
// again, or signed out, has nothing kept.

const KEY = 'andaime-kept';

/** Keeps `messages`, shown at `url`, in place of what was kept before. */
export function keep(storage: Storage | null, url: string, messages: readonly object[]): void {
  try {
    storage?.setItem(KEY, JSON.stringify({ url, messages: messages.map((m) => JSON.stringify(m)) }));
  } catch {
    // No storage, or no room in it: a discarded tab then loads as a new one does.
    forgetKept(storage);
  }
}

export function forgetKept(storage: Storage | null): void {
  try {
    storage?.removeItem(KEY);
  } catch {
    // Nothing to forget.
  }
}

/** The messages kept for `url`, and forgets them. */
export function takeKept(storage: Storage | null, url: string): readonly string[] {
  try {
    const kept: unknown = JSON.parse(storage?.getItem(KEY) ?? 'null');
    forgetKept(storage);
    if (typeof kept !== 'object' || kept === null || !('url' in kept) || !('messages' in kept)) return [];
    if (kept.url !== url || !Array.isArray(kept.messages)) return [];
    return kept.messages.filter((m): m is string => typeof m === 'string');
  } catch {
    return [];
  }
}
