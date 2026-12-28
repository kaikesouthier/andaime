// A radio group of buttons (the theme switcher), with the ARIA radio pattern: one tab stop, the
// arrow keys move and select, Home and End jump to the ends.

import { h, setAttr } from './dom.ts';

export interface RadioOption<V extends string> {
  readonly value: V;
  readonly label: string;
}

export interface RadioGroup<V extends string> {
  readonly el: HTMLElement;
  set(value: V): void;
}

export function createRadioGroup<V extends string>(opts: {
  readonly label: string;
  readonly className: string;
  readonly options: readonly RadioOption<V>[];
  readonly value: V;
  readonly onChange: (value: V) => void;
}): RadioGroup<V> {
  const buttons = opts.options.map((o) => h('button', { type: 'button', role: 'radio', 'data-value': o.value }, o.label));
  const el = h('div', { class: opts.className, role: 'radiogroup', 'aria-label': opts.label }, buttons);

  const set = (value: V): void => {
    buttons.forEach((b, i) => {
      const on = opts.options[i]?.value === value;
      setAttr(b, 'aria-checked', on ? 'true' : 'false');
      setAttr(b, 'tabindex', on ? '0' : '-1');
    });
  };

  const pick = (i: number, focus: boolean): void => {
    const o = opts.options[i];
    const b = buttons[i];
    if (!o || !b) return;
    set(o.value);
    if (focus) b.focus();
    opts.onChange(o.value);
  };

  buttons.forEach((b, i) => {
    b.addEventListener('click', () => {
      pick(i, false);
    });
    b.addEventListener('keydown', (ev) => {
      const n = buttons.length;
      let to: number | null = null;
      if (ev.key === 'ArrowRight' || ev.key === 'ArrowDown') to = (i + 1) % n;
      else if (ev.key === 'ArrowLeft' || ev.key === 'ArrowUp') to = (i - 1 + n) % n;
      else if (ev.key === 'Home') to = 0;
      else if (ev.key === 'End') to = n - 1;
      if (to === null) return;
      ev.preventDefault();
      pick(to, true);
    });
  });

  set(opts.value);
  return { el, set };
}
