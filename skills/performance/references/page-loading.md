# Page loading

Targets, met by 75 of 100 visits, phone and desktop counted apart: LCP (largest picture or text is there) 2.5 s, INP (answer to a press) 200 ms, CLS (things that jump) 0.1. You measure in a laboratory, so write "in the lab"; only real visits prove the rest.

## Measure

Production build, phone width, slow line. This script is for Playwright in Python; in Node the same calls are written `newPage`, `newCDPSession`. Run: `python vitals.py <url> '<selector to press>'`.

```python
import statistics, sys
from playwright.sync_api import sync_playwright

WATCH = """
window.__v = {lcp: 0, lcpEl: '', cls: 0, moved: [], inp: 0};
const name = n => n?.nodeType === 1 ? n.outerHTML.slice(0, 90) : String(n?.nodeName);
const on = (type, fn, more) => new PerformanceObserver(l => l.getEntries().forEach(fn))
  .observe({type, buffered: true, ...more});
on('largest-contentful-paint', e => { __v.lcp = e.startTime; __v.lcpEl = name(e.element); });
on('layout-shift', e => { if (!e.hadRecentInput) {
  __v.cls += e.value; __v.moved.push(e.value.toFixed(3) + ' ' + name(e.sources[0]?.node)); } });
on('event', e => { if (e.interactionId) __v.inp = Math.max(__v.inp, e.duration); },
  {durationThreshold: 16});
"""
url, press = sys.argv[1], (sys.argv[2:] or [None])[0]
runs = []
with sync_playwright() as p:
    browser = p.chromium.launch()
    for _ in range(5):
        page = browser.new_page(viewport={"width": 375, "height": 812},
                                device_scale_factor=2, is_mobile=True)
        cdp = page.context.new_cdp_session(page)
        cdp.send("Network.enable")
        cdp.send("Network.emulateNetworkConditions", {"offline": False, "latency": 150,
                 "downloadThroughput": 200_000, "uploadThroughput": 90_000})
        cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
        page.add_init_script(WATCH)
        page.goto(url, wait_until="load")
        page.wait_for_timeout(5000)
        if press:
            page.click(press)
            page.wait_for_timeout(500)
        runs.append(page.evaluate("__v"))
        page.context.close()
    browser.close()
for k in ("lcp", "cls", "inp"):
    print(k, round(statistics.median(r[k] for r in runs), 3), [round(r[k], 3) for r in runs])
print("largest:", runs[-1]["lcpEl"], "moved:", *runs[-1]["moved"], sep="\n")
```

- Read the largest element first. If it is a cookie notice or a loading text, the number says nothing about the content.
- The five seconds after `load` are there on purpose: a picture that script puts in later is otherwise missing in LCP and CLS, and the page looks fast. Waiting for a quiet network is not enough; it can be quiet before such a picture is asked for.
- The script adds up all shifts. The official CLS takes the worst group, so yours is equal or higher.
- Lighthouse, if installed: `lighthouse <url> --chrome-flags="--headless" --only-categories=performance --output=json --output-path=run.json`, five runs, the middle one, never two at once. It cannot measure INP; its Total Blocking Time only hints at it. Repair the causes, not the score.

## LCP is late: which of the four parts?

| Part | Sign | Repair |
|---|---|---|
| Server | first byte late | `find-the-time.md` |
| Found late | the picture starts long after the HTML | a real `<img src>` in the HTML the server sends, not from script, `data-src` or CSS. No `loading="lazy"`. `fetchpriority="high"` on this one picture. From CSS only: `<link rel="preload" as="image">` |
| Loads long | large file | right size with `srcset` and `sizes`, AVIF or WebP |
| Shown late | the file is there, nothing is painted | blocking script or styles, text that waits for a font, content at opacity 0 until script runs |

Pictures below the first screen do get `loading="lazy"`. High priority on more than one or two pictures helps none.

Pictures that are too large, in the page's console:
`[...document.images].filter(i => i.naturalWidth > 2 * i.clientWidth * devicePixelRatio).map(i => i.currentSrc)`

Next.js 16 (2026): `priority` of `next/image` is deprecated. Use `loading="eager"` with `fetchPriority="high"`, or `preload`. Without `sizes` the browser assumes the full width of the window and loads too much.

## CLS: something jumps

- `width` and `height` on every `img` and `video`, with `height: auto` in the CSS; `aspect-ratio` for frames and embeds.
- The loading state is as high as the content that follows. A short "Loading" before a long table throws the footer down. Look at the failed and the empty state too.
- Notices and banners that come late lie over the page or have their place kept.
- Fonts: preload the one or two of the first screen (`as="font" type="font/woff2" crossorigin`; without `crossorigin` the preload is wasted and the file loads again) and match the substitute font with `size-adjust` and `ascent-override`.
- Move with `transform`, not with `top`, `left` or `height`.
- Shifts within 500 ms after a press do not count, but one that waits for the network often comes later than that.

## INP: a press answers late

Show the reaction first, let the browser paint it, then do the heavy work:

```js
status.textContent = 'Sorting';
await new Promise(r => requestAnimationFrame(() => setTimeout(r)));
heavyWork();
```

- In a hidden tab the frame does not come, and the work waits. So a request that saves goes out before this pause, never after it.
- Any piece of script over 50 ms blocks. In a long loop let others in every 50 ms: `await (globalThis.scheduler?.yield?.() ?? new Promise(r => setTimeout(r)))`. The second half is needed because not every browser has `scheduler.yield` (2026). Or move the loop into a worker.
- Do not read sizes (`offsetHeight`, `getBoundingClientRect`) after writing styles in the same loop. Read all, then write all.
- Thousands of rows: show pages, or only the rows in view. Check that search, keyboard and screen reader still reach the rest.

## Less script

Look at the sizes the build prints, before and after. Usual finds: a whole library for one function, all languages or icons in one file, a chart or editor loaded on pages without one, development code in the build. Load such parts when they are needed, but nothing of the first screen.

## Going back

`Cache-Control: no-store` on the page and `unload` listeners often stop the browser from restoring a page at once on "back". Use `pagehide`, and `no-cache` where nothing private is on the page. Keep `no-store` on private pages.

Sources (read 2026): web.dev/articles/vitals, /lcp, /optimize-lcp, /optimize-cls, /optimize-inp, /optimize-long-tasks, /bfcache, /codelab-preload-web-fonts; developer.mozilla.org, `requestAnimationFrame` and `scheduler.yield`; github.com/GoogleChrome/lighthouse docs/variability.md and docs/throttling.md; nextjs.org/docs/app/api-reference/components/image.
