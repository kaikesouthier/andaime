# Light and dark theme

If the project already has a way to switch, use that and go to "What is forgotten". Two ways side by side leave a page half dark.

## One place decides

```css
:root {
  color-scheme: light dark;                     /* nothing chosen: the system decides */
  --ground:  light-dark(#f6f7f5, #121614);
  --surface: light-dark(#ffffff, #1c2220);
  --text:    light-dark(#1b2420, #e8ece9);
}
:root[data-theme="light"] { color-scheme: light; }
:root[data-theme="dark"]  { color-scheme: dark; }
```

- The switch only changes `color-scheme`, and every `light-dark()` follows. Without `color-scheme` on the root, `light-dark()` stays light. It works in browsers since May 2024. If older ones count, write the dark values twice: under `@media (prefers-color-scheme: dark)` for `:root:not([data-theme="light"])`, and under `:root[data-theme="dark"]`.
- `color-scheme` also turns form fields, scroll bars and the empty page dark. Without it a dark page keeps white fields and bars.
- In a shadow, `light-dark()` stands for the colour only: `0 1px 2px light-dark(rgb(0 0 0 / .2), transparent)`.
- Tailwind 4: `dark:` follows the system only. With a switch add `@custom-variant dark (&:where([data-theme=dark], [data-theme=dark] *));`, and then your script must also set the attribute when the system is dark, and again when `matchMedia("(prefers-color-scheme: dark)")` changes, because this rule no longer asks the system.

## Before the first paint

In the head, before the stylesheets:

```html
<script>try{const t=localStorage.getItem("theme");if(t==="light"||t==="dark")document.documentElement.dataset.theme=t}catch{}</script>
```

- In a bundle, in a module or with `defer` it runs too late and the page flashes.
- A content security policy without a nonce or hash blocks this inline script without anything to see on the page. Then use a small file of your own origin, loaded without `defer`, or let the server write the attribute from a cookie.
- If React renders the `html` element on the server, put `suppressHydrationWarning` on that element. It covers this one element only, not its children.

## The switch

Three choices: system, light, dark. "System" removes the stored value and the attribute. If the design has room for two only, start with what the system says. The button shows the state after a reload too.

## Colours in the dark

Do not turn the light values round. An example with measured contrast (take your own hues, keep the relations):

| Role | Light | on ground / surface | Dark | on ground / surface |
|---|---|---|---|---|
| ground | #f6f7f5 | | #121614 | |
| surface | #ffffff | | #1c2220 | |
| text | #1b2420 | 14.8 / 15.9 | #e8ece9 | 15.3 / 13.6 |
| muted text | #55625c | 5.9 / 6.4 | #a3aea8 | 8.0 / 7.1 |
| field border | #7d8a84 | 3.3 / 3.6 | #77847d | 4.7 / 4.1 |
| accent | #0b6b50 | 6.0 / 6.5 | #5cc9a3 | 9.0 / 8.0 |
| danger | #b3261e | 6.1 / 6.5 | #ff9a90 | 8.9 / 7.9 |

- What lies higher is lighter: ground, card, menu. A shadow cannot be seen on a dark ground, so a card or menu needs a lighter surface or a line.
- The accent gets lighter, so the text on a filled button changes from white to nearly black: #0c1a14 on #5cc9a3 is 8.8, white on it is about 2. Make "text on accent" a token of its own.
- Coloured boxes for success, warning and error need dark grounds with light text, not the pale boxes of the light theme.

## What is forgotten

- Logos and drawings with dark lines on a clear ground vanish. Let icons take `currentColor`; give a logo a second version.
- `<source media="(prefers-color-scheme: dark)">` in a picture follows the system, not your switch. With a switch, show one of two pictures by the same attribute.
- Charts and maps drawn by a script read their colours once. Read the tokens again when the theme changes.
- Code blocks, embedded frames, selected rows, hover, focus rings, placeholders, disabled fields.
- Literal `white`, `black` and `rgb(0 0 0 / …)` in older rules: search for them, not only for hex.

## Test

| System | Stored | Expected |
|---|---|---|
| dark | nothing | dark from the first frame |
| light | nothing | light |
| light | dark | dark, also after a reload |
| dark | light | light, also after a reload, fields and scroll bars too |
| changes while open | nothing | the page follows |

Take a picture of each of the first four and run the script of `page-check.md` in both themes: `weak` must hold nothing you cannot explain.

Sources (read December 2026):
https://developer.mozilla.org/en-US/docs/Web/CSS/color-scheme
https://developer.mozilla.org/en-US/docs/Web/CSS/color_value/light-dark
https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Content-Security-Policy
https://tailwindcss.com/docs/dark-mode
https://react.dev/reference/react-dom/client/hydrateRoot
