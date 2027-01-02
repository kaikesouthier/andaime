// Makes everything in docs/art again. See ../README.md for what it needs.
//
//   node docs/art/src/render.mjs                    everything
//   node docs/art/src/render.mjs hero gate          only these
//
// wordmark, hero, social, journey, machines, gate, looks, screenshots, demo. The marks (mark.svg,
// mark-small.svg) and the icons are drawn by hand and stay as they are.
import { spawnSync } from 'node:child_process';
import { readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { launch } from './browser.mjs';
import { film, shots } from './screens.mjs';
import { wordmarks } from './wordmark.mjs';

const src = dirname(fileURLToPath(import.meta.url)), art = dirname(src);

const tell = (file) => console.log(`${relative(art, file).replaceAll('\\', '/')}  ${Math.round(statSync(file).size / 1024)} KB`);

/** A page of this folder as a PNG; what lies outside its round corners stays clear. */
async function draw(browser, name, page, { width, height, scale, clear = true }) {
  const tab = await browser.open({ width, height, scale });
  await tab.goto(`${pathToFileURL(join(src, page.split('?')[0])).href}?${page.split('?')[1] ?? ''}`);
  const file = join(art, `${name}.png`);
  writeFileSync(file, await tab.shot('.canvas', { clear }));
  await tab.close();
  return file;
}

/** Flat pictures shrink to a quarter with a palette of their own; without Python they stay as they are. */
function pack(files) {
  const { status } = spawnSync(process.env.PYTHON ?? 'python', ['-W', 'ignore', join(src, 'pack.py'), ...files], { stdio: 'inherit' });
  if (status !== 0) console.log('Not packed: that needs Python with Pillow and numpy.');
}

const drawing = (name) => async (browser) => {
  const files = [];
  for (const theme of ['dark', 'light']) files.push(await draw(browser, `${name}-${theme}`, `${name}.html?theme=${theme}`, { width: 1000, height: 1100, scale: 2.4 }));
  pack(files);
};

const jobs = {
  async wordmark() {
    const font = join(art, '../../panel/node_modules/@fontsource/schibsted-grotesk/files/schibsted-grotesk-latin-700-normal.woff');
    for (const [on, svg] of Object.entries(wordmarks(readFileSync(join(art, 'mark.svg'), 'utf8'), font))) { writeFileSync(join(art, `wordmark-${on}.svg`), svg); tell(join(art, `wordmark-${on}.svg`)); }
  },
  async hero(browser) { tell(await draw(browser, 'hero', 'hero.html', { width: 1200, height: 600, scale: 2 })); },
  async social(browser) { tell(await draw(browser, 'social-preview', 'hero.html?size=social', { width: 1280, height: 640, scale: 1, clear: false })); },
  journey: drawing('journey'),
  machines: drawing('machines'),
  gate: drawing('gate'),
  looks: drawing('looks'),
  async screenshots(browser) {
    const out = join(art, 'screenshots');
    await shots(browser, out);
    pack(readdirSync(out).filter((f) => f.endsWith('.png')).map((f) => join(out, f)));
  },
  async demo(browser) { await film(browser, join(art, 'demo.webp')); },
};

const asked = process.argv.slice(2);
const unknown = asked.filter((name) => !jobs[name]);
if (unknown.length) { console.error(`Not known: ${unknown.join(', ')}. There is: ${Object.keys(jobs).join(', ')}.`); process.exit(1); }
const browser = await launch();
try {
  for (const name of asked.length ? asked : Object.keys(jobs)) { console.log(`-- ${name}`); await jobs[name](browser); }
} finally {
  await browser.close();
}
