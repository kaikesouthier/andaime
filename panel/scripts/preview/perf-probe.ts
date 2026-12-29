// `--perf`: what the panel spends per push, per poll and per frame.

/** Served as `/assets/perf-probe.js` and loaded before the panel, so it wraps the socket's and the
 * fetches' handlers before the panel adds them. */
export const PERF_PROBE = `
const P = (window.__perf = { push: [], poll: [], frames: [], idle: 0, since: performance.now() });
P.reset = () => { P.push = []; P.poll = []; P.frames = []; P.idle = 0; P.since = performance.now(); };
const add = WebSocket.prototype.addEventListener;
WebSocket.prototype.addEventListener = function (type, fn, opts) {
  if (type !== 'message') return add.call(this, type, fn, opts);
  return add.call(this, type, function (ev) {
    const t = performance.now();
    fn.call(this, ev);
    P.push.push([performance.now() - t, typeof ev.data === 'string' ? ev.data.length : 0]);
  }, opts);
};
const json = Response.prototype.json;
Response.prototype.json = function () {
  const url = this.url;
  return json.call(this).then((v) => {
    const t = performance.now();
    const ch = new MessageChannel();
    ch.port1.onmessage = () => { P.poll.push([performance.now() - t, url]); };
    ch.port2.postMessage(0);
    return v;
  });
};
let last = performance.now();
const frame = (now) => { P.frames.push(now - last); last = now; requestAnimationFrame(frame); };
requestAnimationFrame(frame);
const idle = (d) => { P.idle += d.timeRemaining(); requestIdleCallback(idle); };
requestIdleCallback(idle);
const stats = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  const at = (q) => s[Math.min(s.length - 1, Math.floor(q * s.length))] ?? 0;
  const sum = s.reduce((a, b) => a + b, 0);
  return { n: s.length, mean: +(sum / Math.max(1, s.length)).toFixed(2), p50: +at(0.5).toFixed(2), p95: +at(0.95).toFixed(2), max: +(s.at(-1) ?? 0).toFixed(2) };
};
P.report = () => {
  const span = performance.now() - P.since;
  return {
    seconds: +(span / 1000).toFixed(1),
    push: stats(P.push.map((x) => x[0])),
    pushKB: stats(P.push.map((x) => x[1] / 1024)),
    poll: stats(P.poll.map((x) => x[0])),
    frame: stats(P.frames),
    longFrames: P.frames.filter((f) => f > 50).length,
    busyPct: +(100 * (1 - Math.min(1, P.idle / span))).toFixed(1),
  };
};
`;
