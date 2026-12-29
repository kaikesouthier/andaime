// The page's own sections: their headings in one size and on one line, and the width they use.
(
  { doc, root, chain, style, short, box, seen, pinned, path, name },
  {
    add, by, elements, words, wide, FIELDS, CONTROLS, HEADS, FRAME, inside, PICTURES, drawsBehind, paints, line, card,
    holds, frame, extent,
  },
  { solid },
) => {
  // The headings of the page's own sections: not those of its frame, nor of a box in it.
  const framed = (el) => [...chain(el)].some((a) => a.matches(FRAME) ||
    (a.matches("header, footer") && !a.closest("main, article, section")) ||
    (a !== el && a !== root && a !== doc.body && card(a) && box(a).width < wide - 8));
  const headings = elements.filter((el) => el.tagName === "H2" && !el.closest("[aria-hidden=true]") && !framed(el))
    .map((el) => ({ el, mine: words.filter((t) => inside(t.el, el)) })).filter((h) => h.mine.length)
    .map(({ el, mine }) => ({ el, size: Math.max(...mine.map((t) => parseFloat(style(t.el).fontSize))), ...extent(mine) }));
  const odds = [];
  // Two sizes may be meant, such as a larger one for the call at the end. Three are an accident.
  const sizes = [];
  for (const h of [...headings].sort((a, b) => b.size - a.size)) {
    if (!sizes.length || sizes.at(-1).size - h.size > 2) sizes.push(h);
  }
  if (sizes.length > 2 && sizes[0].size >= 1.3 * sizes.at(-1).size) {
    odds.push(`the section headings (h2) of the page come in ${sizes.length} sizes: ` +
      `${sizes.slice(0, 4).map((h) => `${name(h.el)} ${Math.round(h.size)} px`).join(", ")}. Give one rank one size`);
  }
  // A heading that begins neither where the others do nor in the middle, over a column of its own
  // that is less than half as wide as the page's: its box has shrunk to its words.
  const edge = by(headings, (h) => Math.round(h.left / 4)).sort((a, b) => b.length - a.length)[0] || [];
  if (wide >= 700 && edge.length > 1 && edge[0].left < wide / 3) {
    const from = edge[0].left;
    const things = [...words.map((t) => ({ el: t.el, rects: t.boxes })),
      ...elements.filter((el) => PICTURES.has(el.tagName) && seen(el)).map((el) => ({ el, rects: [box(el)] }))];
    for (const h of headings) {
      const s = style(h.el);
      if (h.left - from < 24 || !/^(start|left)$/.test(s.textAlign) || s.direction === "rtl") continue;
      if (Math.abs((h.left + h.right) / 2 - wide / 2) < 12) continue;
      const beside = things.some((o) => o.rects.some((r) => r.left < h.left - 4 && r.bottom > h.top && r.top < h.bottom + 120));
      const around = h.el.parentElement ? extent(words.filter((t) => inside(t.el, h.el.parentElement))) : h;
      if (beside || around.right - around.left >= (wide - 2 * from) / 2) continue;
      odds.push(`${name(h.el)} begins ${Math.round(h.left - from)} px to the right of ${edge.length} other section headings, with nothing ` +
        "beside it, and does not stand in the middle either: its box has shrunk to its words. Let it begin where they do");
    }
  }
  // A heading beside the middle whose own text stands in the middle below it: where the words are
  // counts, for a heading centred in a box of its own at the left looks just as crooked.
  for (const el of elements) {
    if (!el.matches("h1, h2") || !seen(el) || el.closest("[aria-hidden=true]") || framed(el)) continue;
    const next = el.nextElementSibling;
    if (!next || !next.matches("p, div") || !seen(next)) continue;
    // "Nothing here yet", with a title, a picture or a button of its own, stands in the middle of its place.
    if (next.querySelector(`${HEADS}, ${CONTROLS}, svg, img`) || card(next) || holds(next)) continue;
    const [mine, its] = [el, next].map((e) => words.filter((t) => inside(t.el, e)));
    if (!mine.length || !its.length || !its.every((t) => style(t.el).textAlign === "center")) continue;
    const [h, p] = [extent(mine), extent(its)];
    const [middle, away] = [(p.left + p.right) / 2, Math.round((p.left + p.right - h.left - h.right) / 2)];
    const around = box(el.parentElement);
    if (p.top < h.bottom - 2 || Math.abs(middle - (around.left + around.right) / 2) > 12 || Math.abs(away) < 24) continue;
    odds.push(`${name(el)} stands ${Math.abs(away)} px further ${away > 0 ? "left" : "right"} than the text that belongs to it, ` +
      "which is in the middle below it: align both the same way");
  }
  // A heading at the left edge over a list or a grid that is narrower and stands in the middle.
  for (const el of elements) {
    if (!el.matches("h1, h2, h3") || !seen(el) || el.closest("[aria-hidden=true]") || framed(el) || !el.parentElement) continue;
    const next = el.nextElementSibling;
    if (!next || !next.matches("ul, ol, dl, div") || !seen(next) || card(next) || holds(next)) continue;
    const [s, p, h, b] = [style(el), style(el.parentElement), extent(words.filter((t) => inside(t.el, el))), box(next)];
    const around = box(el.parentElement);
    const [from, to] = [around.left + parseFloat(p.paddingLeft), around.right - parseFloat(p.paddingRight)];
    const parts = [...next.children].filter((k) => words.some((t) => inside(t.el, k)));
    if (parts.length < 2 || !/^(start|left)$/.test(s.textAlign) || s.direction === "rtl" || Math.abs(h.left - from) > 8) continue;
    const its = words.filter((t) => inside(t.el, next));
    if (b.left - from < 24 || Math.abs(b.left - from - (to - b.right)) > 8 || its.every((t) => style(t.el).textAlign === "center")) continue;
    odds.push(`${name(el)} begins ${Math.round(b.left - from)} px to the left of what stands below it, \`${path(next)}\`, which is narrower and in ` +
      "the middle: let both begin on one line, or centre the heading too");
  }
  // Headings over the whole width that begin at the left in some sections and stand in the middle in others. The
  // last one may be the call at the end, and one with something beside it has half the width by intention.
  const alone = headings.filter((h) => !solid.some((s) => !inside(s.el, h.el) && s.r.top < h.bottom && s.r.bottom > h.top &&
    (s.r.left >= h.right || s.r.right <= h.left)));
  const centred = alone.filter((h) => style(h.el).textAlign === "center" && h !== headings.at(-1));
  const atLeft = alone.filter((h) => edge.includes(h) && style(h.el).textAlign !== "center");
  if (wide >= 700 && centred.length > 1 && atLeft.length > 1) {
    const some = (list) => list.slice(0, 2).map((h) => `"${short(h.el.innerText)}"`).join(", ");
    odds.push(`${atLeft.length} section headings begin at the left, such as ${some(atLeft)}, and ${centred.length} stand in the ` +
      `middle, such as ${some(centred)}: align all of them the same way`);
  }
  // A long stretch at the left with nothing beside it, on a page that otherwise uses its whole width.
  const opening = elements.find((el) => el.tagName === "H1");
  const top = opening && (opening.closest("section, header") || opening.parentElement);
  const bare = [];
  if (wide >= 1000 && style(root).direction !== "rtl" && style(doc.body).direction !== "rtl") {
    const drawn = elements.filter((el) => el !== root && el !== doc.body && seen(el) && (box(el).width < wide - 8
      ? paints(el) || style(el).boxShadow !== "none" || ["Top", "Right", "Bottom", "Left"].some((side) => line(style(el), side))
      : /url/.test(style(el).backgroundImage) || drawsBehind(el)));
    const all = [...words.flatMap((t) => t.boxes.map((r) => ({ el: t.el, r, words: t.words }))), ...drawn.map((el) => ({ el, r: box(el) }))]
      .filter((s) => s.r.height > 2 && s.r.right > 0 && s.r.left < wide && !frame(s.el) && !pinned(s.el));
    const from = Math.max(0, Math.min(...all.map((s) => s.r.left)));
    const to = Math.min(wide, Math.max(...all.map((s) => s.r.right)));
    const [span, middle] = [to - from, (from + to) / 2];
    const across = (s) => s.r.right > from + span * 0.62 ||
      (s.r.left > from + span * 0.2 && Math.abs((s.r.left + s.r.right) / 2 - middle) < span * 0.04);
    const taken = [];
    for (const { r } of all.filter(across).sort((a, b) => a.r.top - b.r.top)) {
      if (taken.length && r.top <= taken.at(-1)[1]) taken.at(-1)[1] = Math.max(taken.at(-1)[1], r.bottom);
      else taken.push([r.top, r.bottom]);
    }
    const free = (a, b) => !taken.some(([t, u]) => t < b - 1 && u > a + 1);
    const runs = [];
    let run = null;
    for (const s of all.filter((s) => !across(s)).sort((a, b) => a.r.top - b.r.top)) {
      if ((top && inside(s.el, top)) || !free(s.r.top, s.r.bottom)) {
        run = null;
      } else if (run && s.r.top - run.bottom <= 260 && free(run.top, s.r.bottom)) {
        run.items.push(s);
        run.bottom = Math.max(run.bottom, s.r.bottom);
        run.right = Math.max(run.right, s.r.right);
      } else {
        run = { items: [s], top: s.r.top, bottom: s.r.bottom, right: s.r.right };
        runs.push(run);
      }
    }
    const sum = (list) => list.reduce((n, h) => n + h, 0);
    const used = sum(taken.map(([a, b]) => b - a));
    // A page of narrow text, such as a guide, is meant to be one, and so is a form.
    for (const r of span >= 700 && used >= sum(runs.map((r) => r.bottom - r.top)) ? runs : []) {
      // The heading at its end belongs to the wide part that follows.
      while (r.items.length && r.items.at(-1).el.closest(HEADS)) r.items.pop();
      r.bottom = Math.max(...r.items.map((s) => s.r.bottom));
      const said = r.items.filter((s) => s.words);
      const room = Math.round(to - r.right);
      if (r.bottom - r.top < 400 || room < span * 0.35 || said.length < 2 || r.items.some((s) => s.el.matches(FIELDS))) continue;
      bare.push(`from "${short(said[0].words)}" down to "${short(said.at(-1).words)}", over ${Math.round(r.bottom - r.top)} px, ` +
        `everything stands at the left and the ${room} px beside it are empty, while the rest of the page uses its whole width: ` +
        "put what belongs to it beside it, or let it use the width");
    }
  }
  odds.push(...bare);
  add("uneven_sections", odds, (o) => o);
}
