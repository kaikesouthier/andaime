# Forms, buttons and requests

## What the server really receives

Compare this with what the handler reads. Most forms that "do nothing" fail here.

| You write | The server gets |
|---|---|
| `<form method="post">` | `application/x-www-form-urlencoded`. HTML has no JSON encoding: `enctype="application/json"` falls back to this one. |
| `<form method="put">` or `"delete"` | A GET with all fields in the address, passwords too. HTML knows only `get`, `post` and `dialog`. A hidden `_method` field works only if the server reads it. |
| A form without the project's hidden token | Refused: often 403, in Laravel 419. Copy the field from a neighbour form; the check stays on. |
| A file field without `enctype="multipart/form-data"` | Only the name of the file. |
| `fetch(url, {body: JSON.stringify(x)})` | `text/plain`, until you set `Content-Type: application/json`. |
| `fetch(url, {body: new FormData(form)})` | Multipart. Do not set the content type yourself, or the boundary is missing. |
| Unticked box, `disabled` field, field without `name` | Nothing. The handler sees "not sent", not "false" or "empty". |
| A number or an empty field | Text: `"5"` and `""`. Turn it into the type the handler checks. |
| `<button>` inside a form without `type` | It submits the form. Give every other button `type="button"`. |
| `<input type="date">` | `2026-03-01`, without time or zone. |

Whatever the handler refuses to do without carries `required` in the page, a box for terms or for "yes, delete it" too.
Then the browser stops at the field. Without it the visitor lands on an error page and has to go back. The handler's own
check stays.

Traps with values:

- `new Date('2026-03-01')` is midnight UTC, `new Date('2026-03-01T00:00')` is local midnight. West of UTC the first one
  shows the day before. A filter "to 1 March" that is compared with full timestamps loses that whole day: send the start
  of the next day, or what the handler defines.
- Ids are compared as text on both sides. Numbers above 9007199254740991 change silently in `JSON.parse`; such ids must
  come as strings.

## One submit handler with all its ends

Names, wrapper and error form here are examples: take yours from the handler. If the project has a request helper or a
form component, use that and keep only the branches.

```js
form.addEventListener('submit', async event => {
  event.preventDefault();
  if (button.ariaDisabled === 'true') return;
  button.ariaDisabled = 'true';           // `disabled` would throw away the keyboard focus; style both the same
  showErrors({}); say('');
  try {
    const response = await fetch('/api/keys', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: form.elements.name.value.trim() }),
    });
    const answer = await response.json().catch(() => null); // a 204 or a proxy's error page is no JSON
    if (response.ok && answer?.data?.id) {
      addRow(answer.data);
      say(`Key "${answer.data.name}" was created.`);        // from the answer, not from the cleared field
      form.reset();
    } else if (response.status === 401) goToSignIn();
    else if (answer?.error?.fields) showErrors(answer.error.fields); // beside each field, with aria-invalid
    else throw new Error(`answer ${response.status}`);     // a 500, or a 2xx without the record
  } catch (error) {
    console.error(error);
    say('Something went wrong. Check the list before you try again.'); // it may have been saved
  } finally {
    button.ariaDisabled = null;
  }
});
```

- Print `error.message` or a text of your own, never the object (`[object Object]`) and never `Failed to fetch`.
- After a lost answer or a 502 nobody knows whether the change was made. Load the list again or say so; do not claim
  "not saved", and do not send again by yourself.
- What the answer brings and the person needs (reference, link, date of expiry) stands on the page. A secret that is shown
  once gets a copy button and the sentence that it will not be shown again. It never goes into the address or into
  browser storage.

See that it works. Send the form five times and look after each:

| Send | You must see |
|---|---|
| empty | an error at each required field, nothing sent or a 4xx, focus not lost |
| one wrong value | the error at that field, the other values still there |
| with the server answering 500 | a sentence and a way to try again, values still there |
| twice, quickly | one request in the list, one new record |
| correctly | the message with the real value, and the same page after a reload |

## Actions on rows

Write the states a row can have and the buttons each one gets: running, failed, current, already revoked, being deleted.
A button that makes no sense in a state is not drawn there; if people will look for it, draw it disabled with the reason.

| Action | Before | After |
|---|---|---|
| can be undone (hide, rename, sort) | nothing | the new state |
| hard to undo, costs money, or visitors see it | a question that names the thing and the effect: "Roll back to version 12? Visitors see it at once." The button says the verb, not "OK". | what is true now, from the answer |

Do the second click on purpose: it must do no harm.

## Filters while typing

Wait about 300 ms after the last key, cancel the request before, and draw only the answer that belongs to the last input:

```js
let timer, current;
input.addEventListener('input', () => {
  clearTimeout(timer);
  timer = setTimeout(async () => {
    current?.abort();
    const mine = current = new AbortController();
    try {
      const response = await fetch('/api/items?q=' + encodeURIComponent(input.value), { signal: mine.signal });
      if (!response.ok) throw new Error(response.status);
      const answer = await response.json();
      if (mine === current) draw(answer.data);
    } catch (error) {
      if (mine === current) showFailed();
    }
  }, 300);
});
```

See it: type ten letters fast, count one or two requests. Hold back the first answer: the list still fits the last input.
"Nothing matches the filter" is another text than "nothing here yet".

## Polling

Ask again only after the answer has come (`setTimeout`, not `setInterval`). Stop at an end state and when the person
leaves the page. When asking fails, say that the shown state may be old; do not leave "running" standing as if it were known.

Sources: https://html.spec.whatwg.org/multipage/form-control-infrastructure.html, https://fetch.spec.whatwg.org/,
https://developer.mozilla.org/en-US/docs/Web/API/Window/fetch,
https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Date/parse
