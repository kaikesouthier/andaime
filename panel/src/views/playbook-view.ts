// One playbook on the Playbooks page: its versions (newest first, by content hash),
// the change the picked version made against the one before, and the picked version's whole text.
// The version table follows its rows by hash; the diff and the text are redrawn only when the
// version or its texts change.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtK } from '../format.ts';
import { previousVersion, usedBy, versionLabel } from '../improve-model.ts';
import { when } from '../moment.ts';
import type { TextState } from '../playbook-texts.ts';
import type { PlaybookInfo, PlaybookVersion } from '../types.ts';
import { createDiffView } from './diff-view.ts';
import type { DiffState } from './diff-view.ts';

export interface PlaybookViewOptions {
  readonly now: () => number;
  readonly utc: boolean;
  readonly text: (name: string, hash: string) => TextState;
  readonly onPickVersion: (hash: string) => void;
  readonly onRetryText: () => void;
}

export type PlaybookViewState =
  | { readonly kind: 'loading' }
  | { readonly kind: 'empty' }
  | { readonly kind: 'ok'; readonly playbook: PlaybookInfo; readonly version: PlaybookVersion };

export interface PlaybookView {
  readonly el: HTMLElement;
  update(s: PlaybookViewState): void;
}

interface RowEls {
  readonly pick: HTMLButtonElement;
  readonly live: HTMLElement;
  readonly hash: HTMLElement;
  readonly at: HTMLElement;
  readonly size: HTMLElement;
  readonly note: HTMLElement;
}

