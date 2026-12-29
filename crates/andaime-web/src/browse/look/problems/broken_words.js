// Words broken over two lines.
({ doc, style, box, path }, { add, words, inside }) => {
  // A word, a name or an address that is torn apart because its box is too narrow for it.
  const torn = [];
  const piece = doc.createRange();
  const levels = (rects, size) => {
    const tops = [];
    for (const r of rects) if (r.width > 0.5 && !tops.some((t) => Math.abs(t - r.top) < size / 2)) tops.push(r.top);
    return tops.length;
  };
  for (const t of words) {
    if (t.el.closest("pre, code, samp, kbd, [aria-hidden=true]") || style(t.el).hyphens === "auto") continue;
    const size = parseFloat(style(t.el).fontSize);
    if (levels(t.boxes, size) < 2) continue;
    // What may break in itself is left out: a hyphen, a path, a script without spaces.
    for (const m of t.node.data.matchAll(/[^\s]+/g)) {
      if (!/^[\x21-\x7e\u00c0-\u024f]{4,30}$/.test(m[0]) || /[-/\\?&=|]/.test(m[0])) continue;
      piece.setStart(t.node, m.index);
      piece.setEnd(t.node, m.index + m[0].length);
      const rows = levels([...piece.getClientRects()], size);
      if (rows > 1) torn.push({ el: t.el, word: m[0], rows });
    }
  }
  // An entry of a menu bar that wraps while its neighbours stand on one line: the bar is too full.
  const entries = words.filter((t) => t.el.closest("header, nav, [role=banner], [role=navigation]") && t.el.closest("a, button"))
    .map((t) => ({ ...t, entry: t.el.closest("a, button"), rows: levels(t.boxes, parseFloat(style(t.el).fontSize)) }));
  for (const t of entries) {
    const said = t.entry.innerText.trim();
    if (t.rows < 2 || said.length > 24 || said.split(/\s+/).length > 3 || t.entry.querySelector("br")) continue;
    const bar = t.entry.closest("header, [role=banner]") || t.entry.closest("nav, [role=navigation]");
    const b = box(t.entry);
    const middle = b.top + b.height / 2;
    const beside = entries.filter((o) => o.entry !== t.entry && o.rows === 1 && inside(o.entry, bar) && !inside(o.entry, t.entry) &&
      box(o.entry).top < middle && middle < box(o.entry).bottom);
    if (new Set(beside.map((o) => o.entry)).size > 1) torn.push({ el: t.entry, word: said.replace(/\s+/g, " "), rows: t.rows, bar });
  }
  add("broken_word", torn, (w) => `"${w.word}" in \`${path(w.el)}\` is broken over ${w.rows} lines: ` + (w.bar
    ? `\`${path(w.bar)}\` has more in one row than fits. Keep its entries on one line (\`white-space: nowrap\`) and make room: fewer entries, or the short menu up to a wider screen`
    : "its box is too narrow for it"));
}
