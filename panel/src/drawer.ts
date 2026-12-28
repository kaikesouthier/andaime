// The navigation drawer on narrow screens: the sidebar slides in over the page. While it is open
// it acts as a modal dialog: the rest of the page is inert, Tab stays inside, and Esc, the close
// button or a click on the backdrop close it and return focus to the menu button.

import { setAttr } from './dom.ts';

const FOCUSABLE = ['a[href]', 'button:not([disabled])', 'input:not([disabled])', '[tabindex]']
  .map((s) => `${s}:not([tabindex="-1"])`)
  .join(', ');

export interface DrawerOptions {
  readonly panel: HTMLElement;
  readonly toggle: HTMLButtonElement;
  readonly close: HTMLButtonElement;
  readonly backdrop: HTMLElement;
  /** Made inert while the drawer is open. */
  readonly outside: readonly HTMLElement[];
  /** Matches while the layout uses the drawer (narrow screens); `null` means always. */
  readonly media: Pick<MediaQueryList, 'matches' | 'addEventListener' | 'removeEventListener'> | null;
  /** Gets `drawer-open`, which stops the page behind from scrolling. */
  readonly root: HTMLElement;
}

export class Drawer {
  readonly #o: DrawerOptions;
  #open = false;

  constructor(opts: DrawerOptions) {
    this.#o = opts;
    setAttr(opts.toggle, 'aria-expanded', 'false');
    setAttr(opts.toggle, 'aria-controls', opts.panel.id);
    opts.toggle.addEventListener('click', this.#onToggle);
    opts.close.addEventListener('click', this.#onClose);
    opts.backdrop.addEventListener('click', this.#onClose);
    opts.media?.addEventListener('change', this.#onMedia);
  }

  get isOpen(): boolean {
    return this.#open;
  }

  open(): void {
    const o = this.#o;
    if (this.#open || (o.media !== null && !o.media.matches)) return;
    this.#open = true;
    this.#render();
    o.panel.ownerDocument.addEventListener('keydown', this.#onKey);
    const first = o.panel.querySelector<HTMLElement>('[aria-current="page"]') ?? this.#focusables()[0];
    first?.focus();
  }

  /** Closes the drawer; focus goes back to the menu button unless the caller moves it. */
  close(restoreFocus = true): void {
    if (!this.#open) return;
    this.#open = false;
    this.#render();
    this.#o.panel.ownerDocument.removeEventListener('keydown', this.#onKey);
    if (restoreFocus) this.#o.toggle.focus();
  }

  dispose(): void {
    this.close(false);
    const o = this.#o;
    o.toggle.removeEventListener('click', this.#onToggle);
    o.close.removeEventListener('click', this.#onClose);
    o.backdrop.removeEventListener('click', this.#onClose);
    o.media?.removeEventListener('change', this.#onMedia);
  }

  #render(): void {
    const o = this.#o;
    const on = this.#open;
    o.panel.classList.toggle('is-open', on);
    o.backdrop.classList.toggle('is-open', on);
    o.root.classList.toggle('drawer-open', on);
    setAttr(o.toggle, 'aria-expanded', on ? 'true' : 'false');
    setAttr(o.panel, 'role', on ? 'dialog' : null);
    setAttr(o.panel, 'aria-modal', on ? 'true' : null);
    setAttr(o.panel, 'aria-label', on ? 'Menu' : null);
    for (const el of o.outside) el.toggleAttribute('inert', on);
  }

  #focusables(): HTMLElement[] {
    return Array.from(this.#o.panel.querySelectorAll<HTMLElement>(FOCUSABLE)).filter((el) => !el.closest('[hidden]'));
  }

  readonly #onToggle = (): void => {
    if (this.#open) this.close();
    else this.open();
  };

  readonly #onClose = (): void => {
    this.close();
  };

  readonly #onMedia = (): void => {
    if (this.#open && this.#o.media !== null && !this.#o.media.matches) this.close(false);
  };

  readonly #onKey = (ev: KeyboardEvent): void => {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      this.close();
      return;
    }
    if (ev.key !== 'Tab') return;
    const items = this.#focusables();
    const first = items[0];
    const last = items[items.length - 1];
    if (!first || !last) return;
    const active = this.#o.panel.ownerDocument.activeElement;
    const inside = active instanceof Node && this.#o.panel.contains(active);
    if (ev.shiftKey && (active === first || !inside)) {
      ev.preventDefault();
      last.focus();
    } else if (!ev.shiftKey && (active === last || !inside)) {
      ev.preventDefault();
      first.focus();
    }
  };
}
