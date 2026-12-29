// A local preview of the built panel in demo mode, for checking pages in a browser without the
// controller: `npm run preview` (after `npm run build`), then open http://127.0.0.1:4791/?demo.
//
// It serves the files the controller embeds at the same paths (see EMBEDDED_FILES), answers
// `GET /api/*?demo=1` from the sample run (`demo/*.json` and the Overview's test fixture), and
// speaks just enough WebSocket on `/api/live` to send the overview on connect and answer `watch`
// and `subscribe` messages (a page's list, a floating window), as the controller does. Changes (`POST`) are refused, as in the demo. It listens on
// 127.0.0.1 only and is not part of `dist/`.
//
// `npm run preview -- 4791 --churn` also pushes a list of 256 agents whose rows change, four times
// a second, to the Agents page: a load test for the live updates.
//
// `npm run preview -- 4791 --load` plays a busy live run instead, as a controller under load sends
// it: 64 agents (`--agents=N`) whose states change every 300 ms, pushed in the overview's `mesh`
// every 500 ms; 200 tasks (`--tasks=N`) on the Tasks page, a few changing state each push; the
// Agents page's rows; five projects with 300 agents (or `--agents=N`, or teams of their own:
// `--teams=20,20,74,20,20 --work=42 --workers=7`) on "All work", what changed each second; and
// agents' transcripts that start 400 entries long, grow by a turn every 2 s
// and stream a turn in flight (`live`). `--perf` adds a probe (`/assets/perf-probe.js`, loaded
// before the panel) that times the panel's work per live push and per window poll, and its frames,
// in `window.__perf`; `__perf.report()` sums up the last `__perf.reset()`.

import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Duplex } from 'node:stream';
import { extname, join, resolve, sep } from 'node:path';
import { DEMO } from '../src/test/fixtures.ts';
import { PANEL_DIR } from './panel-build.ts';
import { answers, churned, demoAnswer, watchedPage, windowAnswer } from './preview/answers.ts';
import { frame, readFrames } from './preview/frames.ts';
import { allChanges, allNow } from './preview/load-all.ts';
import { loadAgents, loadOverview, loadTasks } from './preview/load.ts';
import { CHURN, HOST, LOAD, PERF, PORT } from './preview/options.ts';
import { PERF_PROBE } from './preview/perf-probe.ts';

const TYPES: Readonly<Record<string, string>> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2',
  '.jpg': 'image/jpeg',
  '.txt': 'text/plain; charset=utf-8',
};

/** The controller's security headers (crates/andaime-controller/src/panel.rs), so the preview
 * catches what its CSP would block. */
const HEADERS = {
  'content-security-policy':
    "default-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
  'x-content-type-options': 'nosniff',
  'referrer-policy': 'no-referrer',
  'x-frame-options': 'DENY',
  'cache-control': 'no-store',
};

function send(res: ServerResponse, status: number, type: string, body: string | Buffer): void {
  res.writeHead(status, { ...HEADERS, 'content-type': type });
  res.end(body);
}

const json = (res: ServerResponse, status: number, body: unknown): void => {
  send(res, status, 'application/json', JSON.stringify(body));
};

/** A file under `dir`, or `null` when the path leaves it or there is no such file. */
async function file(dir: string, rel: string): Promise<Buffer | null> {
  const root = resolve(dir);
  const path = resolve(root, rel);
  if (!path.startsWith(root + sep)) return null;
  try {
    return await readFile(path);
  } catch {
    return null;
  }
}

