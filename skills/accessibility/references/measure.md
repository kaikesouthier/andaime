# Measuring a page

Keep both scripts outside the project. Give them the finished page, signed in, with real content.

If the project already has axe-core, run it with `withTags(['wcag2a','wcag2aa','wcag21a','wcag21aa','wcag22aa'])`.
Without `wcag22aa` its target size rule stays off (axe-core 4.14, 2026). Its `incomplete` list is undecided,
not passed.

## 1. `measure.js`: structure, contrast, sizes

Paste it into the console, or give its text to `page.evaluate`. Run it at 375 px and at desktop width, in light and
dark, and with menu, dialog and errors open: it only sees what is shown.

```js
(() => {
  const MIN = 24; // or the project's bigger number
  const cx = document.createElement('canvas').getContext('2d');
  const rgba = c => { cx.clearRect(0, 0, 1, 1); cx.fillStyle = c; cx.fillRect(0, 0, 1, 1);
    const d = cx.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; };
  const over = (f, b) => [0, 1, 2].map(i => f[i] * f[3] + b[i] * (1 - f[3]));
  const lum = c => [0.2126, 0.7152, 0.0722].reduce((s, k, i) => { const v = c[i] / 255;
    return s + k * (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4); }, 0.05);
  const shown = e => e.checkVisibility({ visibilityProperty: true, opacityProperty: true })
    && e.getBoundingClientRect().width > 1;
  const all = q => [...document.querySelectorAll(q)].filter(shown);
  const name = e => (e.getAttribute('aria-label') || e.innerText || e.name || e.id || '').trim().slice(0, 40);
  const root = document.documentElement, probe = root.appendChild(document.createElement('i'));
  probe.style.background = 'Canvas';
  const page = rgba(getComputedStyle(probe).backgroundColor); probe.remove();
  const contrast = {}, look = new Set();
  const check = (e, color) => {
    const layers = []; let fade = 1, solid;
    for (let p = e; p; p = p.parentElement) { const s = getComputedStyle(p); fade *= s.opacity;
      if (solid) continue;
      if (s.backgroundImage !== 'none' || p.ownerSVGElement) return look.add(name(e));
      const b = rgba(s.backgroundColor); layers.push(b); solid = b[3] === 1; }
    const bg = layers.reduceRight((b, f) => over(f, b), page), f = rgba(color); f[3] *= fade;
    const [a, b] = [lum(over(f, bg)), lum(bg)], ratio = Math.max(a / b, b / a);
    const s = getComputedStyle(e), px = parseFloat(s.fontSize);
    const need = px >= 24 || (px >= 18.66 && s.fontWeight >= 700) ? 3 : 4.5;
    if (ratio < need) contrast[`${color} on rgb(${bg.map(Math.round)})`] = `${ratio.toFixed(2)}, needs ${need}: ${name(e)}`;
  };
  const texts = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  while (texts.nextNode()) { const e = texts.currentNode.parentElement;
    if (texts.currentNode.data.trim() && shown(e) && !e.closest(':disabled,[aria-disabled=true]'))
      check(e, getComputedStyle(e).color); }
  all('input:enabled,textarea:enabled').forEach(e => { check(e, getComputedStyle(e).color);
    if (e.placeholder) check(e, getComputedStyle(e, '::placeholder').color); });
  const small = all('a[href],button,input,select,textarea,summary,[role=button],[role=tab],[role=menuitem],[tabindex="0"]')
    .filter(e => !e.disabled).flatMap(e => {
      const r = (/^(checkbox|radio)$/.test(e.type) && e.labels[0] || e).getBoundingClientRect();
      return r.width < MIN || r.height < MIN ? `${Math.round(r.width)}x${Math.round(r.height)} ${name(e)}` : []; });
  return { main: all('main,[role=main]').length, h1: all('h1').map(name), headings: all('h1,h2,h3,h4,h5,h6').map(e => e.tagName[1]).join(' '),
    navs: all('nav,[role=navigation]').map(e => e.ariaLabel || e.getAttribute('aria-labelledby') || 'no name'),
    alerts: all('[role=alert],[aria-live=assertive]').map(name).filter(Boolean), lang: root.lang, title: document.title,
    sideways: root.scrollWidth - root.clientWidth, contrast, look: [...look], small };
})()
```

