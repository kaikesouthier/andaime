// "Add a worker": three ways to install one, as tabs, each with its commands and a Copy button.
// The tabs follow the WAI-ARIA pattern: one tab in the Tab order, the arrow keys, Home and End
// move between them and show the one they land on.

import { h, setAttr, setText } from '../dom.ts';
import { INSTALL_TABS, installCommand } from '../fleet-model.ts';
import type { InstallKind } from '../fleet-model.ts';

export interface AddWorkerView {
  readonly el: HTMLElement;
  /** The tab shown now. */
  readonly kind: () => InstallKind;
}

/**
 * `controller` is the address workers dial ("panel.lan:7301"); `copy` puts text on the clipboard
 * and says how that went.
 */
export function createAddWorker(controller: string, copy: (text: string) => void): AddWorkerView {
  let current: InstallKind = 'systemd';
  const note = h('p', { class: 'aw-note' });
  const codeText = document.createTextNode('');
  const code = h('pre', { class: 'callbox mono', tabindex: 0, 'aria-label': 'Commands' }, codeText);
  const copyBtn = h('button', { class: 'btn', type: 'button' }, 'Copy');
  const panel = h('div', { class: 'aw-panel', role: 'tabpanel', id: 'aw-panel' }, note, code, h('div', { class: 'ad-actions' }, copyBtn));
  const tabs = INSTALL_TABS.map((t) =>
    h('button', { class: 'tab', type: 'button', role: 'tab', id: `aw-tab-${t.kind}`, 'aria-controls': 'aw-panel' }, t.label),
  );
  const list = h('div', { class: 'tabs', role: 'tablist', 'aria-label': 'How to install it' }, tabs);

  const show = (kind: InstallKind, focus: boolean): void => {
    current = kind;
    INSTALL_TABS.forEach((t, i) => {
      const tab = tabs[i];
      if (!tab) return;
      const on = t.kind === kind;
      setAttr(tab, 'aria-selected', on ? 'true' : 'false');
      setAttr(tab, 'tabindex', on ? 0 : -1);
      if (on && focus) tab.focus();
    });
    const t = INSTALL_TABS.find((x) => x.kind === kind);
    setText(note, t?.note ?? '');
    setText(codeText, installCommand(kind, controller));
    setAttr(panel, 'aria-labelledby', `aw-tab-${kind}`);
  };

  tabs.forEach((tab, i) => {
    tab.addEventListener('click', () => {
      const t = INSTALL_TABS[i];
      if (t) show(t.kind, false);
    });
  });
  list.addEventListener('keydown', (ev) => {
    const at = INSTALL_TABS.findIndex((t) => t.kind === current);
    const n = INSTALL_TABS.length;
    let to: number | null = null;
    if (ev.key === 'ArrowRight') to = (at + 1) % n;
    else if (ev.key === 'ArrowLeft') to = (at - 1 + n) % n;
    else if (ev.key === 'Home') to = 0;
    else if (ev.key === 'End') to = n - 1;
    const t = to === null ? undefined : INSTALL_TABS[to];
    if (!t) return;
    ev.preventDefault();
    show(t.kind, true);
  });
  copyBtn.addEventListener('click', () => {
    copy(installCommand(current, controller));
  });
  show(current, false);

  const el = h(
    'section',
    { class: 'panel addw', id: 'add', tabindex: -1, 'aria-labelledby': 'add-h' },
    h('h2', { id: 'add-h' }, 'Add a worker'),
    list,
    panel,
  );
  return { el, kind: () => current };
}
