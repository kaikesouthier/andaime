# Forms and errors

Use the project's own field component first and check that it does the following. If it does not, mend it there, when the
task allows it, not in one page.

## One field

```html
<label for="pin">Code from the letter</label>
<p id="pin-hint">6 digits, at the top right.</p>
<p id="pin-err" class="error">Enter 6 digits. You entered 5.</p>
<input id="pin" name="pin" inputmode="numeric" required
       aria-describedby="pin-hint pin-err" aria-invalid="true">
```

- Without an error the error text is not in the page (or empty) and `aria-invalid` is missing or `false`. An empty
  required field is not invalid before anything was sent.
- An id in `aria-describedby` that does not exist fails without a word. Check in the console that nothing comes back:
  `[...document.querySelectorAll('[aria-describedby]')].filter(e => e.getAttribute('aria-describedby').split(/\s+/).some(i => !document.getElementById(i)))`.
  Ids must also differ when the same form stands on the page twice.
- A placeholder is no label and no place for the format: it goes away with the first letter. Say the format in the hint.
- Say in words which fields are required (or which are optional, if that is fewer). A star alone needs its meaning above the
  form.
- Radio buttons and checkboxes that belong together: `fieldset` with the question in `legend`. Their error is tied to the
  `fieldset`.
- `inputmode="numeric"` for codes and card numbers, `type="tel"` for phones. `type="number"` only for real amounts: its
  value can change when someone scrolls while it has focus.
- Data about the user gets its `autocomplete` name: `name`, `given-name`, `family-name`, `email`, `tel`,
  `street-address`, `postal-code`, `country`, `organization`, `bday`, `username`. Not for data about somebody else, such as
  a new team member.

## When something is wrong

1. Check when the form is sent, or when a field is left. Not at each key: the error is then read out while the person
   is still typing. Once a field has an error, taking it away while they type is fine.
2. The server's answer lands at its field as well, not only in a general line on top. Test with a value that only the
   server refuses, such as a name already taken.
3. One or two fields: focus goes to the first wrong one. A long form or several errors: a summary at the top of `main`,
   heading "There is a problem", each error a link to its field, in the order of the fields, in the same words as at the
   field. Focus goes to the summary (`tabindex="-1"`). Take one of the two ways, and no `role="alert"` on top of it.
4. If the page is loaded anew with errors, its `title` begins with "Error:".
5. All that was typed is still there. Exceptions: passwords, card data.
6. The text names the way out. "Enter a date after 1 March 2027", not "Invalid input". For a failed sign-in do not say
   which of the two was wrong; that error stands above both fields.
7. Own errors need `novalidate` on the `form`. Without it the browser's bubble comes first: one error at a time, in the
   browser's language, gone after a moment. If the whole project uses the bubble, stay with it and build no second kind.

## The send button

- Leave it usable while fields are empty. A grey button does not say what is missing; the errors do.
- While sending: `aria-disabled="true"`, ignore the second press, and put "Sending" into a `role="status"`. With `disabled` the
  focus is lost. The server still has to take care of double sending: open `backend`.
- Enter in a text field sends the form. That needs a real `form` and a button of type `submit`. Other buttons in the form get
  `type="button"`, or they send it as well.
- Choosing in a `select` or ticking a box does not load a new page or send the form by itself.

## Sign-in, codes, time limits

- `autocomplete="username"` with `current-password`, and `new-password` where one is chosen. Paste is never blocked.
- A code sent by mail or phone: one field with `autocomplete="one-time-code"`. With six boxes, a paste into the first must
  fill all six.
- No riddle, sum or picture text as the only way in. A password field that can be filled by a password manager is fine.
- "Show password" is a `button type="button"` with `aria-pressed` and a fixed label.
- A time limit under 20 hours: warn before the end, give at least 20 seconds to extend it with one simple press. What was
  typed survives a new sign-in.

## Several steps, and things that cannot be undone

- What was entered in one step is not asked again in a later one: fill it in or let it be picked ("same as billing address").
  Asking for the password again before a risky step is allowed; leave it in.
- The step is in the `h1` or `title` ("Payment, step 2 of 3"), and focus goes to that heading.
- For payments, contracts and deleted data one of these is needed: it can be undone, it is checked and can be corrected,
  or there is a page to look over it before the last button.

## Test it with keys only

Send it empty. Where is focus? Read the snapshot of the page: is the error there, and tied to the field? Mend one field, send
again: the first error is gone, the next one has focus. Then fill in all fields and send with Enter. Is the success
said in a `role="status"`, or is there a new page with its own title?

Sources: https://www.w3.org/WAI/WCAG22/Techniques/aria/ARIA21 , https://design-system.service.gov.uk/components/error-summary/ ,
https://html.spec.whatwg.org/multipage/form-control-infrastructure.html (names for `autocomplete`)
