// Words broken over two lines.
({ doc, up, style, box, path, name }, { add, words, inside, block }) => {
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
  // A few words in a column so narrow that they fill four lines, because another text stands beside them.
  const squeezed = [];
  for (const el of new Set(words.map((t) => block(t.el)))) {
    if (el.closest("table, pre, code, nav, [aria-hidden=true]") || el.querySelector("br") || style(el).writingMode !== "horizontal-tb") continue;
    const mine = words.filter((t) => block(t.el) === el);
    const said = mine.map((t) => t.words).join(" ").replace(/\s+/g, " ").trim();
    const rows = levels(mine.flatMap((t) => t.boxes), parseFloat(style(el).fontSize));
    if (rows < 3 || said.split(" ").length < 4 || said.length / rows > 11) continue;
    const [row, b] = [up(el), box(el)];
    if (!row || !/flex|grid/.test(style(row).display) || b.width > box(row).width * 0.4) continue;
    const beside = [...row.children].find((k) => k !== el && k.innerText?.trim().length > 20 && box(k).top < b.bottom - 1 && box(k).bottom > b.top + 1);
    if (beside) squeezed.push({ el, said, rows, beside });
  }
  add("broken_word", squeezed, (s) => `${name(s.el)} is squeezed into ${s.rows} lines of a word or two, because ${name(s.beside)} stands ` +
    "beside it: put the one below the other");
  add("broken_word", torn, (w) => `"${w.word}" in \`${path(w.el)}\` is broken over ${w.rows} lines: ` + (w.bar
    ? `\`${path(w.bar)}\` has more in one row than fits. Keep its entries on one line (\`white-space: nowrap\`) and make room: fewer entries, or the short menu up to a wider screen`
    : "its box is too narrow for it"));
}
