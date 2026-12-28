---
name: frontend
description: Pages that work in the browser, with real data, states and forms. For any change to markup, styles, page scripts or the build that serves them.
metadata:
  for: "pages"
---

# Frontend

The work is done when the built page, opened the way its visitor opens it, shows the new part with real values and every
control on it works. Most pages that came back had never been seen in that state.

## Before you write

- **Read the server side, do not guess it.** Open the route's handler and its shared response helper. Call the route on
  your test instance once for a success and once for an error, and copy field names, nesting, types, method and body
  format from there. Often missed: a wrapper around the data (`{"data": {...}}`) and where the error text stands. A list
  that is always empty, a column of "-", a 400 or 405 on a normal click are the signs of a guess.
- **Get data as the neighbour pages do**, through the project's request helper. A page that imports a store or a route
  file skips the sign-in, owner and input checks; a call written anew often forgets the session and gets 401.
- **Take class and variable names from the stylesheet that is served.** The browser says nothing about a class without a
  rule or a `var(--x)` nobody declares. Use the project's button, card, table and field before you make your own.
- **No build step?** Then browsers get the script as you write it: use the language level of the scripts beside it.
- Is a route or value you need not there? Report it. Never fill the gap with sample data in the page.

## While you write

- **Data from the network has four states:** loading, empty, failed with a way to try again, full. Failed is not empty:
  "nothing here yet" after a 500 tells people their data is gone. `fetch` does not throw on 4xx or 5xx, so check
  `response.ok`. If the route answers in pages, the rest can be reached too.
- **Show only what the answer says.** No fixed status, no `?? whatTheUserTyped`, no address worked out from an id. If a
  value is missing that should be there, say "unknown" and block the action that needs it. An optional one is just empty.
- **Values are text, not markup.** `textContent` or the template's own escaping, never `innerHTML` with data in it. A
  record named `<b>x</b>` must show exactly these letters.
- **A control works or is not there,** also for an account with fewer rights. It gets a 2xx answer or changes something
  visible, and what it saves is still there after a reload. Link only to addresses that answer.
- **An action is a `button`, an address an `a href`,** each field has a `label`, Tab shows where you are.
- **While a request runs** a second press does nothing. Then an error stands at its field, typed values stay, and
  success is drawn from the server's answer.
- **An action that is hard to undo or changes what others see** says first what will change and afterwards what is true.
  Leave it out where it makes no sense, such as "roll back" on the running version. Small undoable actions get no question.
- **A public page can be read without scripts:** content and navigation stand in the HTML, and nothing waits hidden for
  a script. An app behind a sign-in may need its scripts.
- **At phone width** columns stack, wide tables scroll in their own box or become cards, long ids wrap.
- **Values are written for people:** dates, sizes and money in the page's language, a name and not an internal id, a small
  price never rounded to zero, and a size says of what: "4 GB memory".

## Look at it

1. Make the production build, if there is one, from exactly what you hand in (a clean checkout shows files that git does
   not know). Start it and sign in as the account that owns the example data. The data must contain the case in which
   the new control appears.
2. Open the exact address of the task at 375 and 1440 px, after a layout change also at 768, in each theme there is.
   Check the final address, the console and failed requests.
3. Look at every picture and name the new thing and a value in it ("order 4711, 12.50"). A sign-in page, an error box, a
   spinner, an empty list or a page without styles means not done: repair that first.
4. Use each new control once, reload, and see that what it saved is still there. Send a form once with a wrong value.
5. Let the request fail once and look again.
6. Changed a shared style or component? Search for its users and open two other pages that have it. In the diff of a
   shared file every removed line is meant.

A changed word or colour needs only steps 2, 3 and 6. If the page still does not open after a real try, write that
nobody has seen it and what stopped you. If you cannot look at pictures, read the visible text and what the script in
`references/open-the-page.md` finds, and say so. Report address, widths, themes and what you clicked. Probe scripts,
pictures and saved sessions stay out of the change.

Next to this: `visual-design`, `accessibility`, `texts`.

## More

- `references/open-the-page.md`: the page has no styles, leads back to sign-in, shows 502 or an empty list; and a script
  that takes the pictures and finds undefined names, dead links and overflow.
- `references/forms-and-requests.md`: you build a form, a button that sends something, an upload, a filter or polling.
- `references/css-traps.md`: something is too wide, cut off, behind another part, or wrong in one theme.
- `references/next-react.md`: the project uses React or Next.js.
