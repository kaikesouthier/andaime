# Building one widget

First look for the project's own component, then for the HTML element that does it alone: `dialog`, `details`, `select`,
`input type="checkbox"`, `input type="date"`. Build your own only if the task needs what these cannot do. Then all keys
of its row are part of the work, because the role promises them.

| Widget | Markup | Keys | Fault to look for |
|---|---|---|---|
| Site menu with groups | `nav` > list > `button aria-expanded` + list of links; `aria-current="page"` on the open page | Tab, Enter, Space; Escape closes and goes back to the button | opens on hover only; `role="menu"` |
| Action menu ("...") | `button aria-haspopup="menu" aria-expanded`; `role="menu"` with `role="menuitem"` | opening focuses the first item; arrows move; Tab leaves and closes; Escape back to the button | items are Tab stops; every row's button is called "Actions" without the row's name |
| Accordion | heading > `button aria-expanded`; the panel is hidden when closed | Enter, Space | the heading is inside the button |
| Tabs | `tablist` with a name, `tab aria-selected aria-controls`, `tabpanel aria-labelledby` | one Tab stop; left and right arrow move; next Tab goes into the panel | used for links to other pages: that is a `nav` with `aria-current` |
| Combobox | `input role="combobox" aria-expanded aria-controls aria-activedescendant`; `listbox` with `option aria-selected` | arrow down into the list, Enter takes, Escape closes; focus stays in the input | "no results" and the count are not announced |
| Tooltip | `role="tooltip"`, the trigger has `aria-describedby` | shows on focus too; Escape closes it | vanishes when the pointer moves onto it; holds a link; is the only name of an icon button |
| On/off | `button role="switch" aria-checked`, or a checkbox | Space (Enter too on a button) | the label changes with the state, so it is said twice or wrong |
| Toggle button | `button aria-pressed`, fixed label | Enter, Space | label "Unmute" together with `aria-pressed` |
| Sortable table | `th aria-sort` on the sorted column only, with a `button` in the `th` | Enter, Space | click on the `th`; the arrow sign is part of the name |
| Carousel, ticker | buttons for back, next and pause | Tab, Enter, Space | runs on for more than 5 s without a way to stop it |

If showing a tab's panel needs a request that takes time, let Enter or Space open it, not the arrow.

## Dialog

```html
<dialog id="del" aria-labelledby="del-t">
  <h2 id="del-t">Delete "invoice.pdf"?</h2>
  <p>It cannot be brought back.</p>
  <form method="dialog"><button autofocus>Keep</button> <button id="yes">Delete</button></form>
</dialog>
```

- Open it with `showModal()`, end it with `close()` or a button in `form method="dialog"`. In a component framework call
  `close()` before the element leaves the tree. Removing it while open fires no `close` event and leaves focus on `body`.
- First focus: the harmless button for something that cannot be undone, the first field in a form, the heading with
  `tabindex="-1"` for long text.
- If the button that opened it is gone afterwards (the row was deleted), you must set focus yourself.
- A dialog of your own needs `role="dialog"`, `aria-modal="true"`, a name, `inert` on everything beside it, Escape, and focus
  back. `aria-modal` alone stops no Tab key.
- A drawer or a phone menu that covers the page is a dialog too. A panel beside usable content is not: no `aria-modal`.

## Live messages

| Message | How |
|---|---|
| saved, copied, "12 results", loading finished | `role="status"`, in the page from the start, empty |
| an error nobody waits for (connection lost) | `role="alert"`, text put in when it happens |
| an error after sending a form | focus on field or summary; then no alert as well |
| progress | `progress`; announce start and end, not every percent |
| a chat or log | `role="log"`: new lines only |

- In a component framework `{msg && <div role="status">...}` creates region and text together, and that is often not read. Keep
  the element, change its text.
- `role="alert"` already is a live region. `aria-live` on it or around it can make the text come twice.
- In a framework the same text twice in a row ("Copied", "Copied") changes nothing in the DOM. Empty it in between.
- A toast with a button (Undo) must stay until it is closed or offer the action elsewhere too: a keyboard user needs time
  to get there. An error does not vanish by itself.
- You cannot hear it in a sandbox. You can see that the region existed before, that the text arrived in it, and that it
  has exactly one live region: `el.parentElement.closest('[aria-live],[role=status],[role=alert],[role=log]')` is `null`.

## Where focus goes

| After | Focus |
|---|---|
| deleting a row | next row's button, else the one before, else the list's heading (`tabindex="-1"`) |
| "load more" | the first new item, or stay on the button and announce the number |
| sending, button blocked | keep focus: `aria-disabled="true"` and ignore the second press, instead of `disabled` |
| next step of a wizard | heading of the step |
| new route without a page load | new `document.title`, and focus on the `h1` (`tabindex="-1"`). Next.js announces the title by itself, so there the title is what matters |
| filter, sort, tab | stays |

## Scrolling and dragging

- A box that scrolls sideways (wide table, code) without a link or button inside: `tabindex="0"`, `role="region"` and a name.
  Otherwise the keyboard cannot scroll it in Safari.
- Whatever is dragged (order of a list, slider of your own, map, columns) also works with single clicks: buttons "up" and
  "down", a number field, a "move to" menu. Keys alone are not enough for this rule: it is about people with a pointer.
- Do not act on `pointerdown` or `mousedown`. A person must be able to slide off the button and change their mind.

Sources: https://www.w3.org/WAI/ARIA/apg/patterns/ , https://www.w3.org/WAI/WCAG22/Techniques/aria/ARIA22 ,
https://developer.mozilla.org/en-US/docs/Web/Accessibility/ARIA/Guides/Live_regions
