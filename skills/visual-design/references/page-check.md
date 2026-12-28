# Take the pictures and measure the page

## Pictures

If Playwright is there, in the project (`npx --no-install playwright`) or as a Python package (`python -m playwright`):

```sh
for w in 375 768 1440; do for t in light dark; do
  npx --no-install playwright screenshot --viewport-size=$w,900 --color-scheme=$t --full-page --wait-for-timeout=1000 "$URL" /tmp/look-$w-$t.png
done; done
```

- `--color-scheme` sets the theme of the system. If the page has its own switch, press that too: one of the two ways can be broken while the other works.
- Behind a sign-in, use the browser tool in which you are signed in, or `--load-storage=state.json`.
- If the picture ends after one screen although the page goes on, the middle part scrolls by itself: write `$w,3000` in place of `$w,900`.
- To read small text, take one element or one screen height, not the whole page.
- Pictures and this script stay out of the change.

## Measure

Run this in the page (browser tool, console or `page.evaluate`) at each width. It leaves nothing behind. If this file is on disk, cut the script out instead of typing it: `sed -n '/^```js/,/^```$/p' page-check.md | sed '1d;$d' > check.js`. Names without a rule or value are not in it: the script in `open-the-page.md` of the skill `frontend` lists those.

```js
(() => {
  const root = document.documentElement, W = root.clientWidth, all = [...document.body.querySelectorAll("*")];
  const css = e => getComputedStyle(e), box = e => e.getBoundingClientRect(), R = Math.round;
  const seen = e => { const b = box(e); return b.width > 1 && b.height > 1 && e.checkVisibility({ opacityProperty: true, visibilityProperty: true }); };
  const name = e => e.tagName.toLowerCase() + (e.id ? "#" + e.id : "") + [...e.classList].slice(0, 2).map(c => "." + c).join("");
  const words = e => [...e.childNodes].filter(n => n.nodeType === 3 && n.data.trim()), text = e => words(e).map(n => n.data.trim()).join(" ");
  const ink = e => words(e).length ? words(e).map(n => { const r = document.createRange(); r.selectNodeContents(n); return box(r); }) : [box(e)];
  const inScroller = e => { for (let p = e.parentElement; p && p !== document.body; p = p.parentElement) if (/auto|scroll/.test(css(p).overflowX)) return true; };
  const out = { inner: innerWidth, client: W, scroll: root.scrollWidth };
  out.outside = all.filter(e => seen(e) && !inScroller(e)).map(e => [e, Math.min(...ink(e).map(r => r.left)), Math.max(...ink(e).map(r => r.right))])
    .filter(x => x[2] > W + 1 || x[1] < -1).slice(0, 8).map(x => `${name(x[0])} ${R(x[1])}..${R(x[2])}`);
  out.scrollsSideways = all.filter(e => seen(e) && /auto|scroll/.test(css(e).overflowX) && e.scrollWidth > e.clientWidth + 1).map(e => `${name(e)} ${e.scrollWidth} in ${e.clientWidth}`);
  out.cut = all.filter(e => seen(e) && /hidden|clip/.test(css(e).overflowX) && e.scrollWidth > e.clientWidth + 1)
    .slice(0, 8).map(e => `${name(e)} "${e.textContent.trim().slice(0, 30)}" ${e.scrollWidth} in ${e.clientWidth}`);
  const leaf = e => seen(e) && (text(e) || /^(IMG|SVG|VIDEO|CANVAS|INPUT|SELECT|TEXTAREA|BUTTON)$/i.test(e.tagName));
  out.holes = all.filter(e => /grid|flex/.test(css(e).display)).flatMap(e => {
    const row = [...e.children].filter(c => seen(c) && Math.abs(box(c).top - box(e.firstElementChild).top) < 5)
      .map(c => [name(c), Math.max(0, ...[c, ...c.querySelectorAll("*")].filter(leaf).flatMap(ink).map(r => r.bottom))]).sort((a, b) => a[1] - b[1]);
    const gap = row.length > 1 ? R(row.at(-1)[1] - row[0][1]) : 0; return gap > 240 ? [`${row[0][0]} ends ${gap} px above ${row.at(-1)[0]}`] : [];
  });
  const main = document.querySelector("main"), parts = main ? [...document.querySelectorAll("body header, body footer"), ...main.children] : [...document.body.children];
  out.blocks = parts.filter(p => !parts.some(q => q !== p && q.contains(p))).map(p => [p, [p, ...p.querySelectorAll("*")].filter(leaf).flatMap(ink)]).filter(x => x[1].length)
    .map(([p, b]) => [Math.min(...b.map(r => r.top)) + scrollY, name(p), b]).sort((x, y) => x[0] - y[0])
    .map(([top, n, b]) => `${n} x ${R(Math.min(...b.map(r => r.left)))}..${R(Math.max(...b.map(r => r.right)))} y ${R(top)}..${R(Math.max(...b.map(r => r.bottom)) + scrollY)}`);
  const probe = root.appendChild(document.createElement("i")); probe.style.backgroundColor = "Canvas"; const ground = css(probe).backgroundColor; probe.remove();
  const c2d = Object.assign(document.createElement("canvas"), { width: 1, height: 1 }).getContext("2d", { willReadFrequently: true });
  const rgba = (...cs) => { c2d.clearRect(0, 0, 1, 1); for (const c of cs) { c2d.fillStyle = c; c2d.fillRect(0, 0, 1, 1); } return [...c2d.getImageData(0, 0, 1, 1).data]; };
  const lum = c => { const [r, g, b] = c.map(v => (v /= 255) <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
  const sizes = {}, weak = [];
  for (const e of all.filter(e => seen(e) && text(e))) {
    const s = css(e), px = parseFloat(s.fontSize), key = `${px}px ${s.fontWeight}`; sizes[key] = (sizes[key] || 0) + 1;
    const layers = []; let p = e, picture = false;
    for (; p; p = p.parentElement) { const q = css(p); picture ||= q.backgroundImage !== "none"; layers.unshift(q.backgroundColor); if (rgba(q.backgroundColor)[3] === 255) break; }
    if (!p) layers.unshift(ground);
    const a = lum(rgba(...layers)), b = lum(rgba(...layers, s.color)), ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
    if (picture || ratio < (px >= 24 || (px >= 18.66 && s.fontWeight >= 700) ? 3 : 4.5)) weak.push(`${name(e)} "${text(e).slice(0, 24)}" ${picture ? "on a picture or gradient, look" : ratio.toFixed(2)}`);
  }
  return JSON.stringify({ ...out, sizes, weak: weak.slice(0, 12) }, null, 1);
})()
```

