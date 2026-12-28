# Style faults that the browser does not report

## Too wide or cut off at phone width

Find the innermost element that is too wide first (`inspect` in `open-the-page.md` names it). `overflow-x: hidden` on the
page hides the fault and cuts off what stood there; it is no repair. If the content sits in its own scroll box
(`main { overflow-y: auto }`), measure `scrollWidth` there: the page itself can fit all the same.

| Cause | Repair |
|---|---|
| Long id, address or word | `overflow-wrap: anywhere`. In flex, grid and tables `break-word` is not enough: it does not make the smallest width smaller. For an id that may be shortened: `overflow: hidden; text-overflow: ellipsis`, and the full value can be copied. |
| A flex child does not shrink below its content | `min-width: 0` on the child, and on each flex parent between it and the page. |
| A grid column `1fr` does not either | `minmax(0, 1fr)`. |
| Fixed columns that never stack: `repeat(3, 200px)` | `repeat(auto-fill, minmax(min(100%, 16rem), 1fr))`, or one column below a width. |
| A table | Its own box around it with `overflow-x: auto`, or fewer columns, or rows drawn as cards. The most important column and the actions are seen without scrolling. |
| Tabs or a tool row | One line in a box with `overflow-x: auto`, or `flex-wrap: wrap`. Every tab can be reached. |
| A label only for screen readers (`position: absolute`, 1 px) inside a table that scrolls: the page gets wider although nothing sticks out | `position: relative` on the scroll box. |
| `width: 100vw` | `width: 100%`. `100vw` counts the scroll bar where it takes room. |
| `fieldset` around wide content | `min-width: 0`; its default is as wide as its content. |
| Picture, video, `pre` | `max-width: 100%; height: auto`; for `pre` its own scroll box. |

Done when, at 375 px, `document.documentElement.scrollWidth` equals `clientWidth`, nothing is cut off, and each tab,
column and button can be reached. Then look at a middle width once, about 768 px: many layouts break only there.

## A rule that has no effect

| Cause | How to see it |
|---|---|
| The variable is declared nowhere: wrong prefix, missing hyphen, the name from the design file instead of the generated one | `getComputedStyle(element).getPropertyValue('--name')` is empty. The whole declaration then counts as not set, and an earlier rule for the same property does not step in. |
| `var()` in a media query | It never works there. Write the number. |
| The other rule stands outside any `@layer` | Styles outside layers win over styles in layers, whatever the selector. Put yours into the right layer, or outside like the other. |
| `hidden` on an element with `display: flex` or `grid` | It stays visible. Add `[hidden] { display: none !important; }` if the project has no such rule. |
| Class names put together in code: `'btn-' + kind` | Tools that build the stylesheet from the source text do not find them. Write the full names in a table. |

To find names that nobody declares, in the changed files:

```sh
grep -rhoE 'var\(--[A-Za-z0-9_-]+' <changed files> | sed 's/var(//' | sort -u > used
grep -rhoE '(^|[^A-Za-z0-9_-])--[A-Za-z0-9_-]+ *:' <all style files, generated ones too> | grep -oE -- '--[A-Za-z0-9_-]+' | sort -u > declared
comm -23 used declared
```

The output must be empty, apart from names that a script sets and names with a second value in `var(--x, 1rem)`.

## Light and dark

- Find out what changes the theme before you test: the system setting (`prefers-color-scheme`), an attribute or a class
  on `<html>`, or both. Test the way the project does it, and the switch itself.
- Use the names that change with the theme. A hex colour or a name like `--gray-900` in a component stays the same in
  both. Search the diff for `#`, `rgb(`, `white` and `black`.
- `color-scheme: light` and `dark`, set together with the theme, make fields, drop-down lists and scroll bars follow.
- Look at the places that are forgotten: hover, focus, disabled, error text, the row under the pointer, shadows, icons and
  logos as pictures, and what a dialog lays over the page.
- A page that flashes light before it turns dark sets the theme too late. A few lines in the `<head>`, before the styles,
  set the attribute. The skill `visual-design` has them ready, with the colours for a dark theme.

## Behind, covered, not sticking

| You see | Cause and repair |
|---|---|
| A menu lies under the next section, and a bigger `z-index` does not help | A parent with `transform`, `opacity` below 1, `filter` or `position: sticky` makes its own stack, and the number counts only inside it. Raise the parent, or use `<dialog>` with `showModal()` or `popover`: they lie above everything. |
| A `position: fixed` phone menu is only as high as the header | A parent with `transform`, `filter` or `backdrop-filter` is what `fixed` holds on to. Move the menu out of that parent. |
| `position: sticky` does not stick | A parent has `overflow: hidden` or `auto`, or `top` is missing. `overflow: clip` cuts without making a scroll box. |
| The last button is under the phone's address bar | `100vh` is the height without the bar. Use `100dvh`, or `min-height: 100svh`. |
| The jump to `#part` ends under the header | `scroll-margin-top` on the target, as high as the header. |

## Jumps while loading

Give pictures `width` and `height`, and reserve the room for charts, late messages and lists that come later. What shows
only on hover does not exist on a touch screen: put it where it is always seen, or show it under
`@media (hover: none)` too.

Sources: https://developer.mozilla.org/en-US/docs/Web/CSS (pages `overflow-wrap`, `min-width`, `@layer`, `position`,
"Containing block", "Stacking context"), https://html.spec.whatwg.org/multipage/rendering.html
