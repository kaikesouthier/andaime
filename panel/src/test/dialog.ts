// jsdom has `<dialog>` but not `showModal()` or `close()`; these stand-ins do what the panel
// relies on: the `open` attribute and the `close` event.

export function polyfillDialog(): void {
  const proto = HTMLDialogElement.prototype as unknown as Record<string, unknown>;
  proto['showModal'] = function showModal(this: HTMLDialogElement) {
    this.setAttribute('open', '');
  };
  proto['close'] = function close(this: HTMLDialogElement) {
    if (!this.hasAttribute('open')) return;
    this.removeAttribute('open');
    this.dispatchEvent(new Event('close'));
  };
}

/** The open dialog, or an error. */
export function openDialogEl(): HTMLDialogElement {
  const d = document.querySelector<HTMLDialogElement>('dialog[open]');
  if (!d) throw new Error('no open dialog');
  return d;
}
