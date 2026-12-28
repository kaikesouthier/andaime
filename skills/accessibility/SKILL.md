---
name: accessibility
description: Keyboard, focus, screen readers, contrast, target size, motion, form errors. For a new or changed control, dialog, menu, form or colour, or an audit.
---

# Accessibility

The measure is WCAG 2.2 level AA. A stricter number of the project wins. Mend what your task touches; report
a fault elsewhere.

## What comes back most

1. **Wrong structure of the finished page.** The rendered page has one visible `main`, one `h1`, and a different
   `aria-label` on each `nav` if there are several. A `nav` or `div` printed inside `<head>` does not show in the DOM: the
   browser ends the head there and moves the rest into the body. Look at the source:
   `curl -s URL | tr '\n' ' ' | sed 's/<\/head>.*//' | grep -oE '<(nav|div|header|main|p|a)[ >]'` prints nothing.
2. **Only looks like a control.** An action is a `button`, an address is an `a href`. No `tabindex="0"` on something that
   does nothing. Tab through: Enter works at every link and button, Space at every button. Space on a link only scrolls;
   that is right.
3. **State fixed in the markup.** `aria-expanded`, `aria-selected`, `aria-pressed`, `aria-invalid`, `aria-current` come from
   the real state. Operate the control and read the attribute before and after.
4. **Focus that cannot be seen.** The rule is in the stylesheet, but a reset wins or the colour is too pale. Press Tab and
   look at a picture of each stop, in both themes. The ring needs 3:1 against what is beside it. Draw it with `outline`: a
   `box-shadow` is gone in forced colours mode.
5. **Focus that is lost.** When the focused element is removed or gets `disabled`, focus falls to `body`: a deleted row, a
   dialog taken out of the tree while open, a button while it sends. Move focus to the next row, the list's heading or the
   opener. Block a sending button with `aria-disabled` and ignore the second press. Check:
   `document.activeElement` is not `BODY`.
6. **Hidden, but Tab gets there.** A drawer moved aside with `transform` or `opacity: 0`, or a part with
   `aria-hidden="true"`, keeps its links in the order. Use `display: none`, `visibility: hidden` or `inert`. The reverse: a
   stop lies under a fixed header. Set `scroll-padding-top` to its height.
7. **A dialog that lets go.** Use `<dialog>` with `showModal()`. It brings Escape, the way back to the opener and a page
   behind that takes no focus; `<dialog open>` brings none of these. Press Tab more often than there are stops: focus never
   lands on the page behind. In a native dialog it is on `BODY` once per round; that is no fault.
8. **Contrast judged by eye.** Calculate text against the surface it really stands on, in both themes: small print,
   placeholder, tinted boxes, buttons, hover. 4.5:1; 3:1 for text from 24 px, or 18.66 px in bold, and for icons and field
   borders. Disabled controls are exempt. `rgba(0, 0, 0, 0)` where a background was meant is often a token that does not
   exist.
9. **Targets too small.** At least 24 by 24 px at 375 px width. Links in a sentence, controls in the browser's own size
   and targets with enough space around them pass. Pad the usual ones: breadcrumbs, footer lists, page numbers, icons.
10. **A message read twice, never, or always.** One element announces it, with no second live region around it.
    `role="status"` for "saved" or "12 results": the empty element is there first, then the text. `role="alert"` only for an
    error, put in when it happens. In the normal state no alert holds text.
11. **An error without its field.** The text says what is wrong and how to mend it, stands at the field, is tied to it with
    `aria-describedby`, and the field has `aria-invalid="true"`. After sending, focus goes to the first wrong field or to a
    summary. What was typed stays.
12. **Names.** An icon button needs one. `aria-label` on a plain `div` or `span` is not allowed. A name that replaces visible
    text must contain that text, or voice control does not find it.

Also: colour is never the only sign of a state, or of a link in running text. At 320 px width only a table, a map or code
may scroll sideways, in its own box. Nothing forbids zoom. What moves by itself for more than 5 seconds can be stopped,
and `prefers-reduced-motion` is obeyed.

An app without HTML: each control has name, role and state (`accessibilityLabel`, `contentDescription`, `Semantics`) and
48 dp (Android) or 44 pt (iOS); nothing is cut at the largest font size.

## Do not overdo it

No `role` that the element already has. No `role="menu"` for site navigation, as it promises arrow keys. No `tabindex`
above 0. No `aria-label` where the text can be read anyway. Before you change a tag in old code, search styles, scripts
and tests for the old one (`a.btn`, `div.tab`).

## Proof

Run both scripts from `references/measure.md` on the finished page, then operate what you built with keys only. A checker
without findings is no proof. For one changed colour or label, measure its place only. Report pages, widths, themes,
keys, and whether a screen reader was used.

## More

- `references/measure.md`: before you measure: two ready scripts.
- `references/widgets.md`: when you build a menu, dialog, tabs, combobox, tooltip, toast, sortable table, drawer, dragging
  or a change of route.
- `references/forms.md`: when the change has fields, validation, sign-in or several steps.
- `references/wcag.md`: when the task asks for an audit or names WCAG. All criteria, each with a check.
