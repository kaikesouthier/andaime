// A diff between two playbook texts, drawn as the design's dark box: added lines green, removed
// lines red, unchanged ones grey, and long unchanged runs folded into one line. Screen readers
// hear "Added" or "Removed" before a changed line instead of the + and − signs. The box is
// redrawn only when the texts it compares change.

import { diffLines, diffStats, withContext } from '../diff.ts';
import type { DiffRow } from '../diff.ts';
import { h, setHidden, setText } from '../dom.ts';
import { plural } from '../format.ts';

export type DiffState =
  | { readonly kind: 'loading' }
  | { readonly kind: 'error'; readonly text: string }
  /** `before` is `null` for a first version: every line is new. */
  | { readonly kind: 'ok'; readonly before: string | null; readonly after: string };

export interface DiffView {
  readonly el: HTMLElement;
  /** `key` names what is compared; the same key with the same kind leaves the box as it is. */
  show(key: string, s: DiffState): void;
}

const SIGN: Readonly<Record<DiffRow['op'], string>> = { same: ' ', add: '+', del: '−', skip: '⋯' };
const SAID: Readonly<Record<DiffRow['op'], string>> = { same: '', add: 'Added: ', del: 'Removed: ', skip: '' };

function line(r: DiffRow): HTMLElement {
  if (r.op === 'skip') return h('div', { class: 'dl d-skip' }, `${SIGN.skip} ${plural(r.n, 'unchanged line')}`);
  return h(
    'div',
    { class: `dl d-${r.op}` },
    SAID[r.op] === '' ? null : h('span', { class: 'sr-only' }, SAID[r.op]),
    h('span', { class: 'dsig', 'aria-hidden': 'true' }, SIGN[r.op]),
    h('span', { class: 'dtx' }, r.text === '' ? ' ' : r.text),
  );
}

/** "2 lines added, 1 removed", "No change". */
export function diffSummary(added: number, removed: number): string {
  if (added === 0 && removed === 0) return 'No change';
  if (removed === 0) return `${plural(added, 'line')} added`;
  if (added === 0) return `${plural(removed, 'line')} removed`;
  return `${plural(added, 'line')} added, ${removed} removed`;
}

export function createDiffView(label: string, onRetry: () => void): DiffView {
  const summary = h('p', { class: 'note diff-sum' });
  const box = h('div', { class: 'diffbox mono', role: 'region', tabindex: 0, 'aria-label': label });
  const message = h('p', { class: 'empty' });
  const retry = h('button', { class: 'btn self-start', type: 'button' }, 'Retry');
  retry.addEventListener('click', onRetry);
  const loading = h('div', { class: 'diff-sk', 'aria-hidden': 'true' }, h('span'), h('span'), h('span'));
  const el = h('div', { class: 'diffv' }, summary, box, loading, message, retry);
  let drawn = '';

  return {
    el,
    show(key, s) {
      const sig = `${s.kind}:${key}:${s.kind === 'error' ? s.text : ''}`;
      if (sig === drawn) return;
      drawn = sig;
      el.classList.toggle('busy', s.kind === 'loading');
      el.setAttribute('aria-busy', s.kind === 'loading' ? 'true' : 'false');
      setHidden(loading, s.kind !== 'loading');
      setHidden(box, s.kind !== 'ok');
      setHidden(summary, s.kind !== 'ok');
      setHidden(message, s.kind !== 'error');
      setHidden(retry, s.kind !== 'error');
      if (s.kind === 'error') setText(message, s.text);
      if (s.kind !== 'ok') return;
      const lines = diffLines(s.before ?? '', s.after);
      const { added, removed } = diffStats(lines);
      setText(summary, s.before === null ? `First version: ${plural(added, 'line')}` : diffSummary(added, removed));
      box.replaceChildren(...(added + removed === 0 ? [h('div', { class: 'dl d-skip' }, 'The two texts are the same.')] : withContext(lines).map(line)));
    },
  };
}
