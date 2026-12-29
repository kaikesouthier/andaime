// The pictures of the panel, screenshots/*.png, and the moving one, demo.webp: the real panel
// (panel/dist) on the stage of stage.mjs, with the made-up run of sample/skerry.mjs.
// Called by render.mjs. demo.webp needs Python with Pillow (demo.py).
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { wait } from './browser.mjs';
import { LEAD, PAGES, decisions } from './sample/skerry.mjs';
import { openStage } from './stage.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const HOME = '/p/skerry/';

/** The made-up product's pages, as JPEGs by file name. */
async function productPages(browser) {
  const out = {};
  for (const p of PAGES) {
    const page = await browser.open({ width: p.width, height: p.height, theme: 'light' });
    await page.goto(`${pathToFileURL(join(here, 'sample/skerry.html')).href}?page=${p.name}`);
    const { data } = await page.say('Page.captureScreenshot', { format: 'jpeg', quality: 88 });
    out[p.file] = Buffer.from(data, 'base64');
    await page.close();
  }
  return out;
}

/** Where an element is on the screen. */
const spot = (page, expression) => page.eval(`(() => { const r = (${expression}).getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2, left: r.x, top: r.y, width: r.width, height: r.height }; })()`);
const button = (text) => `[...document.querySelectorAll('button')].find((b) => b.textContent.trim().startsWith(${JSON.stringify(text)}))`;
const said = (selector, text) => `[...document.querySelectorAll(${JSON.stringify(selector)})].find((e) => e.textContent.includes(${JSON.stringify(text)}))`;

/** The picture with round corners and nothing behind them; `ring`: a thin line around it. */
async function round(browser, png, scale, radius, ring) {
  const width = png.readUInt32BE(16) / scale, height = png.readUInt32BE(20) / scale;
  const page = await browser.open({ width: Math.ceil(width), height: Math.ceil(height), scale });
  await page.eval(`(async () => {
    document.body.style.margin = 0;
    document.body.innerHTML = '<div id="p" style="position:relative;width:${width}px;height:${height}px"><img style="display:block;width:100%;height:100%;border-radius:${radius}px"><i style="position:absolute;inset:0;border-radius:${radius}px;box-shadow:inset 0 0 0 1px ${ring ?? 'transparent'}"></i></div>';
    const img = document.querySelector('img');
    img.src = 'data:image/png;base64,${png.toString('base64')}';
    await img.decode();
  })()`);
  const out = await page.shot('#p', { clear: true });
  await page.close();
  return out;
}

const landed = (id, task, title, agent) => ({ id, at: Date.now(), level: 'info', kind: 'gate', subject: task, title: `${task} merged`, detail: title, link: 'tasks', agent });

/** screenshots/*.png in the folder `out`. */
export async function shots(browser, out) {
  const pictures = await productPages(browser);
  mkdirSync(out, { recursive: true });
  for (const theme of ['dark', 'light']) {
    const tail = theme === 'light' ? '-light' : '';
    const take = async (name, path, act, { width = 1440, height = 900, scale = 2, clip, facts } = {}) => {
      const stage = await openStage(pictures, facts);
      const page = await browser.open({ width, height, scale, theme });
      await page.goto(stage.url + path);
      await wait(1800);
      await act?.(page, stage);
      await wait(500);
      const corner = clip ? parseFloat(await page.eval(`getComputedStyle(document.querySelector('${clip}')).borderTopLeftRadius`)) : 14;
      const picture = await round(browser, await page.shot(clip), scale, corner, clip ? undefined : theme === 'dark' ? '#2a3f34' : '#cfdcd4');
      writeFileSync(join(out, `${name}${tail}.png`), picture);
      await page.close();
      stage.close();
    };
    await take('overview', HOME, async (page, stage) => {
      stage.crew.step();
      stage.push();
      await wait(900);
    });
    await take('all', '/all', undefined, { height: 890, facts: { several: true } });
    await take('mesh', HOME, async (page) => {
      const at = await spot(page, `document.querySelector('.mesh')`);
      await page.move(at.left + 5, at.top + 5);
    }, { width: 1500, clip: '.mesh' });
    await take('decision', HOME, async (page) => {
      await page.eval(`(() => { document.querySelector('.ov-att').scrollIntoView(); })()`);
    }, { width: 900, scale: 3, clip: '.ov-att' });
    await take('goals', HOME, async (page) => {
      await page.eval(`(() => { document.querySelector('.ov-more').open = true; })()`);
      await wait(300);
      await page.eval(`(() => { ${said('.ov-more button', 'A cancelled sailing')}.click(); document.querySelector('.ov-more').scrollIntoView(); scrollBy(0, 44); })()`);
    });
    await take('agent', `/p/skerry/agents?agent=${LEAD}`, async (page) => {
      const at = await spot(page, `[...document.querySelectorAll('.row *')].find((e) => e.childElementCount === 0 && e.textContent.trim() === '${LEAD}')`);
      await page.click(at.x, at.y);
      await wait(1200);
      await page.move(1430, 880);
    });
  }
}

// ---- The moving picture ----

const FPS = 12;
const SECONDS = 15;
/** The page runs this much slower while it is filmed. */
const SLOW = 8;
const FILM = { width: 1300, height: 860, scale: 1 };

