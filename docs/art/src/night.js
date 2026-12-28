// The hero's scene. Everything is drawn as a mask with a plain canvas, then lit per pixel in linear
// light: each layer has a colour of its own and takes what the lamps near it give, the haze glows
// around them, and the wet floor mirrors what stands on it. The result is dithered, so the long dark
// gradients show no bands.
(() => {
  const social = document.documentElement.classList.contains('social');
  const canvas = document.getElementById('night');
  const box = canvas.getBoundingClientRect();
  const S = devicePixelRatio;
  const W = (canvas.width = Math.round(box.width * S));
  const H = (canvas.height = Math.round(box.height * S));
  // The scene is laid out for 1200 x 600 and scaled to the picture.
  const Z = social ? 1280 / 1200 : 1;
  const U = S * Z;

  const lin = (hex) => [1, 3, 5].map((i) => { const v = parseInt(hex.slice(i, i + 2), 16) / 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
  const srgb = (v) => (v <= 0.0031308 ? v * 12.92 : 1.055 * v ** (1 / 2.4) - 0.055);

  // ---- Where things stand: the mark's geometry (mark.svg, 512 units), its foot on the ground ------
  const CX = 890, GROUND = 512, K = 1.2;
  const X = (x) => CX + (x - 256) * K, Y = (y) => GROUND + (y - 428) * K;
  const DECK = Y(276), DECK_H = 26;
  const LEAN = 130 / 344, LEG = 88;
  const LEGS = [[214, 84], [298, 84], [428, 428], [340, 428], [256, 428 - 84 / LEAN], [172, 428], [84, 428]].map(([x, y]) => [X(x), Y(y)]);
  /** The left and right edge of a leg at height `y`; `side` is -1 or 1. */
  const leg = (y, side) => { const o = (GROUND - y) * LEAN, a = X(84) + o, b = X(172) + o; return side < 0 ? [a, b] : [2 * CX - b, 2 * CX - a]; };
  const OUT = 184 * K, COURSE = 23;
  const LOW = (DECK + DECK_H + GROUND) / 2 + 4, MID = DECK - 88, TOP = MID - 84;

  // ---- Masks ------------------------------------------------------------------------------------
  const mask = (draw) => {
    const c = new OffscreenCanvas(W, H), g = c.getContext('2d', { willReadFrequently: true });
    g.scale(U, U);
    g.fillStyle = g.strokeStyle = '#fff';
    g.lineCap = 'butt';
    draw(g);
    const { data } = g.getImageData(0, 0, W, H), a = new Float32Array(W * H);
    for (let i = 0; i < a.length; i++) a[i] = data[i * 4 + 3] / 255;
    return a;
  };
  const poly = (g, pts) => { g.beginPath(); pts.forEach(([x, y], i) => (i ? g.lineTo(x, y) : g.moveTo(x, y))); g.closePath(); };
  const line = (g, w, ...pts) => { g.lineWidth = w; g.beginPath(); pts.forEach(([x, y], i) => (i ? g.lineTo(x, y) : g.moveTo(x, y))); g.stroke(); };

  // ---- Light ------------------------------------------------------------------------------------
  const WARM = lin('#ffc87a'), WHITE = lin('#dff7ea');
  // Bulbs hang under each deck. [x, y, strength]
  const bulbs = [
    [CX - OUT + 40, MID + 18, 1], [CX + OUT - 40, MID + 18, 1], [CX, MID + 20, 0.85],
    [CX - 34, TOP + 18, 0.8], [CX + 34, TOP + 18, 0.8],
    [CX - OUT + 22, DECK + DECK_H + 14, 0.7], [CX + OUT - 22, DECK + DECK_H + 14, 0.7], [CX, DECK + DECK_H + 16, 0.8],
  ];
  const lamps = bulbs.map(([x, y, i]) => ({ x, y, r: 26, i: 1.5 * i, c: WARM }));
  // Floodlights at the foot of the A shine up at what is finished.
  const floods = [-1, 1].map((d) => ({ x: CX + d * 128 * K, y: GROUND + 4, r: 105, i: 0.95, c: WHITE }));
  const field = (list, haze) => {
    const e = new Float32Array(W * H * 3);
    for (let py = 0, k = 0; py < H; py++) {
      const y = (py + 0.5) / U;
      for (let px = 0; px < W; px++, k += 3) {
        const x = (px + 0.5) / U;
        for (const l of list) {
          const d2 = ((x - l.x) ** 2 + (y - l.y) ** 2) / (l.r * l.r);
          const v = haze ? l.i * Math.exp(-Math.sqrt(d2 + 0.02) * 1.25) : l.i / (1 + d2) ** 1.25;
          e[k] += v * l.c[0]; e[k + 1] += v * l.c[1]; e[k + 2] += v * l.c[2];
        }
      }
    }
    return e;
  };
  const Ewarm = field(lamps), Eflood = field(floods);
  const haze = field([
    ...bulbs.map(([x, y, i]) => ({ x, y, r: 21, i: 0.34 * i, c: WARM })),
    { x: CX, y: DECK - 30, r: 230, i: 0.085, c: lin('#59d7a5') }, { x: CX, y: GROUND, r: 190, i: 0.06, c: lin('#6fe3b2') },
  ], true);

  // ---- The picture ------------------------------------------------------------------------------
  const img = new Float32Array(W * H * 3);
  const top = lin('#030d09'), low = lin('#0b2a1f'), left = lin('#04120c');
  for (let py = 0, k = 0; py < H; py++) {
    const v = Math.min(1, py / U / GROUND) ** 1.6;
    for (let px = 0; px < W; px++, k += 3) {
      const u = Math.min(1, Math.max(0, (px / U - 330) / 620)), s = u * u * (3 - 2 * u);
      for (let c = 0; c < 3; c++) { const sky = top[c] + (low[c] - top[c]) * v; img[k + c] = left[c] + (sky - left[c]) * s + haze[k + c]; }
    }
  }
  /** Lays a layer over the picture: `color` lit by the lamps (`warm`), the floods and a little sky. */
  const lay = (m, color, { warm = 1, flood = 0, sky = 0.05, glow = 0, alpha = 1, shade } = {}) => {
    const col = lin(color);
    for (let i = 0, k = 0; i < m.length; i++, k += 3) {
      const a = m[i] * alpha;
      if (a === 0) continue;
      const sh = shade ? shade((i % W) / U, Math.floor(i / W) / U) : 1;
      for (let c = 0; c < 3; c++) img[k + c] += (col[c] * (glow + sh * (sky + warm * Ewarm[k + c] + flood * Eflood[k + c])) - img[k + c]) * a;
    }
  };
  const add = (m, color, amount) => { const col = lin(color); for (let i = 0, k = 0; i < m.length; i++, k += 3) if (m[i]) for (let c = 0; c < 3; c++) img[k + c] += col[c] * m[i] * amount; };

  // The drawing sheet: a faint grid behind what is still a plan, and its measures.
  const grid = mask((g) => { for (let x = CX - 460; x < 1290; x += 23) line(g, 0.6, [x, 0], [x, GROUND]); for (let y = DECK - 23 * 14; y < DECK; y += 23) line(g, 0.6, [400, y], [1290, y]); });
  for (let i = 0; i < grid.length; i++) if (grid[i]) { const x = (i % W) / U, y = Math.floor(i / W) / U; grid[i] *= Math.exp(-(((x - CX) / 250) ** 2 + ((y - 170) / 170) ** 2)); }
  add(grid, '#3ddc97', 0.05);

  const clipA = (g, y0, y1) => { g.beginPath(); g.rect(0, y0, 1400, y1 - y0); g.clip(); };
  // Above the deck: the plan, with its centre line.
  add(mask((g) => { clipA(g, 0, DECK); poly(g, LEGS); g.fill(); }), '#3ddc97', 0.085);
  add(mask((g) => { clipA(g, 0, DECK); poly(g, LEGS); g.clip(); g.lineWidth = 7; poly(g, LEGS); g.stroke(); }), '#3ddc97', 0.8);
  add(mask((g) => { g.setLineDash([14, 5, 2, 5]); line(g, 1, [CX, 22], [CX, MID - 10]); g.setLineDash([]); line(g, 1, [CX - 7, Y(84)], [CX + 7, Y(84)]); }), '#3ddc97', 0.2);

  // The scaffold: standards, ledgers, braces, ladders.
  const IN = OUT * 0.36;
  const frame = mask((g) => {
    for (const s of [-1, 1]) {
      line(g, 3.8, [CX + s * OUT, MID - 40], [CX + s * OUT, GROUND]);
      line(g, 3.8, [CX + s * IN, TOP - 40], [CX + s * IN, GROUND]);
      line(g, 2.3, [CX + s * OUT, DECK], [CX + s * IN, MID + 6]);
      line(g, 2.3, [CX + s * IN, MID], [CX - s * IN, TOP + 6]);
      line(g, 2.3, [CX + s * OUT, MID - 22], [CX + s * IN, MID - 22]);
    }
    line(g, 2.3, [CX - IN, TOP - 22], [CX + IN, TOP - 22]);
    line(g, 2.6, [CX - OUT - 10, MID + 1], [CX + OUT + 10, MID + 1]);
    line(g, 2.6, [CX - OUT - 10, LOW + 1], [CX + OUT + 10, LOW + 1]);
    const ladder = (x, y0, y1) => { for (const d of [0, 9]) line(g, 1.6, [x + d, y0 - 12], [x + d, y1]); for (let y = y0 - 6; y < y1 - 3; y += 7) line(g, 1.3, [x, y], [x + 9, y]); };
    ladder(CX - OUT + 10, LOW, GROUND);
    ladder(CX + OUT - 21, MID, DECK);
  });
  lay(frame, '#86cfad', { warm: 0.8, flood: 0.12, sky: 0.33 });

  // Below the deck: what is finished, course on course. Above it: the courses laid tonight.
  const courses = [[-1, 0], [-1, 1], [1, 0]];
  const block = (g, side, n) => { const y1 = DECK - n * COURSE, y0 = y1 - COURSE, [a, b] = leg(y1, side), [c, d] = leg(y0, side); poly(g, [[a, y1], [b, y1], [d, y0], [c, y0]]); };
  const done = mask((g) => { g.save(); clipA(g, DECK, GROUND); poly(g, LEGS); g.fill(); g.restore(); for (const [s, n] of courses) { block(g, s, n); g.fill(); } });
  const under = DECK + DECK_H;
  lay(done, '#3ddc97', { warm: 0.55, flood: 0.9, sky: 0.3, shade: (x, y) => (y < DECK ? 1 : 0.42 + 0.58 * Math.min(1, Math.max(0, (y - under) / 26))) });
  const seams = mask((g) => {
    g.save(); clipA(g, under, GROUND); poly(g, LEGS); g.clip();
    for (let y = GROUND - COURSE, n = 0; y > under - COURSE; y -= COURSE, n++) {
      line(g, 1.1, [0, y], [1400, y]);
      for (const s of [-1, 1]) { const [a, b] = leg(y + COURSE / 2, s), x = a + (b - a) * (n % 2 ? 0.36 : 0.64); line(g, 1.1, [x, y], [x, y + COURSE]); }
    }
    g.restore();
    for (const [s, n] of courses) { const y = DECK - n * COURSE, [a, b] = leg(y - COURSE / 2, s), x = a + (b - a) * (n % 2 ? 0.36 : 0.64); line(g, 1.1, [x, y], [x, y - COURSE]); if (n) line(g, 1.1, [leg(y, s)[0], y], [leg(y, s)[1], y]); }
  });
  lay(seams, '#0b3d2a', { sky: 0.5, warm: 0.2, flood: 0.3, alpha: 0.5 });

  // The deck everybody works on, and the smaller ones.
  const plank = (g, a, b, y, h) => g.fillRect(CX + a, y, b - a, h);
  lay(mask((g) => plank(g, -OUT - 30, OUT + 30, DECK, DECK_H)), '#f7e3b0', { warm: 0.5, flood: 0.05, sky: 0.82, shade: (x, y) => 1 - 0.3 * Math.max(0, (y - DECK) / DECK_H) });
  lay(mask((g) => { line(g, 1, [CX - OUT - 30, DECK + 9], [CX + OUT + 30, DECK + 9]); for (let x = -OUT + 34, i = 0; x < OUT + 20; x += 88, i++) line(g, 1, [CX + x, DECK], [CX + x, DECK + 9]); }), '#6b4f1f', { warm: 0.4, sky: 0.5, alpha: 0.55 });
  const side = OUT - 40 * K;
  lay(mask((g) => { plank(g, -IN - 16, IN + 16, TOP, 6); for (const [a, b, y] of [[-OUT - 16, -IN + 8, MID], [IN - 8, OUT + 16, MID], [-OUT - 16, -side + 22, LOW], [side - 22, OUT + 16, LOW]]) plank(g, a, b, y, 6); }), '#f7e3b0', { warm: 0.5, flood: 0.1, sky: 0.52 });

  // The hoist: a block on its way to its place.
  const HX = (leg(DECK - COURSE * 2.6, 1)[0] + leg(DECK - COURSE * 2.6, 1)[1]) / 2 + 4, HY = DECK - COURSE * 2.35;
  lay(mask((g) => { line(g, 3, [CX + IN, TOP - 34], [HX - 9, TOP - 34]); line(g, 1.2, [HX, TOP - 34], [HX, HY - 12]); line(g, 1, [HX - 17, HY], [HX, HY - 12], [HX + 17, HY]); g.beginPath(); g.arc(HX, TOP - 32, 3.4, 0, 7); g.fill(); }), '#cfe6da', { warm: 0.9, sky: 0.45 });
  lay(mask((g) => g.fillRect(HX - 24, HY, 48, COURSE - 3)), '#3ddc97', { warm: 0.8, sky: 0.62 });

  // ---- Those who build it: small, everywhere, each at its own place ----------------------------------
  const crew = [
    ['lift', CX - 118, DECK - 0, 1], ['carry', CX - 178, DECK, 1], ['plan', CX - 6, DECK, 1], ['guide', CX + 150, DECK, -1], ['work', CX + 60, DECK, 1],
    ['work', CX - OUT + 52, MID, 1], ['stand', CX + OUT - 66, MID, -1], ['climb', CX + OUT - 16.5, DECK - 30, 1], ['work', CX - 34, TOP, 1], ['stand', CX + 30, TOP, -1],
    ['carry', CX - OUT + 6, LOW, 1], ['work', CX + OUT - 26, LOW, -1], ['stand', CX - 4, GROUND, 1],
  ];
  const body = (g, [pose, x, y, d]) => {
    g.save(); g.translate(x, y); g.scale(d * 1.08, 1.08); g.lineCap = g.lineJoin = 'round';
    const kneel = pose === 'kneel';
    if (kneel) { line(g, 3.2, [0, -7], [5, -5], [5, 0]); line(g, 3.2, [0, -7], [-4, -1], [-7, -1]); g.translate(0, 4); }
    else if (pose === 'climb') { line(g, 3.2, [-0.6, -11], [-3, -6], [-2.6, -1.6]); line(g, 3.2, [0.6, -11], [3.4, -9], [2.8, -4.6]); }
    else { line(g, 3.2, [-0.6, -11], [-3.2, -1.6]); line(g, 3.2, [0.6, -11], [3, -1.6]); }
    line(g, 6, [0, -12.5], [0, -17.5]);
    const arms = { lift: [[[1, -18], [6, -21], [9, -25]], [[0, -17], [5, -19], [10, -23]]], carry: [[[0, -17.5], [4, -13.5], [9, -13.5]]], work: [[[0, -18], [5, -15], [9.5, -17]]], plan: [[[0, -17.5], [5, -14], [8, -16]]], guide: [[[0, -18], [5, -22], [8, -27]], [[0, -17.5], [-3.4, -13], [-3, -9]]], stand: [[[0, -17.5], [3.6, -13.5], [3, -9.5]]], climb: [[[0, -18], [-4, -20], [-4.4, -25]], [[0, -18], [4, -18], [4.4, -22]]], kneel: [[[0, -17], [6, -13], [10, -12]]] }[pose];
    for (const a of arms) line(g, 2.7, ...a);
    g.beginPath(); g.arc(0.8, -23.6, 3, 0, 7); g.fill();
    g.restore();
  };
  lay(mask((g) => crew.forEach((c) => body(g, c))), '#f3f8f3', { warm: 0.6, flood: 0.1, sky: 0.78 });
  const hats = mask((g) => { for (const [, x, y, d] of crew) { g.save(); g.translate(x, y); g.scale(d * 1.08, 1.08); g.beginPath(); g.arc(0.8, -24.2, 3.9, Math.PI, 0); g.fill(); g.fillRect(-3.4, -24.8, 9.8, 1.6); g.restore(); } });
  lay(hats, '#ffb547', { warm: 0.6, sky: 0.75, glow: 0.12 });
  const held = mask((g) => { for (const [pose, x, y, d] of crew) { g.save(); g.translate(x, y); g.scale(d * 1.08, 1.08); if (pose === 'carry') g.fillRect(6, -20, 11, 8); if (pose === 'lift') g.fillRect(5, -34, 13, 9); g.restore(); } });
  lay(held, '#a4f3cd', { warm: 0.5, sky: 0.8 });
  lay(mask((g) => { for (const [pose, x, y, d] of crew) if (pose === 'plan') { g.save(); g.translate(x, y); g.scale(d * 1.08, 1.08); g.fillRect(6, -22, 10, 8); g.restore(); } }), '#ffffff', { warm: 0.5, sky: 0.7 });

  // Bulbs.
  lay(mask((g) => { for (const [x, y] of bulbs) line(g, 1.1, [x, y - 13], [x, y - 3]); }), '#6fbd99', { sky: 0.3 });
  add(mask((g) => { for (const [x, y] of bulbs) { g.beginPath(); g.arc(x, y, 3.4, 0, 7); g.fill(); } }), '#fff0cf', 1.5);

  // ---- The floor: dark, wet, and mirroring what stands on it ---------------------------------------
  const G0 = Math.round(GROUND * U);
  const src = img.slice(), floor = lin('#0a1f17'), row = new Float32Array(W * 3);
  const bell = (n) => Array.from({ length: 2 * n + 1 }, (_, i) => [(i - n) / n, Math.exp(-(((i - n) / n) ** 2) * 2.4)]);
  const down = bell(12), across = bell(14);
  for (let py = G0; py < H; py++) {
    const d = (py - G0) / U, fade = Math.exp(-d / 25) * 0.42, spread = (0.8 + d * 0.36) * U;
    // First the mirrored rows, mixed; then along the row. The farther from the wall, the softer.
    row.fill(0);
    let sum = 0;
    for (const [t, w] of down) {
      const at = Math.min(G0 - 1, Math.max(0, G0 - 1 - (py - G0) * 1.1 + t * spread * 1.6)), y0 = Math.floor(at), f = at - y0, y1 = Math.min(G0 - 1, y0 + 1);
      sum += w;
      for (let i = 0, p = y0 * W * 3, q = y1 * W * 3; i < W * 3; i++, p++, q++) row[i] += (src[p] * (1 - f) + src[q] * f) * w;
    }
    for (let px = 0; px < W; px++) {
      const x = px / U, k = (py * W + px) * 3, m = [0, 0, 0];
      let n = 0;
      for (const [t, w] of across) { const q = Math.min(W - 1, Math.max(0, Math.round(px + t * spread * 2))) * 3; m[0] += row[q] * w; m[1] += row[q + 1] * w; m[2] += row[q + 2] * w; n += w; }
      const pool = Math.exp(-(((x - CX) / 290) ** 2) - d / 60), near = Math.min(1, Math.max(0, (x - 250) / 600));
      for (let c = 0; c < 3; c++) img[k + c] = floor[c] * (0.3 + 0.35 * near + 1.5 * pool) + (m[c] / n / sum) * fade;
    }
  }

  // ---- To the screen, dithered -------------------------------------------------------------------
  const out = new ImageData(W, H);
  let seed = 7;
  const rnd = () => ((seed = (seed * 16807) % 2147483647) / 2147483647);
  for (let i = 0, k = 0; i < W * H; i++, k += 3) {
    for (let c = 0; c < 3; c++) { const v = img[k + c], t = v < 0.7 ? v : 0.7 + 0.3 * (1 - Math.exp(-(v - 0.7) / 0.3)); out.data[i * 4 + c] = Math.floor(srgb(Math.max(0, t)) * 255 + rnd()); }
    out.data[i * 4 + 3] = 255;
  }
  canvas.getContext('2d').putImageData(out, 0, 0);
})();