## Read the result

- `inner`: the width you asked for? If not, the pictures show another layout. `scroll` larger than `client`: the page scrolls sideways.
- `outside`: reaches past the window. Also found when `overflow-x: hidden` hides it from the scroll width. A menu parked off screen on purpose may stay.
- `scrollsSideways`: fine for a table, tabs or code. If it is `main` or the box around the whole content, look inside it for what is too wide: `outside` and `scroll` do not show it then.
- `cut`: text or content larger than its box. Fine for a row that shortens on purpose and shows the full text elsewhere; a fault for amounts, dates, names of buttons.
- `holes`: neighbours in one row whose contents end more than 240 px apart. Fine if the short one is sticky or a menu.
- `blocks`: where the content of each part starts and ends. Left edges should be equal within 1 px, plus the padding of a card; the steps between one `y` end and the next start show uneven gaps.
- `sizes`: size and weight of text with counts. A size used once or twice is usually a slip.
- `weak`: text below 4.5:1, or 3:1 when large. Disabled controls are exempt. It does not see `opacity` or pictures laid under text by position.

Hover, focus and open menus are not measured: bring the page into that state and run it again.

Sources (read December 2026): https://www.w3.org/TR/WCAG22/#contrast-minimum for the contrast sum and limits; `playwright screenshot --help` for the flags.
