# Get the page open, take the pictures, find what is broken

## What you see and where to look

| You see | Look at |
|---|---|
| No styles | `curl -s -o /dev/null -w '%{http_code} %{content_type}\n' <address of the CSS>`. 404: the build does not copy the files to where they are served, or `/assets/...` is wrong below a sub-path. 200 with `text/html`: the server answers unknown paths with the start page. |
| Back at the sign-in page | Is the session cookie kept? A `Secure` cookie is dropped on `http://`, except on localhost and, in Chromium, 127.0.0.1. Those two are different hosts: sign in and open the page under the same one. Do not weaken the cookie for a picture. |
| 502, "fetch failed" | The process that makes the call has no address for the backend, or a wrong one. For a page drawn on the server that is the web server. |
| 200, but an empty list | Ask the API with the same session. Records there: the page reads the wrong level of the answer. None there: the example data belongs to another account, or a filter hides it. |
| The old page | An old server holds the port, or runs on while the build below it was replaced (its script files then give 404). Stop it, build, start. Do visitors keep an old script or style? Its address did not change: raise the version in it as the project does. |
| Works in development only | Values such as `VITE_*` and `NEXT_PUBLIC_*` are fixed when the build runs; setting them at the start is too late. `vite build` does not check types: run `tsc --noEmit` as well. |
| Works on localhost only | `navigator.clipboard` and `crypto.randomUUID` do not exist on plain `http://` with another host. |

## Example data

- Make it through the product or its API where you can, for the account that signs in. Then ask the API with that session
  for the record.
- One record for each state a control depends on (running, failed, already revoked), one very long name, one big and one
  zero amount. A seed script that cannot write a record stops with an error.

## Pictures and checks in one go

If the machine has its own tool for pictures, use that, and run only `inspect` in the page. Otherwise this works with
`playwright` or `@playwright/test`. If this file is on disk, cut the script out instead of typing it:
`sed -n '/^```js/,/^```$/p' open-the-page.md | sed '1d;$d' > look.mjs`. Keep it and the pictures out of the change, and
run it against your own test instance only: it requests the links of the page, and in old code a link can delete.

```js
// node look.mjs <address> "<text that must be on the page>" [state.json]
import { chromium } from 'playwright';
const [address, expected, storageState] = process.argv.slice(2), own = new URL(address).host;
const browser = await chromium.launch();
for (const width of [375, 1440]) for (const colorScheme of ['light', 'dark']) {
  const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme, storageState });
  const page = await context.newPage(), found = new Set();
  page.on('console', m => m.type() === 'error' && found.add('console: ' + m.text()));
  page.on('pageerror', e => found.add('script: ' + e.message));
  page.on('request', r => { const { host } = new URL(r.url()); if (host && host !== own) found.add('outside: ' + host); });
  page.on('response', r => r.status() >= 400 && found.add(`${r.status()} ${r.request().method()} ${r.url()}`));
  await page.goto(address);
  await page.getByText(expected).filter({ visible: true }).first().waitFor({ timeout: 15000 })
    .catch(() => found.add('NOT SEEN: ' + expected));
  if (page.url() !== new URL(address).href) found.add('ended at ' + page.url());
  for (let i = 0; i < 15; i++) { await page.mouse.wheel(0, 600); await page.waitForTimeout(80); } // wakes lazy parts
  await page.evaluate(() => scrollTo({ top: 0, behavior: 'instant' }));
  for (const line of await page.evaluate(inspect)) found.add(line);
  await page.screenshot({ path: `look-${width}-${colorScheme}.png`, fullPage: true });
  if (width === 1440 && colorScheme === 'light')
    for (const href of await page.$$eval('a', as => as.map(a => a.getAttribute('href') ? a.href : '')))
      if (!href || href.endsWith('#')) found.add('link without a target');
      else if (new URL(href).host === own && !/log-?out|sign-?out|delete|remove|revoke|cancel/i.test(href)) {
        const status = (await context.request.get(href)).status();
        if (status >= 400) found.add(`${status} link ${href}`);
      }
  console.log(width, colorScheme, [...found]);
  await context.close();
}
await browser.close();

function inspect() {
  const out = [], width = document.documentElement.clientWidth;
  let css = [...document.querySelectorAll('[style]')].map(e => e.getAttribute('style')).join(';');
  const read = sheet => {
    try { for (const r of sheet.cssRules) { css += r.cssText + '\n'; if (r.styleSheet) read(r.styleSheet); } }
    catch { out.push('cannot read ' + sheet.href); }
  };
  [...document.styleSheets, ...document.adoptedStyleSheets].forEach(read);
  const names = pattern => new Set([...css.matchAll(pattern)].map(m => m[1]));
  const declared = names(/(--[\w-]+)\s*[:{]/g);
  for (const v of names(/var\(\s*(--[\w-]+)\s*\)/g)) if (!declared.has(v)) out.push('undefined ' + v);
  const ruled = names(/\.((?:\\[0-9a-f]{1,6} |\\.|[\w-]|[^\x00-\x7f])+)/gi);
  const used = new Set([...document.querySelectorAll('body [class]')].flatMap(e => [...e.classList]));
  for (const c of used) if (!ruled.has(CSS.escape(c))) out.push('no rule for .' + c);
  if (document.documentElement.scrollWidth > width) out.push('page is wider than the window');
  const wide = e => e.getBoundingClientRect().left + Math.max(e.offsetWidth || 0, e.scrollWidth) > width + 1;
  const scrolls = e => e && e !== document.body && (/auto|scroll/.test(getComputedStyle(e).overflowX) || scrolls(e.parentElement));
  for (const e of document.body.querySelectorAll('*'))
    if (/auto|scroll/.test(getComputedStyle(e).overflowX) && e.scrollWidth > e.clientWidth + 1) out.push('scrolls sideways: ' + e.cloneNode().outerHTML.slice(0, 90));
    else if (wide(e) && ![...e.children].some(wide) && !scrolls(e)) out.push('past the right edge: ' + e.outerHTML.slice(0, 90));
  return out;
}
```

Reading the result:

- "No rule" is right for a class that only a script or a test looks for. "Past the right edge" is right for a menu that
  waits outside the window, "scrolls sideways" for a table, tabs or code, not for `main`. "Outside" is right for a host
  the project already uses. A new one for fonts, scripts or QR codes sees your visitors and what you send: serve the
  file yourself. Look at each other line.
- The page is wider but nothing is named: often a hidden label in a scroll box, see `css-traps.md`.
- A name declared in one theme only is not found here. Compare the two dark pictures with the light ones.
- If the theme hangs on a switch and not on the system setting, press that instead of `colorScheme`.
- `expected` is a value from the example data, not a heading: a heading is there on an empty page too.
- `state.json`: sign in once by script, then `await context.storageState({ path: 'state.json' })`. It holds a live
  session: never commit it.
- The picture ends after one screen although the page goes on: the middle part scrolls by itself. Set `height` to 3000.
- `chrome --window-size=375` can give a wider window. Print `innerWidth` before you trust such a picture.
- The script presses no buttons. Do that yourself, with the list of requests open.
- To let a request of the browser fail: `await page.route('**/api/keys', r => r.fulfill({ status: 500 }))` before `goto`.
  To see "loading": `setTimeout(() => r.continue(), 3000)` in its place. For a page drawn on the server stop the backend.

Sources: https://playwright.dev/docs/auth, https://vite.dev/guide/env-and-mode,
https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie
