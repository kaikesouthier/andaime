// A headless browser, spoken to over the DevTools protocol, with nothing to install: Node's own
// WebSocket and any Chromium-based browser. `ANDAIME_ART_BROWSER` names one; without it, the ones
// that Playwright keeps in the user's cache are looked for, then an installed Chrome or Edge.
import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readdirSync, rmSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';

function findBrowser() {
  const named = process.env.ANDAIME_ART_BROWSER;
  if (named) return named;
  const caches = [process.env.PLAYWRIGHT_BROWSERS_PATH, join(homedir(), 'AppData/Local/ms-playwright'), join(homedir(), '.cache/ms-playwright'), join(homedir(), 'Library/Caches/ms-playwright')];
  const inside = ['chrome-headless-shell-win64/chrome-headless-shell.exe', 'chrome-headless-shell-linux64/chrome-headless-shell', 'chrome-headless-shell-mac-arm64/chrome-headless-shell', 'chrome-win64/chrome.exe', 'chrome-linux64/chrome', 'chrome-linux/chrome'];
  for (const cache of caches) {
    if (!cache || !existsSync(cache)) continue;
    const builds = readdirSync(cache).filter((d) => d.startsWith('chromium')).sort((a, b) => Number(b.split('-').pop()) - Number(a.split('-').pop()));
    for (const exe of inside) for (const build of builds) if (existsSync(join(cache, build, exe))) return join(cache, build, exe);
  }
  const installed = ['/usr/bin/chromium', '/usr/bin/google-chrome', '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', 'C:/Program Files/Google/Chrome/Application/chrome.exe', 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe'];
  const found = installed.find((p) => existsSync(p));
  if (!found) throw new Error('No Chromium-based browser found: name one in ANDAIME_ART_BROWSER.');
  return found;
}

export const wait = (ms) => new Promise((r) => setTimeout(r, ms));

export async function launch() {
  const profile = mkdtempSync(join(tmpdir(), 'andaime-art-'));
  const proc = spawn(findBrowser(), ['--headless', '--hide-scrollbars', '--remote-debugging-port=0', '--no-first-run', '--force-color-profile=srgb', '--font-render-hinting=none', `--user-data-dir=${profile}`, 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
  const address = await new Promise((done, fail) => {
    let said = '';
    proc.stderr.on('data', (d) => {
      said += d;
      const m = /ws:\/\/\S+/.exec(said);
      if (m) done(m[0]);
    });
    proc.on('exit', () => fail(new Error(`The browser stopped: ${said}`)));
  });
  const socket = new WebSocket(address);
  await new Promise((done, fail) => ((socket.onopen = done), (socket.onerror = fail)));
  let seq = 0;
  const waiting = new Map();
  const listeners = new Set();
  socket.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.id === undefined) return listeners.forEach((l) => l(m));
    const w = waiting.get(m.id);
    waiting.delete(m.id);
    if (m.error) w.fail(new Error(`${w.method}: ${m.error.message}`));
    else w.done(m.result);
  };
  const send = (method, params = {}, sessionId) =>
    new Promise((done, fail) => {
      waiting.set(++seq, { done, fail, method });
      socket.send(JSON.stringify({ id: seq, method, params, ...(sessionId ? { sessionId } : {}) }));
    });

  /** A page of `width` x `height` CSS pixels at `scale`. */
  async function open({ width = 1400, height = 1000, scale = 1, theme = 'dark' } = {}) {
    const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    const say = (method, params) => send(method, params, sessionId);
    const once = (method) =>
      new Promise((done) => {
        const l = (m) => {
          if (m.sessionId !== sessionId || m.method !== method) return;
          listeners.delete(l);
          done(m.params);
        };
        listeners.add(l);
      });
    await say('Page.enable');
    await say('Runtime.enable');
    listeners.add((m) => {
      if (m.sessionId !== sessionId) return;
      if (m.method === 'Runtime.exceptionThrown') console.error('page error:', m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text);
      if (m.method === 'Runtime.consoleAPICalled' && m.params.type === 'error') console.error('page console:', m.params.args.map((a) => a.value ?? a.description).join(' '));
    });
    await say('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: scale, mobile: false });
    await say('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: theme }] });
    const page = {
      say,
      once,
      async goto(url) {
        const loaded = once('Page.loadEventFired');
        await say('Page.navigate', { url });
        await loaded;
        await page.eval('document.fonts.ready.then(() => 1)');
      },
      /** The value of an expression in the page; promises are waited for. */
      async eval(expression) {
        const r = await say('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
        if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
        return r.result.value;
      },
      /** A PNG of the first element that matches, of a part of the page ({ x, y, width, height, scale }), or of the window; `clear`: nothing behind it. */
      async shot(selector, { clear = false } = {}) {
        const clip = typeof selector === 'object' ? selector : selector && (await page.eval(`(() => { const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect(); return { x: r.x + scrollX, y: r.y + scrollY, width: r.width, height: r.height, scale: 1 }; })()`));
        if (clear) await say('Emulation.setDefaultBackgroundColorOverride', { color: { r: 0, g: 0, b: 0, a: 0 } });
        const { data } = await say('Page.captureScreenshot', { format: 'png', ...(clip ? { clip, captureBeyondViewport: typeof selector === 'string' } : {}) });
        return Buffer.from(data, 'base64');
      },
      async click(x, y) {
        for (const type of ['mousePressed', 'mouseReleased']) await say('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1 });
      },
      /** Everything that moves on the pages to come runs `times` slower, so a picture of every frame can be taken. */
      async slow(times) {
        await say('Animation.enable');
        await say('Animation.setPlaybackRate', { playbackRate: 1 / times });
        await say('Page.addScriptToEvaluateOnNewDocument', { source: `{ const real = setTimeout; window.setTimeout = (f, ms = 0, ...a) => real(f, ms * ${times}, ...a); }` });
      },
      move: (x, y) => say('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }),
      close: () => send('Target.closeTarget', { targetId }),
    };
    return page;
  }

  async function close() {
    const gone = new Promise((r) => proc.on('exit', r));
    await send('Browser.close').catch(() => {});
    await Promise.race([gone, wait(3000)]);
    proc.kill();
    try {
      rmSync(profile, { recursive: true, force: true, maxRetries: 12, retryDelay: 250 });
    } catch {
      // The browser still holds a file of its profile; the system clears its own temporary folder.
    }
  }
  return { open, close };
}
