# WCAG 2.2 AA by number

AA means all 55 criteria of level A and AA. They hold for the full page at every width, and for every page of a
process: a shop whose payment page fails has failed. The table has all of them except video and sound (below).

New in 2.2 (October 2023): 2.4.11, 2.5.7, 2.5.8, 3.2.6, 3.3.7, 3.3.8. Dropped: 4.1.1 (valid markup). 2.4.12, 2.4.13 and 3.3.9
are AAA, so not asked for. Do not report an AAA criterion or a "best practice" of a tool as a failure of AA.

| No. | Level | What it asks | Check |
|---|---|---|---|
| 1.1.1 | A | text for pictures that say something | read each `alt` aloud in place of the picture; `alt=""` for decoration |
| 1.3.1 | A | structure is in the markup | headings are `h1` to `h6`, tables have `th`, groups of fields a `legend` |
| 1.3.2 | A | order in the source makes sense | read the snapshot from top to bottom; `order` and `row-reverse` in CSS are suspects |
| 1.3.3 | A | not by place, shape or colour alone | no "press the round button on the right" without its name |
| 1.3.4 | AA | works upright and sideways | turn the window: 375x812 and 812x375 |
| 1.3.5 | AA | fields about the user are marked | `autocomplete` on name, mail, phone, address |
| 1.4.1 | A | colour is not the only sign | `document.documentElement.style.filter = 'grayscale(1)'`, then look: states, chart lines, errors and links in text still differ |
| 1.4.2 | A | sound that starts by itself | over 3 s: a way to stop it, near the top |
| 1.4.3 | AA | text 4.5:1, large text 3:1 | `measure.js`, both themes |
| 1.4.4 | AA | text at 200 % | window at half its width in CSS px; nothing cut off; no `user-scalable=no` or `maximum-scale=1` |
| 1.4.5 | AA | no pictures of text | text is text; logos are exempt |
| 1.4.10 | AA | no sideways scrolling at 320 px | `sideways` is 0; tables, maps, code may scroll in their own box |
| 1.4.11 | AA | icons, field borders, states, focus 3:1 | compare the colour with what is next to it. A button with readable text needs no border |
| 1.4.12 | AA | text with more space is not cut | put in the style below; look for cut or overlapping text |
| 1.4.13 | AA | what appears on hover or focus | Escape closes it, the pointer can move onto it, it stays until then |
| 2.1.1 | A | all of it works with keys | do each task of the page without a mouse |
| 2.1.2 | A | no trap | Tab gets out of every editor, map and embedded frame |
| 2.1.4 | A | shortcuts of one letter | can be switched off or changed, or work only while their part has focus |
| 2.2.1 | A | time limits | can be extended after a warning (20 s to react), unless over 20 hours |
| 2.2.2 | A | movement over 5 s, content that updates itself | there is a way to pause, stop or hide it |
| 2.3.1 | A | no flashing | at most three flashes in a second |
| 2.4.1 | A | skip what is repeated | `main` and headings are enough. If there is a skip link: first Tab shows it, Enter, next Tab is inside `main` |
| 2.4.2 | A | title | each page has its own, also after a change of route |
| 2.4.3 | A | order of focus | order of `walk.py` = reading order |
| 2.4.4 | A | links say where they go | from their text with its sentence, row or heading; five times "Read more" on cards needs the subject in it |
| 2.4.5 | AA | two ways to a page | menu, search, list of pages; steps of a process are exempt |
| 2.4.6 | AA | headings and labels say what comes | read only the headings, then only the labels: is it clear? |
| 2.4.7 | AA | focus is visible | pictures of `walk.py` |
| 2.4.11 | AA | focus is not fully covered | `COVERED` in `walk.py`, with cookie bar and fixed header there |
| 2.5.1 | A | gestures | what swiping or two fingers do, a single tap does too |
| 2.5.2 | A | nothing happens on pressing down | press, slide off, let go: nothing was done |
| 2.5.3 | A | visible text is in the name | name in the snapshot contains the words on the button |
| 2.5.4 | A | shaking or tilting | a button does the same, and it can be switched off |
| 2.5.7 | AA | dragging | also works with single clicks |
| 2.5.8 | AA | targets 24x24 px | `small` in `measure.js` |
| 3.1.1, 3.1.2 | A, AA | language | `html lang` is the language of this page; a passage in another one has its own `lang` |
| 3.2.1, 3.2.2 | A | no surprise | focus or a choice does not load a page or send a form |
| 3.2.3, 3.2.4 | AA | the same everywhere | menu in the same order on each page, one name for one function |
| 3.2.6 | A | help | contact, chat or help link stand in the same order on each page that has them |
| 3.3.1, 3.3.3 | A, AA | errors | in text, at the field, with the way to mend it |
| 3.3.2 | A | labels | each field has a visible label, and its format is said before the error |
| 3.3.4 | AA | contracts, money, deleting | can be undone, or checked, or looked over first |
| 3.3.7 | A | nothing asked twice | go through the whole process once; a password asked again for safety is exempt |
| 3.3.8 | AA | sign-in | paste and password manager work; no riddle as the only way |
| 4.1.2 | A | name, role, state | snapshot before and after operating |
| 4.1.3 | AA | messages without focus | `role="status"` or `alert`, there before the text |

Video and sound (1.2.1 to 1.2.5): captions for speech, also live; for video a spoken description of what is only seen;
for sound without pictures a transcript.

Style for 1.4.12:

```css
* { line-height: 1.5 !important; letter-spacing: 0.12em !important; word-spacing: 0.16em !important; }
p { margin-bottom: 2em !important; }
```

## How to write a finding

Page and state, element, number, what happens, whom it stops, how to mend it, how you measured. "2.4.7, /login, light:
the ring of the button 'Send' is #CDE on white, 1.4:1; keyboard users do not see where they are." One line for a fault that sits in a
shared component, with the pages it shows on, not one line per page. First what stops a person from finishing, then the
rest. Say what you did not test: real screen readers, real phones, voice control. Do not write that a page "conforms" on the
strength of a tool.

Source: https://www.w3.org/TR/WCAG22/ ; each number is explained at https://www.w3.org/WAI/WCAG22/Understanding/