async function handle(req: IncomingMessage, res: ServerResponse): Promise<void> {
  const url = new URL(req.url ?? '/', `http://${HOST}`);
  const path = url.pathname;
  const picture = /^\/api\/pictures\/([0-9a-f]{64}\.jpg)$/.exec(path)?.[1];
  const jpeg = picture === undefined ? null : await file(join(PANEL_DIR, 'demo', 'pictures'), picture);
  if (jpeg) {
    send(res, 200, TYPES['.jpg'] ?? '', jpeg);
    return;
  }
  if (path.startsWith('/api/')) {
    if (req.method !== 'GET') {
      json(res, 403, { error: 'The preview is read-only.' });
      return;
    }
    const body = url.searchParams.get('demo') === '1' ? demoAnswer(path, url.searchParams) : undefined;
    if (body === undefined) json(res, 404, { error: `No demo data for ${path}.` });
    else json(res, 200, body);
    return;
  }
  if (PERF && path === '/assets/perf-probe.js') {
    send(res, 200, TYPES['.js'] ?? '', PERF_PROBE);
    return;
  }
  if (path.startsWith('/assets/')) {
    const rel = path.slice('/assets/'.length);
    const body = rel === 'app.css' ? await file(PANEL_DIR, 'app.css') : await file(join(PANEL_DIR, 'dist'), rel);
    if (body) send(res, 200, TYPES[extname(path)] ?? 'application/octet-stream', body);
    else send(res, 404, TYPES['.txt'] ?? '', 'Not found');
    return;
  }
  if (path === '/favicon.svg') {
    send(res, 200, TYPES['.svg'] ?? '', (await file(PANEL_DIR, 'favicon.svg')) ?? '');
    return;
  }
  const page = path === '/login' ? 'login.html' : 'index.html';
  const html = (await file(PANEL_DIR, page))?.toString('utf8') ?? '';
  // The probe goes first: module scripts run in order, so it wraps the handlers before the panel adds them.
  const probe = '<script type="module" src="/assets/perf-probe.js"></script>\n<script type="module" src="/assets/app.js">';
  send(res, 200, TYPES['.html'] ?? '', PERF ? html.replace('<script type="module" src="/assets/app.js">', probe) : html);
}

function upgrade(req: IncomingMessage, socket: Duplex): void {
  const url = new URL(req.url ?? '/', `http://${HOST}`);
  const key = req.headers['sec-websocket-key'];
  if (url.pathname !== '/api/live' || url.searchParams.get('demo') !== '1' || typeof key !== 'string') {
    socket.end('HTTP/1.1 404 Not Found\r\n\r\n');
    return;
  }
  const accept = createHash('sha1').update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
  socket.write(
    `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
  );
  socket.write(frame(JSON.stringify({ type: 'overview', data: LOAD ? loadOverview() : DEMO })));
  let buf: Buffer = Buffer.alloc(0);
  let page = '';
  let tick = 0;
  let allSent = allNow;
  // As a busy controller pushes: the overview, and the watched page's list, every 500 ms; on "All
  // work" what changed there, every second.
  const pushLoad = (): void => {
    if (page === 'all') {
      if (++tick % 2 === 0) return;
      socket.write(frame(JSON.stringify({ type: 'all_changes', data: allChanges(allSent) })));
      allSent = allNow;
      return;
    }
    socket.write(frame(JSON.stringify({ type: 'overview', data: loadOverview() })));
    if (page === 'agents') socket.write(frame(JSON.stringify({ type: 'agents', data: loadAgents() })));
    if (page === 'tasks') socket.write(frame(JSON.stringify({ type: 'tasks', data: loadTasks() })));
  };
  const timer = CHURN
    ? setInterval(() => {
        if (page === 'agents') socket.write(frame(churned(++tick)));
      }, 250)
    : LOAD
      ? setInterval(pushLoad, 500)
      : null;
  socket.on('data', (chunk: Buffer) => {
    const r = readFrames(Buffer.concat([buf, chunk]));
    buf = r.rest;
    for (const t of r.texts) {
      const w = watchedPage(t);
      const shown = w ? null : windowAnswer(t);
      if (shown !== null) socket.write(frame(shown));
      if (!w) continue;
      page = w.page;
      allSent = allNow;
      for (const a of answers(w)) socket.write(frame(a));
    }
    if (r.closed) socket.end(Buffer.from([0x88, 0]));
  });
  socket.on('close', () => {
    if (timer) clearInterval(timer);
  });
  socket.on('error', () => {
    socket.destroy();
  });
}

const server = createServer((req, res) => {
  handle(req, res).catch((e: unknown) => {
    send(res, 500, TYPES['.txt'] ?? '', String(e));
  });
});
server.on('upgrade', upgrade);
server.listen(PORT, HOST, () => {
  console.log(`Panel preview (demo data) on http://${HOST}:${PORT}/?demo`);
});
