// Small modal dialogs for the pages' actions (New agent, Message, Stop, Add task, …), built on the
// native <dialog>: shown with showModal(), the rest of the page is inert, Tab stays inside and Esc
// closes it. A click on the backdrop closes it too. Focus goes back to what had it before.
//
// An action runs while its buttons wait; if it fails, its message shows in the dialog, which stays
// open so nothing typed is lost. The main action is the form's submit button, so Enter runs it and
// the browser checks `required` fields first.

import { UnauthorizedError } from './api.ts';
import { h, setAttr, setHidden, setText } from './dom.ts';

export interface DialogAction {
  readonly label: string;
  /** Resolves when done (the dialog closes); a rejection keeps it open with the error shown. */
  readonly run: () => Promise<unknown>;
  readonly kind?: 'ink' | 'bad';
}

export interface DialogOptions {
  readonly title: string;
  /** A sentence under the title. */
  readonly text?: string;
  readonly fields?: readonly Node[];
  /** The main action: last, and run by Enter. */
  readonly submit: DialogAction;
  /** Other actions, shown before it. */
  readonly more?: readonly DialogAction[];
  /** Label of the plain cancel button (default "Cancel"). */
  readonly cancelLabel?: string;
  /** Called when the owner dismisses the dialog (cancel button, Esc, backdrop). */
  readonly onCancel?: () => void;
}

export interface Dialog {
  readonly el: HTMLDialogElement;
  close(): void;
}

let count = 0;

export function openDialog(doc: Document, opts: DialogOptions): Dialog {
  const id = `dlg-${++count}`;
  const opener = doc.activeElement instanceof HTMLElement ? doc.activeElement : null;
  const error = h('p', { class: 'dlg-err', role: 'alert' });
  setHidden(error, true);
  const cancel = h('button', { class: 'btn', type: 'button' }, opts.cancelLabel ?? 'Cancel');
  const button = (a: DialogAction, submit: boolean): HTMLButtonElement =>
    h('button', { class: a.kind === undefined ? 'btn' : `btn btn-${a.kind}`, type: submit ? 'submit' : 'button' }, a.label);
  const more = (opts.more ?? []).map((a) => [a, button(a, false)] as const);
  const main = button(opts.submit, true);
  const form = h(
    'form',
    { class: 'dlg-form' },
    h('h2', { id }, opts.title),
    opts.text === undefined ? null : h('p', { class: 'dlg-text' }, opts.text),
    opts.fields ?? [],
    error,
    h('div', { class: 'dlg-actions' }, cancel, more.map(([, b]) => b), main),
  );
  const el = h('dialog', { class: 'dlg', 'aria-labelledby': id }, form);
  const buttons = [cancel, main, ...more.map(([, b]) => b)];
  let busy = false;

  const close = (): void => {
    if (el.open) el.close();
  };
  /** The owner dismissing the dialog; an action in flight keeps it open so its failure is seen. */
  const dismiss = (): void => {
    if (busy) return;
    opts.onCancel?.();
    close();
  };

  const run = (a: DialogAction): void => {
    if (busy) return;
    busy = true;
    for (const b of buttons) setAttr(b, 'aria-disabled', 'true');
    setHidden(error, true);
    a.run().then(
      () => {
        close();
      },
      (e: unknown) => {
        busy = false;
        for (const b of buttons) setAttr(b, 'aria-disabled', null);
        if (e instanceof UnauthorizedError) {
          close();
          return;
        }
        setText(error, e instanceof Error ? e.message : String(e));
        setHidden(error, false);
      },
    );
  };

  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    run(opts.submit);
  });
  for (const [a, b] of more) {
    b.addEventListener('click', () => {
      if (form.reportValidity()) run(a);
    });
  }
  cancel.addEventListener('click', dismiss);
  // A click on the dialog element itself is a click on the backdrop: the form fills the box.
  el.addEventListener('click', (ev) => {
    if (ev.target === el) dismiss();
  });
  el.addEventListener('cancel', (ev) => {
    if (busy) {
      ev.preventDefault();
      return;
    }
    if (opts.onCancel !== undefined) {
      ev.preventDefault();
      dismiss();
    }
  });
  el.addEventListener('close', () => {
    el.remove();
    if (opener?.isConnected) opener.focus();
  });

  doc.body.append(el);
  el.showModal();
  return { el, close };
}

let fieldCount = 0;

/** A labelled field: the label above its control, and an optional hint under it. */
export function field(label: string, control: HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement, hint?: string): HTMLElement {
  const id = `fld-${++fieldCount}`;
  control.id = id;
  const hintEl = hint === undefined ? null : h('span', { class: 'fld-hint', id: `${id}-hint` }, hint);
  if (hintEl) setAttr(control, 'aria-describedby', hintEl.id);
  return h('div', { class: 'fld' }, h('label', { for: id }, label), control, hintEl);
}

/** A select of `[value, label]` options. */
export function select(options: readonly (readonly [string, string])[], value?: string): HTMLSelectElement {
  const el = h(
    'select',
    { class: 'inp' },
    options.map(([v, label]) => h('option', { value: v }, label)),
  );
  if (value !== undefined) el.value = value;
  return el;
}
