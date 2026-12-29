// A stage for the panel: serves the built panel (panel/dist) with the made-up run of sample/skerry.mjs
// as a controller would, over HTTP and the live socket, on this machine only. The pictures and the
// moving picture are taken from it (screens.mjs). What happens, and when, is up to the caller.
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { dirname, extname, join, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import * as skerry from './sample/skerry.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const panel = resolve(here, '../../../panel');
const ALL = JSON.parse(await readFile(join(panel, 'demo/all.json'), 'utf8')).page;
const TYPES = { '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.woff2': 'font/woff2' };

/** One text message as a WebSocket frame. */
function frame(text) {
  const body = Buffer.from(text), n = body.length;
  const head = n < 126 ? Buffer.from([0x81, n]) : n < 65_536 ? Buffer.from([0x81, 126, n >> 8, n & 255]) : Buffer.concat([Buffer.from([0x81, 127]), Buffer.from(BigInt(n).toString(16).padStart(16, '0'), 'hex')]);
  return Buffer.concat([head, body]);
}

/** The texts in what a browser sent, and the rest that is not whole yet. */
function unframe(buf) {
  const texts = [];
  for (;;) {
    if (buf.length < 6) return { texts, rest: buf };
    let n = buf[1] & 127, p = 2;
    if (n === 126) { n = buf.readUInt16BE(2); p = 4; }
    if (buf.length < p + 4 + n) return { texts, rest: buf };
    const mask = buf.subarray(p, p + 4), data = Buffer.from(buf.subarray(p + 4, p + 4 + n)).map((b, i) => b ^ mask[i % 4]);
    if ((buf[0] & 15) === 1) texts.push(data.toString());
    buf = buf.subarray(p + 4 + n);
  }
}

/** `pictures`: the product's pages as JPEGs, by file name. `facts`: what is so from the start. */
export async function openStage(pictures, facts = {}) {
  const crew = skerry.createCrew();
  const stage = { crew, facts: { ...facts }, typed: undefined, onDecide: null };
  const sockets = new Set();
  // Told once: a piece of news with another time is new, and the panel pops it up.
  const all = skerry.allWork(Date.now(), ALL);
  const overview = () => skerry.overview(Date.now(), crew, stage.facts);
  const answer = (path) => {
    const now = Date.now();
    if (path === '/api/overview') return overview();
    if (path === '/api/projects') return stage.facts.several ? skerry.beside(all) : skerry.projects;
    if (path === '/api/auth/me') return skerry.me(now);
    if (path === '/api/agents') return skerry.agentsPage(crew);
    const said = /^\/api\/agents\/([^/]+)\/messages$/.exec(path)?.[1];
    if (said) return skerry.transcript(now, said, stage.typed);
    const one = /^\/api\/agents\/([^/]+)$/.exec(path)?.[1];
    return one ? skerry.agentDetail(crew, one) : null;
  };

  const server = createServer(async (req, res) => {
    const { pathname } = new URL(req.url, 'http://stage');
    const send = (status, type, body) => { res.writeHead(status, { 'content-type': type, 'cache-control': 'no-store' }); res.end(body); };
    const file = async (dir, rel) => { const at = resolve(dir, rel); return at.startsWith(resolve(dir) + sep) ? readFile(at).catch(() => null) : null; };
    const picture = pictures[pathname.replace('/api/pictures/', '')];
    if (picture) return send(200, 'image/jpeg', picture);
    if (pathname.startsWith('/api/')) {
      if (req.method === 'POST') {
        let body = '';
        for await (const part of req) body += part;
        const id = Number(/\/decisions\/(\d+)$/.exec(pathname)?.[1]);
        if (id) stage.onDecide?.(id, JSON.parse(body).option);
        return send(200, 'application/json', '{"ok":true}');
      }
      const found = answer(pathname);
      return send(found ? 200 : 404, 'application/json', JSON.stringify(found ?? { error: `Nothing at ${pathname}.` }));
    }
    const asset = pathname === '/favicon.svg' ? await file(panel, 'favicon.svg') : pathname === '/assets/app.css' ? await file(panel, 'app.css') : pathname.startsWith('/assets/') ? await file(join(panel, 'dist'), pathname.slice(8)) : null;
    if (asset) return send(200, TYPES[extname(pathname)] ?? 'application/octet-stream', asset);
    send(200, 'text/html; charset=utf-8', await readFile(join(panel, 'index.html')));
  });

  server.on('upgrade', (req, socket) => {
    const accept = createHash('sha1').update(`${req.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    const say = (m) => socket.write(frame(JSON.stringify(m)));
    const client = { say, page: '', detail: null, project: undefined, transcripts: new Map() };
    sockets.add(client);
    let rest = Buffer.alloc(0);
    socket.on('data', (part) => {
      const read = unframe(Buffer.concat([rest, part]));
      rest = read.rest;
      for (const text of read.texts) {
        let m;
        try { m = JSON.parse(text); } catch { continue; }
        const p = m.project === undefined ? {} : { project: m.project };
        if (m.type === 'ping') say({ type: 'pong' });
        if (m.type === 'watch') { Object.assign(client, { page: m.page, detail: m.detail, project: m.project }); show(client); }
        if (m.type === 'request') {
          const data = answer({ projects: '/api/projects', me: '/api/auth/me', agents: '/api/agents' }[m.op] ?? '');
          say(data ? { type: 'response', id: m.id, ...p, ok: true, data } : { type: 'response', id: m.id, ...p, ok: false, error: `Unknown op ${m.op}.`, status: 404 });
        }
        if (m.type === 'subscribe' && m.agent) { client.transcripts.set(m.id, { agent: m.agent, p }); say({ type: 'transcript', id: m.id, ...p, data: skerry.transcript(Date.now(), m.agent, stage.typed) }); }
        if (m.type === 'unsubscribe') client.transcripts.delete(m.id);
      }
    });
    socket.on('close', () => sockets.delete(client));
    socket.on('error', () => socket.destroy());
  });

  function show(c) {
    const p = c.project === undefined ? {} : { project: c.project };
    c.say({ type: 'overview', ...p, data: overview() });
    if (c.page === 'all') c.say({ type: 'all', data: all });
    if (c.page === 'agents') {
      c.say({ type: 'agents', ...p, data: skerry.agentsPage(crew) });
      const detail = c.detail && skerry.agentDetail(crew, c.detail);
      if (detail) c.say({ type: 'agent', ...p, data: detail });
    }
  }
  /** Sends everybody what is so now. */
  stage.push = () => { for (const c of sockets) show(c); };
  await new Promise((r) => server.listen(0, 'localhost', r));
  stage.url = `http://localhost:${server.address().port}`;
  stage.close = () => { server.closeAllConnections(); server.close(); };
  return stage;
}