const ease = (t) => (t <= 0 ? 0 : t >= 1 ? 1 : t < 0.5 ? 4 * t ** 3 : 1 - (-2 * t + 2) ** 3 / 2);

/** A pointer that can be seen, and the ring of its click. */
const POINTER = `document.body.insertAdjacentHTML('beforeend', '<div id="ptr" style="position:fixed;left:0;top:0;z-index:9999;pointer-events:none;will-change:transform"><i style="position:absolute;left:-17px;top:-17px;width:34px;height:34px;border-radius:50%;border:2.5px solid #3ddc97;opacity:0"></i><svg width="24" height="28" viewBox="0 0 24 28" style="position:absolute;left:-3px;top:-2px;filter:drop-shadow(0 2px 4px rgb(0 0 0/.5))"><path d="M3 2v19.5l5.2-4.8 3.6 8.3 3.9-1.7-3.6-8.1h7z" fill="#fff" stroke="#04140d" stroke-width="1.6" stroke-linejoin="round"/></svg></div>'); window.pointer = (x, y, ring) => { const p = document.getElementById('ptr'), r = p.firstElementChild; p.style.transform = 'translate(' + x + 'px,' + y + 'px)'; r.style.opacity = ring > 0 && ring < 1 ? 1 - ring : 0; r.style.transform = 'scale(' + (0.4 + ring) + ')'; }; 1`;

/** demo.webp as `file`: the panel for a quarter of a minute, and what happens in it. */
export async function film(browser, file) {
  const stage = await openStage(await productPages(browser));
  const page = await browser.open({ ...FILM, theme: 'dark' });
  const frames = mkdtempSync(join(tmpdir(), 'andaime-film-'));
  try {
    await page.slow(SLOW);
    await page.goto(stage.url + HOME);
    while (!(await page.eval(`!!${button('Let people choose')}`))) await wait(200);
    await wait(4000);
    await page.eval(POINTER);

    const news = (...it) => { stage.facts.recent = [landed(...it), ...(stage.facts.recent ?? [])]; };
    const target = await spot(page, button('Let people choose'));
    const [from, to] = [{ x: FILM.width * 0.62, y: FILM.height * 0.52 }, { x: target.x + 18, y: target.y + 6 }];

    // The camera: all of it, then the two cards where the question is, then all of it again.
    const cards = await page.eval(`(() => { const [a, b] = [...document.querySelectorAll('.ov-row > *')].map((e) => e.getBoundingClientRect()); return { left: a.left, right: b.right }; })()`);
    const near = { x: cards.left - 20, width: cards.right - cards.left + 40 };
    near.height = (near.width * FILM.height) / FILM.width;
    near.y = FILM.height - near.height;
    const camera = (k) => {
      const width = FILM.width / (1 + k * (FILM.width / near.width - 1));
      const slide = (FILM.width - width) / (FILM.width - near.width);
      return { x: near.x * slide, y: near.y * slide, width, height: (width * FILM.height) / FILM.width, scale: FILM.width / width };
    };

    const PRESS = 4.3;
    const plot = [
      [7.5, () => { news(1, 'T-118', 'Money back to the card that paid'); stage.facts.merged = 87; }],
      [8.2, () => { stage.facts.refundSteps = 4; stage.facts.tests = 611; }],
      [9.9, () => { news(2, 'T-127', 'Sailings that move with the tide'); stage.facts.merged = 88; }],
      [11.3, () => { stage.facts.refundSteps = 5; stage.facts.tests = 618; }],
    ];
    // One change of who does what every half second, as busy as a real mesh.
    for (let t = 0.4; t < SECONDS; t += 0.5) plot.push([t, () => stage.crew.step()]);
    plot.sort((a, b) => a[0] - b[0]);
    // The answered card goes once the click has been seen.
    stage.onDecide = (id) => { plot.unshift([PRESS + 1.1, () => { stage.facts.cards = decisions(Date.now()).filter((c) => c.id !== id); }]); plot.sort((a, b) => a[0] - b[0]); };

    let pressed = false;
    const start = Date.now();
    for (let i = 0; i < SECONDS * FPS; i++) {
      const t = i / FPS;
      await wait(Math.max(0, start + t * 1000 * SLOW - Date.now()));
      let changed = false;
      while (plot.length && plot[0][0] <= t) { plot.shift()[1](); changed = true; }
      if (changed) stage.push();
      const go = ease((t - 2.5) / 1.4), leave = ease((t - 5.7) / 1.6);
      const x = from.x + (to.x - from.x) * (go - leave), y = from.y + (to.y - from.y) * (go - leave);
      await page.move(x, y);
      await page.eval(`pointer(${x}, ${y}, ${(t - PRESS) / 0.5})`);
      if (!pressed && t >= PRESS) { pressed = true; await page.click(x, y); }
      await wait(60);
      const view = camera(ease((t - 1.5) / 1.5) - ease((t - 6) / 1.4));
      writeFileSync(join(frames, `${String(i).padStart(4, '0')}.png`), await page.shot(view));
    }
    execFileSync(process.env.PYTHON ?? 'python', ['-B', join(here, 'film.py'), frames, file, String(FPS)], { stdio: 'inherit' });
  } finally {
    await page.close();
    stage.close();
    rmSync(frames, { recursive: true, force: true });
  }
}
