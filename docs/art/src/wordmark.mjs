// The word beside the mark, as outlines: whoever looks at wordmark-*.svg needs no font. Reads the
// glyphs of Schibsted Grotesk Bold (OFL) from the package the panel's build takes it from.
import { readFileSync } from 'node:fs';
import { inflateSync } from 'node:zlib';

/** The tables of a WOFF 1.0 file. */
function tables(woff) {
  const out = {};
  for (let i = 0, at = 44; i < woff.readUInt16BE(12); i++, at += 20) {
    const [offset, packed, full] = [4, 8, 12].map((d) => woff.readUInt32BE(at + d));
    const raw = woff.subarray(offset, offset + packed);
    out[woff.toString('latin1', at, at + 4)] = packed < full ? inflateSync(raw) : raw;
  }
  return out;
}

/** The number of a character's glyph. */
function glyphId(t, char) {
  const code = char.codePointAt(0);
  let id = 0;
  for (let i = 0; i < t.cmap.readUInt16BE(2) && !id; i++) {
    const s = t.cmap.readUInt32BE(8 + i * 8);
    if (t.cmap.readUInt16BE(s) !== 4) continue;
    const n = t.cmap.readUInt16BE(s + 6) / 2;
    for (let k = 0; k < n; k++) {
      const end = t.cmap.readUInt16BE(s + 14 + k * 2), start = t.cmap.readUInt16BE(s + 16 + (n + k) * 2);
      if (code < start || code > end) continue;
      const delta = t.cmap.readUInt16BE(s + 16 + (2 * n + k) * 2), at = s + 16 + (3 * n + k) * 2, range = t.cmap.readUInt16BE(at);
      id = range === 0 ? (code + delta) & 0xffff : t.cmap.readUInt16BE(at + range + (code - start) * 2);
      break;
    }
  }
  return id;
}

/** The outline and the advance of a glyph, in font units (TrueType outlines). */
function glyph(t, id) {
  const long = t.head.readUInt16BE(50) === 1;
  const loca = (i) => (long ? t.loca.readUInt32BE(i * 4) : t.loca.readUInt16BE(i * 2) * 2);
  const g = t.glyf.subarray(loca(id), loca(id + 1));
  const hs = t.hhea.readUInt16BE(34);
  const advance = t.hmtx.readUInt16BE(Math.min(id, hs - 1) * 4);
  const contours = g.readInt16BE(0);
  if (contours < 0) {
    // Made of other glyphs, as the i of its stem and its dot: each with its offset.
    const paths = [];
    for (let p = 10, flags = 32; flags & 32; ) {
      flags = g.readUInt16BE(p);
      const words = flags & 1, part = glyph(t, g.readUInt16BE(p + 2));
      if (!(flags & 2) || flags & (8 | 64 | 128)) throw new Error('a composite glyph of a kind this reader does not know');
      const [dx, dy] = words ? [g.readInt16BE(p + 4), g.readInt16BE(p + 6)] : [g.readInt8(p + 4), g.readInt8(p + 5)];
      paths.push(...part.paths.map(({ pts }) => ({ pts: pts.map((q) => ({ ...q, x: q.x + dx, y: q.y + dy })) })));
      p += words ? 8 : 6;
    }
    return { advance, paths };
  }
  const ends = Array.from({ length: contours }, (_, i) => g.readUInt16BE(10 + i * 2));
  let p = 10 + contours * 2;
  p += 2 + g.readUInt16BE(p);
  const flags = [], total = ends.at(-1) + 1;
  while (flags.length < total) { const f = g[p++]; flags.push(f); if (f & 8) for (let r = g[p++]; r > 0; r--) flags.push(f); }
  const axis = (short, same) => { let v = 0; return flags.map((f) => { if (f & short) v += f & same ? g[p++] : -g[p++]; else if (!(f & same)) { v += g.readInt16BE(p); p += 2; } return v; }); };
  const xs = axis(2, 16), ys = axis(4, 32);
  const paths = [];
  for (let c = 0, from = 0; c < contours; from = ends[c++] + 1) {
    const pts = [];
    for (let i = from; i <= ends[c]; i++) {
      const on = (flags[i] & 1) === 1, last = pts.at(-1);
      if (last && !on && !last.on) pts.push({ x: (last.x + xs[i]) / 2, y: (last.y + ys[i]) / 2, on: true });
      pts.push({ x: xs[i], y: ys[i], on });
    }
    if (!pts[0].on) pts.unshift(pts.at(-1).on ? pts.pop() : { x: (pts[0].x + pts.at(-1).x) / 2, y: (pts[0].y + pts.at(-1).y) / 2, on: true });
    paths.push({ pts });
  }
  return { advance, paths };
}

/** `word` as one SVG path: its baseline at (`x`, `y`), `size` high, letters `gap` em closer. */
export function outline(font, word, { x, y, size, gap = 0, kern = {} }) {
  const t = tables(readFileSync(font));
  const k = size / t.head.readUInt16BE(18);
  const n = (v) => String(Math.round(v * 10) / 10);
  let pen = x, d = '';
  [...word].forEach((char, i) => {
    const g = glyph(t, glyphId(t, char));
    pen += (kern[word.slice(i - 1, i + 1)] ?? 0) * size;
    const at = (q) => `${n(pen + q.x * k)} ${n(y - q.y * k)}`;
    for (const { pts } of g.paths) {
      d += `M${at(pts[0])}`;
      for (let j = 1; j < pts.length; j++) { if (pts[j].on) d += `L${at(pts[j])}`; else { d += `Q${at(pts[j])} ${at(pts[j + 1] ?? pts[0])}`; j++; } }
      d += 'Z';
    }
    pen += g.advance * k - gap * size;
  });
  return { d, end: pen + gap * size };
}

/** The two wordmarks, from the mark's own drawing. */
export function wordmarks(mark, font) {
  const inside = mark.replace(/^[\s\S]*?-->\s*/, '').replace(/\s*<\/svg>\s*$/, '').replace(/\n\s*/g, '\n    ');
  const { d, end } = outline(font, 'andaime', { x: 332, y: 214, size: 178, gap: 0.028 });
  const draw = (fill, where) => `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${Math.ceil(end + 32)} 320" role="img" aria-label="Andaime">
  <title>Andaime</title>
  <!-- For ${where} backgrounds. The letters are Schibsted Grotesk Bold (OFL), as outlines. -->
  <g transform="translate(32 32) scale(0.5)">
    ${inside}
  </g>
  <path fill="${fill}" d="${d}"/>
</svg>
`;
  return { dark: draw('#F1F6F2', 'dark'), light: draw('#0F1F17', 'light') };
}
