import { afterEach, describe, expect, it } from 'vitest';
import { checkForm, formField, textArea, textInput } from './form.ts';

afterEach(() => {
  document.body.replaceChildren();
});

describe('form fields', () => {
  it('label their control and describe it with the hint', () => {
    const f = formField('Name', textInput('x'), 'a-z only');
    document.body.append(f.el);
    const label = f.el.querySelector('label');
    expect(label?.htmlFor).toBe(f.control.id);
    expect(f.control.getAttribute('aria-describedby')).toBe(`${f.control.id}-hint`);
    expect(f.control.hasAttribute('aria-invalid')).toBe(false);
    expect(f.el.querySelector<HTMLElement>('.fld-err')?.hidden).toBe(true);
  });

  it('show an error under the control, read with it, until the next keystroke', () => {
    const f = formField('Name', textInput());
    document.body.append(f.el);
    f.setError('Give a name.');
    const err = f.el.querySelector<HTMLElement>('.fld-err');
    expect(err?.hidden).toBe(false);
    expect(err?.textContent).toBe('Give a name.');
    expect(f.control.getAttribute('aria-invalid')).toBe('true');
    expect(f.control.getAttribute('aria-describedby')).toBe(err?.id);
    f.control.dispatchEvent(new Event('input'));
    expect(err?.hidden).toBe(true);
    expect(f.control.hasAttribute('aria-invalid')).toBe(false);
    expect(f.control.hasAttribute('aria-describedby')).toBe(false);
  });

  it('are checked together: the first wrong one takes the focus, and nothing is sent', () => {
    const a = formField('A', textInput());
    const b = formField('B', textArea());
    const c = formField('C', textInput());
    document.body.append(a.el, b.el, c.el);
    expect(() => {
      checkForm([
        [a, null],
        [b, 'Wrong b.'],
        [c, 'Wrong c.'],
      ]);
    }).toThrow('2 fields need a change.');
    expect(document.activeElement).toBe(b.control);
    expect(a.control.hasAttribute('aria-invalid')).toBe(false);
    expect(() => {
      checkForm([
        [b, null],
        [c, 'Still wrong.'],
      ]);
    }).toThrow('One field needs a change.');
    expect(b.control.hasAttribute('aria-invalid')).toBe(false);
    expect(() => {
      checkForm([[c, null]]);
    }).not.toThrow();
  });

  it('make inputs with their value', () => {
    expect(textInput('v', { maxlength: 5 }).maxLength).toBe(5);
    const t = textArea('a\nb', 3, true);
    expect(t.value).toBe('a\nb');
    expect(t.rows).toBe(3);
    expect(t.className).toBe('inp mono');
    expect(t.getAttribute('spellcheck')).toBe('false');
  });
});