export function createPlaybookView(o: PlaybookViewOptions): PlaybookView {
  const parts = new WeakMap<HTMLTableRowElement, RowEls>();
  let current: PlaybookInfo | null = null;
  let picked = '';

  const body = h('tbody');
  const rows = new KeyedList<PlaybookVersion, HTMLTableRowElement>(body, {
    // A row per version of this playbook: another playbook's rows are other rows.
    key: (v) => `${current?.name ?? ''}/${v.hash}`,
    create: (v) => {
      const pick = h('button', { class: 'vbtn mono', type: 'button' });
      pick.addEventListener('click', () => {
        o.onPickVersion(v.hash);
      });
      const live = h('span', { class: 'badge b-thinking' }, 'Live');
      const hash = h('td', { class: 'mono' });
      const at = h('td', { class: 'mono' });
      const size = h('td', { class: 'num' });
      const note = h('td');
      const tr = h('tr', null, h('th', { scope: 'row' }, h('span', { class: 'v-cell' }, pick, live)), hash, at, size, note);
      parts.set(tr, { pick, live, hash, at, size, note });
      return tr;
    },
    update: (tr, v) => {
      const e = parts.get(tr);
      const pb = current;
      if (!e || !pb) return;
      setText(e.pick, versionLabel(pb, v.hash));
      setAttr(e.pick, 'aria-pressed', v.hash === picked ? 'true' : 'false');
      setAttr(e.pick, 'aria-label', `${versionLabel(pb, v.hash)}, ${v.hash}`);
      setHidden(e.live, v.hash !== pb.live);
      setText(e.hash, v.hash);
      setText(e.at, when(v.at, new Date(o.now()), o.utc));
      setText(e.size, fmtK(v.tokens));
      setText(e.note, v.note);
      tr.classList.toggle('is-sel', v.hash === picked);
    },
  });

  const title = h('h2', { class: 'mono', id: 'pb-h' }, h('span', { class: 'skel' }, 'a-playbook'));
  const titleText = title.firstElementChild ?? title;
  const used = h('p', { class: 'note' }, h('span', { class: 'skel' }, 'Used by Storefront, Control panel and Billing.'));
  const usedText = used.firstElementChild ?? used;
  const table = h(
    'table',
    { class: 't pbv' },
    h('caption', { class: 'sr-only' }, 'Versions, newest first'),
    h(
      'thead',
      null,
      h('tr', null, h('th', { scope: 'col' }, 'Version'), h('th', { scope: 'col' }, 'Hash'), h('th', { scope: 'col' }, 'Seen'), h('th', { scope: 'col', class: 'num' }, 'Tokens'), h('th', { scope: 'col' }, 'Where it came from')),
    ),
    body,
  );
  const diffHead = h('h3', null, 'Change');
  const diff = createDiffView('The change this version made', o.onRetryText);
  const versions = h(
    'section',
    { class: 'panel pb-vers', 'aria-labelledby': 'pb-h' },
    h('div', { class: 'ph wrap' }, title, used),
    h('div', { class: 'tbl-x' }, table),
    diffHead,
    diff.el,
  );

  const textHead = h('h2', { id: 'pbt-h' }, 'Text');
  const textBadge = h('span', { class: 'badge b-thinking' }, 'Live');
  const pre = h('pre', { class: 'pb-text mono', tabindex: 0, 'aria-labelledby': 'pbt-h' });
  const textMsg = h('p', { class: 'empty' });
  const textRetry = h('button', { class: 'btn self-start', type: 'button' }, 'Retry');
  textRetry.addEventListener('click', o.onRetryText);
  const textSk = h('div', { class: 'diff-sk', 'aria-hidden': 'true' }, h('span'), h('span'), h('span'));
  const textSec = h(
    'section',
    { class: 'panel pb-textsec', 'aria-labelledby': 'pbt-h' },
    h('div', { class: 'ph' }, textHead, textBadge),
    pre,
    textSk,
    textMsg,
    textRetry,
  );
  const empty = h('p', { class: 'empty panel' }, 'No playbooks yet. Each cluster names its playbook in andaime.toml; the built-in one is “default”.');
  const el = h('div', { class: 'row pb-row' }, versions, textSec, empty);

  return {
    el,
    update(s) {
      const loading = s.kind === 'loading';
      el.classList.toggle('busy', loading);
      setAttr(versions, 'aria-busy', loading ? 'true' : null);
      setHidden(versions, s.kind === 'empty');
      setHidden(textSec, s.kind !== 'ok');
      setHidden(empty, s.kind !== 'empty');
      setHidden(diffHead, s.kind !== 'ok');
      setHidden(diff.el, s.kind !== 'ok');
      if (s.kind !== 'ok') {
        current = null;
        rows.update([]);
        return;
      }
      const pb = s.playbook;
      const v = s.version;
      current = pb;
      picked = v.hash;
      setText(titleText, pb.name);
      setText(usedText, usedBy(pb));
      rows.update(pb.versions);
      const label = versionLabel(pb, v.hash);
      setText(diffHead, `What ${label} changed`);
      const prev = previousVersion(pb, v.hash);
      const after = o.text(pb.name, v.hash);
      const before = prev ? o.text(pb.name, prev.hash) : null;
      const d: DiffState =
        after.kind === 'error'
          ? after
          : before?.kind === 'error'
            ? before
            : after.kind === 'loading' || before?.kind === 'loading'
              ? { kind: 'loading' }
              : { kind: 'ok', before: before?.text ?? null, after: after.text };
      diff.show(`${pb.name}/${prev?.hash ?? ''}>${v.hash}`, d);
      setText(textHead, `Text of ${label}`);
      setHidden(textBadge, v.hash !== pb.live);
      setHidden(pre, after.kind !== 'ok');
      setHidden(textSk, after.kind !== 'loading');
      textSec.classList.toggle('busy', after.kind === 'loading');
      setAttr(textSec, 'aria-busy', after.kind === 'loading' ? 'true' : null);
      setHidden(textMsg, after.kind !== 'error');
      setHidden(textRetry, after.kind !== 'error');
      if (after.kind === 'ok') setText(pre, after.text);
      if (after.kind === 'error') setText(textMsg, after.text);
    },
  };
}
