# Artwork

Everything here is drawn for Andaime: the marks and icons by hand as SVG, the banner and the drawings
as web pages, the panel's pictures from the real panel. There are no stock pictures, no generated
photos, and nobody else's logos.

| File | What it is |
|---|---|
| `mark.svg`, `mark-small.svg` | The mark: an A on its scaffold, half built. The small one is for 16 to 32 px (also `panel/favicon.svg`). |
| `wordmark-dark.svg`, `wordmark-light.svg` | Mark and name, for dark and for light backgrounds. The letters are outlines, no font is needed. |
| `hero.png`, `social-preview.png` | The banner of the README, and the repository's social preview (1280 x 640). |
| `journey-*.png` | How a project comes to be, from the brief to the decisions that are yours. |
| `machines-*.png` | The controller, the workers, the model providers and you: who speaks to whom. |
| `gate-*.png` | How several finished changes land at once, and what happens to the one at fault. |
| `looks-*.png` | The seven agents that look for what no test asks, and what comes of a find. |
| `icons/*.svg` | Ten line icons, 28 px, in a green that reads on white and on dark. |
| `screenshots/*.png` | The panel, dark (`name.png`) and light (`name-light.png`). |
| `demo.webp` | The panel for a quarter of a minute: a question is answered, work lands, a goal starts to work. |

The projects in the pictures, such as *Skerry* (tickets and timetables for small ferries), are made up, and so is
every number in them. The version in the corner is the one of `Cargo.toml`: make them again for a release.

## Make it again

```sh
npm --prefix panel ci           # once
npm --prefix panel run build    # when the panel changed: the pictures show panel/dist
node docs/art/src/render.mjs    # everything; or name some: hero gate screenshots
```

It needs:

- Node 24 or newer.
- A Chromium browser. One that Playwright has put into your cache is found by itself, then an installed
  Chrome or Edge. `ANDAIME_ART_BROWSER` names another.
- Python with Pillow and numpy, for `demo.webp` and to make the PNGs small. `PYTHON` names another one.

Nothing is fetched from the internet. Filming `demo.webp` takes a while: the panel runs eight times
slower meanwhile, so that every picture of it is sharp.

| In `src/` | |
|---|---|
| `render.mjs` | Makes all of it, or what you name |
| `hero.html`, `night.js` | The banner: a scene lit lamp by lamp |
| `journey.html`, `machines.html`, `gate.html`, `looks.html` | The drawings; `drawing.css` and `drawing.js` hold what they share |
| `wordmark.mjs` | The name as outlines, read out of the font |
| `stage.mjs` | Plays the controller for the real panel, with the made-up project |
| `sample/` | The made-up project: its goals, agents and questions, and its own pages |
| `screens.mjs`, `film.py`, `pack.py` | The screenshots, the film, and small PNGs |
| `browser.mjs` | Speaks to the browser |

## Fonts

[Schibsted Grotesk](https://github.com/schibsted/schibsted-grotesk) and
[JetBrains Mono](https://github.com/JetBrains/JetBrainsMono), both under the SIL Open Font License 1.1.
The panel ships them, with their licenses, in `panel/dist/fonts/`.
