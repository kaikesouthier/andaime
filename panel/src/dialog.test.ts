import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { UnauthorizedError } from './api.ts';
import { field, openDialog, select } from './dialog.ts';
import { polyfillDialog } from './test/dialog.ts';
import { flush } from './test/page.ts';

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
});

function opener(): HTMLButtonElement {
  const b = document.createElement('button');
  b.textContent = 'Open';
  document.body.append(b);
  b.focus();
  return b;
}

describe('openDialog', () => {
  it('is a labelled modal with the fields, and gives the focus back when closed', () => {
    const b = opener();
    const input = document.createElement('input');
    const d = openDialog(document, {
      title: 'Message builder-17',
      text: 'It reads it next turn.',
      fields: [field('Message', input, 'Plain text.')],
      submit: { label: 'Send', kind: 'ink', run: () => Promise.resolve() },
    });
    expect(d.el.open).toBe(true);
    const title = d.el.querySelector('h2');
    expect(d.el.getAttribute('aria-labelledby')).toBe(title?.id);
    expect(document.querySelector(`label[for="${input.id}"]`)?.textContent).toBe('Message');
    expect(document.getElementById(input.getAttribute('aria-describedby') ?? '')?.textContent).toBe('Plain text.');
    expect(Array.from(d.el.querySelectorAll('.dlg-actions button'), (x) => x.textContent)).toEqual(['Cancel', 'Send']);
    d.el.querySelector<HTMLButtonElement>('.dlg-actions button')?.click();
    expect(document.querySelector('dialog')).toBeNull();
    expect(document.activeElement).toBe(b);
  });

  it('closes on a backdrop click, but not while its action runs', async () => {
    let finish: () => void = () => undefined;
    const run = vi.fn(() => new Promise<void>((r) => (finish = r)));
    const d = openDialog(document, { title: 'Stop?', submit: { label: 'Stop', run } });
    d.el.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    d.el.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    expect(run).toHaveBeenCalledTimes(1);
    expect(Array.from(d.el.querySelectorAll('button'), (b) => b.getAttribute('aria-disabled'))).toEqual(['true', 'true']);
    d.el.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    const cancelBtn = d.el.querySelector<HTMLButtonElement>('.dlg-actions button');
    cancelBtn?.click();
    const cancel = new Event('cancel', { cancelable: true });
    d.el.dispatchEvent(cancel);
    expect(cancel.defaultPrevented).toBe(true);
    // Cancel, Esc and the backdrop all wait for the action to end.
    expect(d.el.open).toBe(true);
    finish();
    await flush();
    expect(d.el.open).toBe(false);

    const other = openDialog(document, { title: 'x', submit: { label: 'y', run: () => Promise.resolve() } });
    other.el.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    expect(other.el.open).toBe(false);
  });

  it('shows a failure and lets the owner try again; a lapsed session just closes it', async () => {
    const run = vi.fn<() => Promise<void>>().mockRejectedValueOnce(new Error('No such cluster.')).mockResolvedValueOnce(undefined);
    const d = openDialog(document, { title: 'x', submit: { label: 'Go', run } });
    const form = d.el.querySelector('form');
    form?.dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    const err = d.el.querySelector<HTMLElement>('.dlg-err');
    expect(err?.hidden).toBe(false);
    expect(err?.textContent).toBe('No such cluster.');
    expect(d.el.querySelector('button')?.getAttribute('aria-disabled')).toBeNull();
    form?.dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(d.el.open).toBe(false);

    const out = openDialog(document, { title: 'x', submit: { label: 'Go', run: () => Promise.reject(new UnauthorizedError()) } });
    out.el.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();
    expect(out.el.open).toBe(false);
  });

  it('runs other actions after the fields are valid', async () => {
    const resume = vi.fn(() => Promise.resolve());
    const input = document.createElement('input');
    input.required = true;
    const d = openDialog(document, {
      title: 'x',
      fields: [field('Name', input)],
      more: [{ label: 'Resume', run: resume }],
      submit: { label: 'Pause', run: () => Promise.resolve() },
    });
    const button = Array.from(d.el.querySelectorAll('button')).find((b) => b.textContent === 'Resume');
    button?.click();
    expect(resume).not.toHaveBeenCalled();
    input.value = 'x';
    button?.click();
    await flush();
    expect(resume).toHaveBeenCalledTimes(1);
  });
});

describe('select', () => {
  it('lists the options and picks the value when it is one of them', () => {
    const s = select([['a', 'A'], ['b', 'B']], 'b');
    expect(Array.from(s.options, (o) => [o.value, o.textContent])).toEqual([['a', 'A'], ['b', 'B']]);
    expect(s.value).toBe('b');
    expect(select([['a', 'A']], 'zzz').value).toBe('');
  });
});
