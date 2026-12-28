// Form fields that say what is wrong with them: the label, the control, an optional hint, and an
// error line under the control. A dialog checks its fields before it sends anything; each wrong
// field shows why (and is marked `aria-invalid`, its error read with it), the first one takes the
// focus, and the dialog's own error line says how many need a change. Typing in a field clears
// its error.

import { h, setAttr, setHidden, setText } from './dom.ts';

export type Control = HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement;

export interface FormField {
  readonly el: HTMLElement;
  readonly control: Control;
  /** Shows `message` under the control, or clears it. */
  setError(message: string | null): void;
}

let count = 0;

export function formField(label: string, control: Control, hint?: string): FormField {
  const id = `ff-${++count}`;
  control.id = id;
  const hintEl = hint === undefined ? null : h('span', { class: 'fld-hint', id: `${id}-hint` }, hint);
  const err = h('span', { class: 'fld-err', id: `${id}-err` });
  setHidden(err, true);
  const describedBy = (bad: boolean): string | null => {
    const ids = [hintEl?.id, bad ? err.id : undefined].filter((v) => v !== undefined);
    return ids.length > 0 ? ids.join(' ') : null;
  };
  const setError = (message: string | null): void => {
    setText(err, message ?? '');
    setHidden(err, message === null);
    setAttr(control, 'aria-invalid', message === null ? null : 'true');
    setAttr(control, 'aria-describedby', describedBy(message !== null));
  };
  setError(null);
  control.addEventListener('input', () => {
    setError(null);
  });
  const el = h('div', { class: 'fld' }, h('label', { for: id }, label), control, hintEl, err);
  return { el, control, setError };
}

/**
 * Shows each field's error, or clears it. When any is wrong, focuses the first and throws an
 * error for the dialog to show, so nothing is sent.
 */
export function checkForm(checks: readonly (readonly [FormField, string | null])[]): void {
  let first: FormField | null = null;
  let wrong = 0;
  for (const [f, message] of checks) {
    f.setError(message);
    if (message === null) continue;
    wrong++;
    first ??= f;
  }
  if (first === null) return;
  first.control.focus();
  throw new Error(wrong === 1 ? 'One field needs a change.' : `${wrong} fields need a change.`);
}

/** A single-line text input. */
export function textInput(value = '', attrs: Readonly<Record<string, string | number | boolean>> = {}): HTMLInputElement {
  const el = h('input', { class: 'inp', type: 'text', autocomplete: 'off', ...attrs });
  el.value = value;
  return el;
}

/** A multi-line text input. */
export function textArea(value = '', rows = 4, mono = false): HTMLTextAreaElement {
  const el = h('textarea', { class: mono ? 'inp mono' : 'inp', rows, spellcheck: mono ? 'false' : null });
  el.value = value;
  return el;
}
