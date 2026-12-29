// What stands a few pixels out of line.
(
  { up, style, short, box, seen, path, name },
  { add, elements, wide, controls, inside, line, ends, placed, leftOf, upTo },
  { said },
) => {
  const middle = (r) => r.top + r.height / 2;
  const rightOf = (pieces) => Math.max(...pieces.flatMap((p) => p.boxes.map((r) => r.right)));
  // A sign and its word, such as a logo: in one row, but the one hangs lower than the other.
  const hung = [];
  for (const el of elements) {
    if (!/^(svg|IMG)$/.test(el.tagName) || el.ownerSVGElement || !seen(el) || placed(el)) continue;
    const sign = box(el);
    if (sign.height < 16 || sign.height > 64 || sign.width > sign.height * 1.5 || sign.width < 8) continue;
    let around = up(el);
    for (let n = 0; n < 2 && around && !said(around).length; n++) around = up(around);
    const mine = said(around);
    const rects = mine.flatMap((p) => p.boxes);
    if (!rects.length || mine.reduce((n, p) => n + p.words.length, 0) > 40) continue;
    if (rects.some((r) => Math.abs(middle(r) - middle(rects[0])) > 2)) continue;
    const gap = Math.max(leftOf(mine) - sign.right, sign.left - rightOf(mine));
    const size = Math.max(...mine.map((p) => p.size));
    if (gap < -1 || gap > 20 || sign.height < size || mine.some((p) => placed(p.el))) continue;
    // What is drawn may stand elsewhere in its box than in the middle.
    const strokes = [...el.querySelectorAll("path, rect, circle, ellipse, line, polygon, polyline, use, image")]
      .filter((d) => !d.closest("defs, clipPath, mask, symbol, pattern") && (style(d).fill !== "none" || style(d).stroke !== "none")).map(box);
    const ink = strokes.length ? (Math.min(...strokes.map((r) => r.top)) + Math.max(...strokes.map((r) => r.bottom))) / 2 : middle(sign);
    const off = [middle(sign), ink].map((m) => middle(rects[0]) - m);
    const least = Math.min(...off.map(Math.abs));
    if (off[0] * off[1] <= 0 || least <= Math.max(4, sign.height * 0.18) || least > sign.height / 2 + size / 2) continue;
    hung.push(`the sign and the word of ${name(around)} are not in line: the word hangs ${Math.round(least)} px ${off[0] > 0 ? "lower" : "higher"}`);
  }
  add("out_of_line", [...new Set(hung)], (h) => h);
  // The entries of one row, such as "Home / Prices", of which one hangs lower. Under a picture each has a place
  // of its own.
  const uneasy = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !el.closest("nav, header, [role=navigation], [role=banner]") || !seen(el)) continue;
    const parts = [...el.children].map((k) => ({ k, mine: said(k) }))
      .filter(({ k, mine }) => mine.length && mine.every((p) => p.boxes.length === 1) && !k.querySelector("svg, img, picture, canvas"));
    parts.slice(1).some((b, i) => {
      const a = parts[i];
      const [x, y] = [a.mine.at(-1), b.mine[0]];
      const off = middle(y.boxes[0]) - middle(x.boxes[0]);
      const gap = y.boxes[0].left - x.boxes[0].right;
      if (x.size !== y.size || gap < 0 || gap > 60 || Math.abs(off) < 3 || Math.abs(off) > x.size * 1.2) return false;
      return uneasy.push(`"${short(x.words, 24)}" and "${short(y.words, 24)}" stand side by side in \`${path(el)}\`, and one hangs ` +
        `${Math.round(Math.abs(off))} px lower`);
    });
  }
  add("out_of_line", uneasy, (u) => u);
  // A header with more in its column than fits: what is too much goes on past the column's end.
  for (const bar of wide < 1000 ? [] : elements) {
    if (!bar.matches("header, [role=banner]") || !seen(bar) || box(bar).top > 200 || bar.closest("main, article, section")) continue;
    const ofContent = (el) => [box(el).left + parseFloat(style(el).paddingLeft), box(el).right - parseFloat(style(el).paddingRight)];
    const column = [bar, ...bar.querySelectorAll("div, nav")].find((el) => {
      const [from, to] = ofContent(el);
      return seen(el) && from >= 20 && to - from >= wide / 2 && Math.abs(from - (wide - to)) < 2;
    });
    if (!column) continue;
    const to = ofContent(column)[1];
    // What scrolls by itself may go on there, and what was moved is meant to stand where it does.
    const free = (el) => upTo(el, column).every((a) => a === column || (!placed(a) && style(a).overflowX === "visible"));
    const beyond = controls.filter((el) => inside(el, column) && said(el).length && free(el))
      .map((el) => ({ el, by: Math.round((ends(el, "Right") ? box(el).right : rightOf(said(el))) - to) })).filter((c) => c.by > 8)
      .sort((a, b) => b.by - a.by)[0];
    add("out_of_line", beyond ? [beyond] : [], (c) => `${name(c.el)} stands ${c.by} px past the end of \`${path(column)}\`, the column of the header, which ` +
      "has more in one row than fits");
  }
  // A bullet that stands in its text: the next line begins below it.
  const below = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !seen(el)) continue;
    const under = [...el.children].filter((li) => {
      const s = style(li);
      if (s.display !== "list-item" || s.listStyleType === "none" || s.listStylePosition !== "inside") return false;
      if (!/^(start|left)$/.test(s.textAlign) || s.direction === "rtl") return false;
      const rects = said(li).flatMap((p) => p.boxes);
      const first = rects.filter((r) => Math.abs(middle(r) - middle(rects[0])) < 4);
      const next = rects.filter((r) => !first.includes(r));
      return next.length && Math.min(...next.map((r) => r.left)) < Math.min(...first.map((r) => r.left)) - 8;
    });
    if (under.length) {
      below.push(`in the list \`${path(el)}\` the second line of "${short(under[0].innerText)}" begins below the bullet, not below ` +
        "the first word");
    }
  }
  add("out_of_line", below, (b) => b);
  // A list a few pixels further in than its name: neither in line with it nor below it.
  const nearly = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !el.closest("footer, [role=contentinfo]") || !seen(el) || el.children.length < 2) continue;
    const head = el.previousElementSibling;
    const parts = [...el.children].map(said).filter((p) => p.length).map(leftOf);
    if (!head || !said(head).length || parts.length < 2 || Math.max(...parts) - Math.min(...parts) > 1) continue;
    const off = parts[0] - leftOf(said(head));
    if (Math.abs(off) >= 2.5 && Math.abs(off) <= 7) {
      nearly.push(`the entries of \`${path(el)}\` begin ${Math.round(Math.abs(off))} px ${off > 0 ? "right" : "left"} of their heading ` +
        `"${short(head.innerText, 24)}": nearly in line with it, but not quite`);
    }
  }
  add("out_of_line", nearly, (n) => n);
  // A note over the whole width of the screen, whose line at its left is made for a box in the page.
  const washed = elements.filter((el) => {
    const s = style(el);
    const b = box(el);
    return wide >= 1000 && line(s, "Left") && parseFloat(s.borderLeftWidth) >= 2 && !line(s, "Right") && !line(s, "Bottom") && seen(el) &&
      b.left <= 0 && b.right >= wide - 1 && b.height < 300 && said(el).length && leftOf(said(el)) > 40;
  });
  add("no_margin", washed, (el) => `${name(el)} goes from one side of the screen to the other, so the line at its left stands at the very edge`);
}
