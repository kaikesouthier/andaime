# A look for something new

Only when the task is to give a product or page its first design, or to replace one. If there is a design, a new page in it must not stand out: stop reading and follow the neighbours.

## 1. Decide from the use, before any style

Answer these from the task, and let each answer decide something you can see:

| Question | Example of an answer | What follows |
|---|---|---|
| Who looks at it, where, for how long? | Staff at a counter, standing, seconds | 20 px text, few things, strong contrast |
| What do they do most often? | Compare 200 rows every day | the table is the page: dense rows, thin lines, no boxes, no big heading above |
| What do only these people have? | Tide times, part numbers, scores | that thing is drawn well and large, and carries the page |
| What do they know already? | Paper forms, a till, a map | order and words as there |

"Modern, clean, friendly" decides nothing. If the brief has only such words, take the answers from the product itself.

## 2. Density

| | Page that sells or explains | Page for reading | Tool used all day |
|---|---|---|---|
| Text | 16 to 18 px | 18 px, line height 1.6 | 14 px, on touch screens 16 |
| Between sections | 64 to 96 px, phone 48 | 48 px | 24 to 32 px |
| Width | content 1100 to 1280 px | one column, 60ch | the whole window |
| Largest heading | 40 to 56 px, phone 30 to 36 | 32 to 40 px | 20 to 24 px |

## 3. Write the tokens first

```css
:root {
  --space-1: 4px; --space-2: 8px; --space-3: 12px; --space-4: 16px; --space-6: 24px;
  --space-8: 32px; --space-12: 48px; --space-16: 64px; --space-24: 96px;
  --size-small: 0.875rem; --size-text: 1rem; --size-3: 1.25rem;
  --size-2: clamp(1.5rem, 1.25rem + 1vw, 2rem); --size-1: clamp(1.875rem, 1.4rem + 2vw, 3rem);
  --font: system-ui, sans-serif; --radius: 6px; --content: 72rem; --edge: clamp(1rem, 4vw, 2rem);
}
body { font: 400 var(--size-text)/1.5 var(--font); }
h1, h2, h3 { line-height: 1.2; text-wrap: balance; }
h1 { font-size: var(--size-1); } h2 { font-size: var(--size-2); } h3 { font-size: var(--size-3); }
p { max-width: 60ch; } /* not li: cards and menus are lists too */
.container { box-sizing: border-box; width: 100%; max-width: calc(var(--content) + 2 * var(--edge)); margin-inline: auto; padding-inline: var(--edge); }
```

- One idea from the subject carries the look: a sea chart for a firm named after an island, doors for a panel of rooms. Its colours follow from it.
- Colours by role, about ten: ground, surface, text, muted text, line, field border, accent, text on accent, danger, success. `references/dark-mode.md` has a measured example for both themes.
- A size made only of `vw` does not grow when people zoom, so keep the `rem` part.
- One container class for header, sections and footer. Without `width: 100%` it shrinks to its content when its parent is a flex column. A section with its own ground is as wide as the window, its content sits in the container.
- One radius for controls and cards. A box inside a rounded box gets the outer radius less the padding, or none.
- One way to lift things: line, or lighter surface, or shadow. Not all three.

## 4. Type

- One family, at most two. The system's own fonts are right for a tool. Weights: 400 for text, 600 or 700 for headings, nothing below 400 at small sizes.
- Set one line with all letters of the product's languages (ą ğ ñ ß ş ž ã й) and look: letters from a second font show at once.
- See that the font arrived: `[...document.fonts].filter(f => f.status === "loaded").map(f => f.family)`. `document.fonts.check()` also says true for a font that does not exist.
- Capital letters with wide spacing only for labels of one to three words, not above every heading.

## 5. The look of generated pages

Signs as of 2026. One of them is no fault; three or more on a page and it looks like all others.

| Sign | Do this instead |
|---|---|
| violet to blue gradient, letters filled with a gradient, glowing spots behind the title | one plain ground and one accent that comes from the subject |
| cream ground, thin serif title, rust-coloured accent, whatever the subject is | the same: take the colour from the thing itself |
| small pill above a centred title, two buttons below, nothing to see | title at the left and the real product beside or under it |
| three equal cards with an icon in a tinted square, again and again | one such row at most; else a table, a numbered way, a real example, one large statement with its proof |
| each section is centred heading, grey sentence, cards | change the build with the content: what is compared becomes a table, what happens in order becomes steps |
| everything in boxes with large radius and soft shadow, coloured bar at the left edge | space and lines; a box only for what can be opened or chosen |
| four big numbers, a row of firms, praise from people nobody knows | only what is true and has a source, otherwise leave the section out |
| everything floats in on scroll and lifts on hover | movement only where it shows a result |
| dark page with neon lines because it is technical | the theme the readers work in |

## 6. Go in this order

1. Make the parts before any page, in one place that pages only use: `page` (the container), `stack`, `row` and `grid` (each gives its children one `gap`; no part has an outer margin), card, button, link, field with label, help and error, alert, table, tabs, menu, badge, empty, loading. Each in every state: rest, focus, off, working, wrong, very long words.
2. Show all of them on one page, in both themes, each with its markup to copy. Whoever builds a page begins there, and adds a missing part there.
3. Build one full section and the header from them, with real content. Look at 375 and 1440 px. Correct the parts, not the section. Then the rest.
4. Three tests on the pictures:
   - Put the name of a firm in another trade in the place of the real one. If nothing looks wrong, the page says nothing of its own: go back to "what do only these people have".
   - Shrink the picture until text cannot be read. You should still see what comes first, second and third, and tell the sections apart.
   - Count the sections with the same build. More than two in a row: rebuild one according to its content.
5. Stop there. An ornament you cannot give a reason for goes out.

Sources (read December 2026):
https://carbondesignsystem.com/elements/spacing/overview/
https://designsystem.digital.gov/components/typography/
https://developer.mozilla.org/en-US/docs/Web/CSS/clamp
https://developer.mozilla.org/en-US/docs/Web/API/FontFaceSet/check
