---
name: visual-design
description: How a page looks. Layout, spacing, type, colour, tables, dark mode. For a new page or part, a changed layout or style, or to judge a screenshot.
metadata:
  for: pages
---

# Visual design

The project's own look comes first. The numbers here are for places where it has none.

## Look at pictures

1. Before the change, take pictures of the page and of a finished neighbour page. After a layout change, also after taking something out: 375, 768 and 1440 px wide, light and dark if there are both.
2. Is the picture real? `innerWidth` is the width you asked for and the styles are there. Use hard test data: a name of 40 letters, an amount in millions, an id without spaces, no rows, one row, many rows.
3. A long full-page picture is shrunk before a model sees it, and small faults vanish. Use it for edges and gaps; for the rest look at pieces one screen high. Parts that fade in on scroll stay empty in it: scroll to the end first.
4. `document.documentElement.scrollWidth` must not exceed `clientWidth`. That alone is no proof: with `overflow-x: hidden`, or when the content scrolls in its own box, the numbers fit while content is out of sight. Never hide overflow to make them fit. `references/page-check.md` has a script that finds what sticks out, is cut, or is too pale.

Answer for each picture. Mend each "no" in what you build or change; an older one elsewhere goes into the report.

- Phone: can every value be read whole, and every action of the wide view be reached? Is there one menu, the phone's, and does the page's own content start on the first screen? Does nothing overlap or run into its neighbour?
- Desktop: do header, sections and footer share the same left and right edge, within 1 px? Do columns side by side end within about 240 px of each other, unless the short one is sticky or a menu? Is no block left alone beside an empty half? Are cards of one group equally high, their buttons on one line, none alone in the last row? A page only meant for reading may stay one centred column.
- All: shrunk to a quarter, does the title or the main action still stand out first? Is there at most one kind of filled main button in a view, and does all that can be pressed look like it? Do title height, side margins and heading sizes match the neighbour page?

## Use what the project has

- Find the tokens (`grep -rnE '^\s*--[a-z]' --include='*.css' --exclude-dir=node_modules .`, or the theme file) and the shared button, card, table, field, tabs, alert and container before you write a style. If one lacks something, extend it there, not on your page.
- Then search your own additions. `git diff` leaves out new files until you `git add -N` them; name the base branch if you have committed:
  `git diff -U0 | grep -nE '^\+.*(#[0-9a-fA-F]{3,8}\b|(rgb|hsl|oklch)a?\(|style=|[0-9]px)'`
  Each hit becomes a token or shared class. Allowed: what the project itself writes out, such as 1px lines and breakpoints, and values that come from data, such as the length of a bar.
- Choose tokens by role (surface, muted text, border). A name with `light`, `dark` or a shade number in it is right in one theme only, unless the project switches it.
- A class without a rule and a token without a value give no error, the style is just missing. The script in the skill `frontend`, `references/open-the-page.md`, lists both. Tailwind never generates names put together from pieces (`"text-" + tone`): write them whole.
- The switch for dark mode must really set what the stylesheet asks for. Try system dark with nothing stored, then the switch, then a reload.

## Layout that holds

- Write `minmax(0, 1fr)`, not `1fr`, and give flex children that hold text or a table `min-width: 0`. Otherwise one long word pushes the page sideways. A wide table scrolls in its own box.
- Ids, addresses and links: `overflow-wrap: anywhere`, not `break-word`, which does not let a grid or flex child shrink. Not on whole tables: names break into single letters.
- Space shows what belongs together: inside a group at most half of the space between groups, and a heading nearer to its own text than to the text above.
- After taking a part out, look at the place: double gap, two equal grounds that now touch, a column count that no longer fits, a menu entry that points to nothing.

## Numbers if the project has none

- Text 16 px (14 px in a dense tool for the mouse) with line height 1.5, headings 1.1 to 1.3. Lines of 45 to 75 letters: `max-width: 60ch` gives about 70, because `ch` is the width of a zero.
- Each heading level at least 1.2 times the next one, and at most six sizes on a page.
- Spaces only from 4, 8, 12, 16, 24, 32, 48, 64, 96 px. Side margin 16 px on a phone, 24 to 32 px above.
- Contrast 4.5:1 for text, 3:1 from 24 px and for field borders and icons with a meaning, measured in both themes.
- One accent colour, for what can be pressed. Red, amber and green only for states, always with a word or a sign.
- Figures that are compared stand right-aligned, their column heading too, with `font-variant-numeric: tabular-nums`.

## More

- `references/page-check.md`: when you take pictures or measure a page.
- `references/parts.md`: when you build a table, cards, header, footer, form, empty state, pictures or icons.
- `references/dark-mode.md`: when a theme or its switch is added, or colours fail in one theme.
- `references/new-look.md`: when there is no design yet, or a page looks like any generated page.
