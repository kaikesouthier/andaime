# Tables, cards, header, forms and other parts

Use the project's own part if there is one. Go to the section you need.

## Tables

- Words left, figures right, each column heading aligned like its column. Same number of decimals in a column, the unit in the heading, dates in one form with `white-space: nowrap`.
- Rows of 44 px or more where people touch, 32 to 40 px in a dense tool for the mouse. Thin lines between rows are enough: no stripes, frame and lines together.
- Do not stretch three short columns over 1200 px: the eye loses the row. Let the table be as wide as its content, or give the room to the column with text.
- On a phone, choose by what people do with it:

| Use | On the phone |
|---|---|
| up to three short columns | leave it as it is |
| people look for one row and read it | each row becomes a block: name and main figure on the first line, the rest below as label and value, the action at the end |
| people compare figures across columns | the table scrolls in its own box, the first column stays |

- The column that stays needs `position: sticky; left: 0` and a solid ground, or the others shine through. Cut the next column visibly at the edge, so that one sees there is more.
- Never hide a column on the phone without another way to its value, and never the action.

## Cards

- A card is for one of several equal things that is opened or chosen as a whole. A paragraph, a form or a list of settings needs a heading and space, no box. No card inside a card.
- With a fixed number the columns must divide it: four are 4, 2, 1 columns and never 3 + 1; six are 3, 2, 1; five are better a list, or two wide and three narrow. With changing data a last row that is not full is normal and stays at the left.
- By width: `grid-template-columns: repeat(auto-fill, minmax(min(100%, 18rem), 1fr))`. Without `min(100%, …)` it sticks out on small phones. `auto-fit` in its place blows up one or two cards over the whole width.
- All cards of a group have one size, in every row: `grid-auto-rows: 1fr`. A card with more in it than the others (sold out, with a form) makes them all higher: show one button there that opens the form.
- Equal heights come from the grid. Buttons on one line: the card is a flex column and the button has `margin-top: auto`. To align titles and texts across cards of different length, use `grid-template-rows: subgrid` (all browsers since September 2023).

## Header, side menu, footer

- One line, 56 to 72 px high, on a phone at most 64. If the entries do not fit on one line in the longest language, the menu button comes at that width, whatever the usual breakpoint is.
- Look 1 px below and 1 px above the breakpoint: exactly one of the two menus must be there.
- A sticky header covers the heading a link jumps to. Set `scroll-padding-top` on `html` to its height plus 16 px.
- Sign-in, sign-up and payment pages carry only the name and one way back, unless the project does it otherwise.
- A side menu of 220 to 280 px folds away when the content beside it would get less than about 600 px. Then the content takes the whole width, with no empty strip.
- Short page: the footer stands at the bottom of the window. `body { min-height: 100svh; display: flex; flex-direction: column }` and `main { flex: 1 }`. A centred container that is a direct child now needs `width: 100%`, or its auto margins shrink it to its content.

## Forms

- One column. A field is about as wide as what goes in: a postcode does not get 600 px. Label above the field, hint between label and field or directly below, 8 px or less away; 20 to 24 px to the next field.
- Fields and the button beside them have the same height, 40 to 48 px.
- Form 480 to 640 px wide. A sign-in form stands in the middle of the window. In an app it starts at the left edge of the page title; if more than half the window stays empty, put what helps there (summary, price, explanation) or centre the whole page, title included. Do not invent filler.

## Empty, one, many

- The empty state stands where the first row would be: one sentence what will be here, not the heading once more, and the action that fills it. If a filter found nothing, say that and offer to clear it.
- One entry must not be blown up to full width, and thirty must not push the main action out of reach.

## Text and controls

- Long names: wrap to two lines, or shorten with an ellipsis if the full text can be reached by touch too. Never shorten an amount, a date or the end of an id that tells two apart.
- Buttons do not break into two lines: shorten the text or let the row wrap. Test with the longest language.
- Tabs that do not fit scroll sideways in their own line or become a select, they do not shrink.

## Pictures

- Each place has a fixed shape (`aspect-ratio`) and `width` and `height` on the element, so nothing jumps. `object-fit: cover` cuts: check the face or product with a tall and a wide picture and set `object-position`. Logos get `contain`.
- The file has about twice the pixels of its place on the page. A small one drawn large is blurred: compare `naturalWidth` with the width on the page.
- Text on a photo needs a solid or dark layer between. Measure at the brightest spot under the text, at both widths, because the crop changes.
- No grey boxes, stock smiles or drawings without meaning to fill room. If there is no real picture, show the real thing: the screen, the table, the code, the map.

## Icons

- One set, one line thickness, sizes 16, 20 or 24 px, colour from `currentColor`, `flex-shrink: 0`, 8 px to the text and centred on its line.
- An emoji looks different on every system and ignores the colours of the page, so it is no icon.
- An icon must save reading: status, file type, a known tool. One beside every heading says nothing: leave it out.

Sources (read December 2026):
https://design-system.service.gov.uk/components/table/
https://developer.mozilla.org/en-US/docs/Web/CSS/CSS_grid_layout/Subgrid
