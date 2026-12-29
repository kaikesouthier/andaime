// The page's title and headings, and text that is hard to read: too small, or in lines too long.
({ doc, style, seen, path, name }, { found, add, by, elements, words }) => {
  if (!doc.title.trim()) found.push({ kind: "headings", text: "the page has no <title>", count: 1 });
  const heads = elements.filter((el) => el.matches("h1, h2, h3, h4, h5, h6, [role=heading][aria-level]") && el.checkVisibility())
    .map((el) => ({ el, level: Number(el.getAttribute("aria-level") || el.tagName[1]) }));
  const firsts = heads.filter((h) => h.level === 1);
  if (words.length && !firsts.length) found.push({ kind: "headings", text: "the page has no h1", count: 1 });
  if (firsts.length > 1) {
    const text = `the page has ${firsts.length} h1 headings: ${firsts.slice(0, 3).map((h) => name(h.el)).join(", ")}`;
    found.push({ kind: "headings", text, count: 1 });
  }
  const skips = heads.map((h, i) => ({ ...h, after: i ? heads[i - 1].level : h.level })).filter((h) => h.level > h.after + 1);
  add("headings", skips, (h) => `${name(h.el)} is an h${h.level} right after an h${h.after}`);

  const tiny = words.filter((t) => {
    const size = parseFloat(style(t.el).fontSize);
    return !t.el.closest("sup, sub") && ((size < 12 && t.words.length >= 20) || (size < 10 && t.words.length >= 2));
  });
  for (const group of by(tiny, (t) => style(t.el).fontSize)) {
    const who = [...new Set(group.map((t) => name(t.el)))];
    const more = who.length > 3 ? ` and ${who.length - 3} more` : "";
    const text = `text of ${Math.round(parseFloat(style(group[0].el).fontSize) * 10) / 10} px is too small to read: ` +
      who.slice(0, 3).join(", ") + more;
    found.push({ kind: "small_text", text, count: who.length });
  }
  // A drawing shrinks as a whole, its words too: what they say in the source is not what is seen.
  const shrunk = [];
  for (const el of elements) {
    if (el.tagName !== "text" || !el.ownerSVGElement || el.closest("[aria-hidden=true]") || !seen(el)) continue;
    const m = el.getScreenCTM();
    const size = m ? parseFloat(style(el).fontSize) * Math.sqrt(Math.abs(m.a * m.d - m.b * m.c)) : Infinity;
    if (size >= 9 || el.textContent.trim().length < 2) continue;
    let svg = el.ownerSVGElement;
    while (svg.ownerSVGElement) svg = svg.ownerSVGElement;
    shrunk.push({ el, svg, size });
  }
  add("small_text", by(shrunk, (t) => path(t.svg)), (group) => {
    const least = group.reduce((a, b) => (b.size < a.size ? b : a));
    return `the drawing \`${path(least.svg)}\` is shown so small that its words are only ${Math.round(least.size * 10) / 10} px: ` +
      `${group.slice(0, 3).map((t) => name(t.el)).join(", ")}${group.length > 3 ? ` and ${group.length - 3} more` : ""}. ` +
      "Draw it for this width with larger letters, or put its words beside it as text";
  });

  const long = [];
  for (const el of elements) {
    if (!el.matches("p, li, dd, blockquote, figcaption, div, section, article") || el.closest("pre, code, table")) continue;
    const mine = words.filter((t) => t.el === el || (t.el.parentElement === el && style(t.el).display === "inline"));
    if (!mine.length || el.innerText.length < 150) continue;
    const rows = new Map();
    let run = 0;
    let letters = 0;
    for (const t of mine) {
      letters += t.words.length;
      for (const r of t.boxes) {
        run += r.width;
        const row = Math.round((r.top + r.height / 2) / 8);
        rows.set(row, (rows.get(row) || 0) + r.width);
      }
    }
    const longest = Math.round(Math.max(...rows.values()) / (run / letters));
    if (rows.size > 1 && longest > 105) long.push({ el, longest });
  }
  add("long_lines", long, (l) => `${name(l.el)} has lines of about ${l.longest} characters; 60 to 80 read well`);
}
