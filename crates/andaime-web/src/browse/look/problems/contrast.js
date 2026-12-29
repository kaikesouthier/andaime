// Text whose color is too near to what is behind it.
({ style, name }, { found, by, words, offNow, ratio, hex, shownIn }) => {
  const pale = [];
  for (const t of [...words].sort((a, b) => a.boxes[0].top - b.boxes[0].top)) {
    if (offNow(t.el) || !/[\p{L}\p{N}]/u.test(t.words)) continue;
    const s = style(t.el);
    const size = parseFloat(s.fontSize);
    const needs = size >= 24 || (size >= 18.66 && Number(s.fontWeight) >= 700) ? 3 : 4.5;
    const both = shownIn(t.el, t.boxes.reduce((a, b) => (b.width > a.width ? b : a)));
    if (!both) continue;
    const is = ratio(both.ink, both.back);
    if (is < needs - 0.01) pale.push({ el: t.el, is, needs, colors: `${hex(both.ink)} on ${hex(both.back)}` });
  }
  const pairsOf = by(pale, (p) => `${p.colors} ${p.needs}`).sort((a, b) => a[0].is - b[0].is);
  for (const group of pairsOf) {
    const [p] = group;
    const who = [...new Set(group.map((g) => name(g.el)))];
    const more = who.length > 3 ? ` and ${who.length - 3} more` : "";
    const text = `text in ${p.colors} has a contrast of ${(Math.floor(p.is * 100) / 100).toFixed(2)}:1 and needs ${p.needs}:1: ` +
      who.slice(0, 3).join(", ") + more;
    found.push({ kind: "low_contrast", text, count: who.length });
  }
}