- `contrast`: every pair below the limit, once. `look`: text over a picture or gradient; judge the worst spot in a
  screenshot. A picture that is a neighbour of the text, not its parent, is missed.
- `small`: links in a sentence and controls in the browser's own size do not count. Others pass if a circle of 24 px
  around their middle touches no other target or such circle.
- `sideways` must be 0, also at 320 px width.
- Not measured: hover colours, icons and field borders (3:1).

## 2. `walk.py`: the keyboard

Real key presses, because `focus()` and `click()` in a script hide the faults. `python walk.py URL light 1280 [state.json]`:
the last is a session saved with `context.storage_state(path=...)` after signing in; never commit it.

```python
import base64, sys
from playwright.sync_api import sync_playwright
url, theme, width, *session = sys.argv[1:]
STOP = """async () => { const e = document.activeElement, box = () => e.getBoundingClientRect();
  for (let n = 0, at; n < 20 && at !== (at = box().x + box().y); n++) await new Promise(r => setTimeout(r, 100));
  const r = [...e.getClientRects()].find(r => r.width > 1) || box(), x = Math.max(0, r.x - 6), y = Math.max(0, r.y - 6),
    width = Math.min(innerWidth, r.right + 6) - x, height = Math.min(innerHeight, r.bottom + 6) - y,
    top = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
  return { tag: e.tagName, name: (e.ariaLabel || e.innerText || e.id).trim().slice(0, 40), clip: { x, y, width, height },
    covered: !top || !(e.contains(top) || top.contains(e)), seen: width > 0 && height > 0 } }"""
DIFF = """async shots => { const [a, b] = await Promise.all(shots.map(async s => {
    const i = new Image(); i.src = 'data:image/png;base64,' + s; await i.decode();
    const c = new OffscreenCanvas(i.width, i.height).getContext('2d'); c.drawImage(i, 0, 0);
    return c.getImageData(0, 0, i.width, i.height).data; }));
  const lum = (d, i) => [0.2126, 0.7152, 0.0722].reduce((s, k, n) => { const v = d[i + n] / 255;
    return s + k * (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4); }, 0.05);
  let strong = 0, best = 1;
  for (let i = 0; i < a.length; i += 4) { const q = lum(a, i) / lum(b, i), r = Math.max(q, 1 / q);
    best = Math.max(best, r); if (r >= 3) strong++; }
  return [strong, best]; }"""
with sync_playwright() as p:
  browser = p.chromium.launch()
  page = browser.new_page(viewport={"width": int(width), "height": 800}, color_scheme=theme,
                          storage_state=session[0] if session else None)
  calc = browser.new_page()
  page.goto(url)
  shot = lambda c: base64.b64encode(page.screenshot(clip=c, animations="disabled")).decode()
  for i in range(200):
    page.keyboard.press("Tab")
    s = page.evaluate(STOP); c = s["clip"]
    if s["tag"] == "BODY": print("once round"); break
    note = "COVERED" if s["covered"] else ""
    if s["seen"] and s["tag"] != "IFRAME":  # blur() there restarts the walk
      on = shot(c); page.evaluate("document.activeElement.blur()"); off = shot(c)
      strong, best = calc.evaluate(DIFF, [on, off])
      note += f" {best:.1f}:1" + (" FOCUS NOT SEEN" if strong < c["width"] else "")
    print(i, s["tag"], s["name"], note)
```

- `FOCUS NOT SEEN`: fewer pixels changed by 3:1 than a line under the element has. A thin underline or a mark at the
  side is flagged too and may do: look first.
- `COVERED`: under a fixed header, off the screen, or in a closed drawer.
- The order of the lines must match the reading order. The script opens nothing: do that by hand.
- A theme that hangs on a class or a stored value is set there, not with `light` or `dark`.

## 3. What a screen reader is given

`print(page.locator("body").aria_snapshot())` lists roles, names and states (Playwright 1.49 or newer;
`page.accessibility` is gone since 1.57). A button without a name is a bare `- button`. Take it before and after you
operate a control: `[expanded]`, `[checked]`, `[selected]`, `[pressed]` must follow. Read `aria-current`,
`aria-invalid` and descriptions yourself.

Sources: https://www.w3.org/TR/WCAG22/ and https://playwright.dev/docs/aria-snapshots
