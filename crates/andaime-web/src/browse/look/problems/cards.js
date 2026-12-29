// Cards that stand crooked. Tells the later parts what is drawn on the page.
(
  { chain, style, short, box, seen, pinned, path, name },
  { add, by, elements, words, wide, CONTROLS, HEADS, inside, PICTURES, block, card, holds },
) => {
  // A group of cards: next to each other in one box, equally wide, and each drawn as a box of its own.
  const across = (a, b) => Math.min(box(a).bottom, box(b).bottom) - Math.max(box(a).top, box(b).top) > 1;
  /** The card that `el` is, or the only thing in it when that is one as wide. */
  const face = (el) => {
    if (card(el)) return el;
    const own = [...el.children].filter(seen);
    return own.length === 1 && card(own[0]) && box(own[0]).width > box(el).width - 4 ? own[0] : null;
  };
  // What is drawn on the page: words, pictures and controls.
  const solid = [...words.flatMap((t) => t.boxes.map((r) => ({ el: t.el, r }))), ...elements
    .filter((el) => (PICTURES.has(el.tagName) || el.matches(CONTROLS)) && !el.ownerSVGElement && seen(el)).map((el) => ({ el, r: box(el) }))]
    .filter((s) => s.r.width > 2 && s.r.height > 2);
  /** How far below the heading of a card the rest of it begins: `null` where that is meant, as for one thing in its middle. */
  const firstLine = (k) => {
    const head = k.querySelector(HEADS);
    const under = Math.max(...words.filter((t) => inside(t.el, head)).flatMap((t) => t.boxes.map((r) => r.bottom)));
    const rest = solid.filter((s) => inside(s.el, k) && !inside(s.el, head) && s.r.top > under - 4);
    const next = rest.sort((a, b) => a.r.top - b.r.top)[0];
    if (!next || !Number.isFinite(under) || k.querySelector("[aria-busy=true]") || rest.every((s) => s.el.closest(CONTROLS))) return null;
    const middle = Math.abs((next.r.left + next.r.right) / 2 - (box(k).left + box(k).right) / 2) < 4;
    return middle ? null : { head, gap: Math.round(next.r.top - under) };
  };
  const crooked = [];
  for (const el of elements) {
    if (!/grid|flex/.test(style(el).display)) continue;
    const kids = [...el.children].filter((k) => seen(k) && box(k).height > 1 && !/absolute|fixed/.test(style(k).position));
    // Cards of one row that end at different heights, though the next row begins on one line. Where each column
    // is filled by itself, the next card begins right below, an open answer is longer than a closed one, and what
    // people said, in cards without a heading, is as long as it is.
    const titled = (k) => k && box(k).height > 60 && k.querySelector(HEADS) && !k.querySelector("blockquote, q");
    const faces = by(kids.map(face).filter(titled), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    const rows = by(faces, (k) => Math.round(box(k).top)).sort((a, b) => box(a[0]).top - box(b[0]).top);
    // The same card with less in it, spread over its height: its first line hangs far below the heading.
    const slack = rows.map((row) => row.map(firstLine).filter(Boolean).sort((a, b) => a.gap - b.gap))
      .find((gaps) => gaps.length > 1 && gaps[0].gap < 40 && gaps.at(-1).gap - gaps[0].gap > 32);
    if (slack) {
      crooked.push(`in the cards of \`${path(el)}\` that stand side by side, the first line begins ${slack[0].gap} px below ` +
        `${name(slack[0].head)} and ${slack.at(-1).gap} px below ${name(slack.at(-1).head)}: let all begin at the same height, and leave ` +
        "the empty room at the end of the card");
    }
    const byHeight = (row) => [...row].sort((a, b) => box(b).height - box(a).height);
    if (rows.length > 1 && rows.slice(1).every((row, i) => box(row[0]).top >= box(byHeight(rows[i])[0]).bottom - 1) &&
      !el.querySelector("details[open], [aria-expanded=true]")) {
      const [high, ...others] = rows.map(byHeight).find((row) => box(row[0]).height - box(row.at(-1)).height > 12) || [];
      const told = (k) => `"${short(words.find((t) => inside(t.el, k))?.words, 24)}"`;
      if (high) {
        crooked.push(`the cards ${told(high)} and ${told(others.at(-1))} stand in one row of \`${path(el)}\`, but one is ` +
          `${Math.round(box(high).height)} px high and the other ${Math.round(box(others.at(-1)).height)} px`);
      }
    }
    const cards = by(kids.filter((k) => box(k).height > 60 && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (cards.length < 2) continue;
    // A heading in the cards' own grid pushes the last of them into a row by itself.
    const columns = new Set(kids.map((k) => Math.round(box(k).left / 2))).size;
    const head = kids.find((k) => !cards.includes(k) && !card(k) && !holds(k) && (k.matches(HEADS) || k.querySelector(HEADS)) &&
      Math.abs(box(k).width - box(cards[0]).width) < 3 && cards.some((c) => across(c, k)));
    if (head && cards.length <= columns && !cards.every((c) => across(c, cards[0]))) {
      crooked.push(`${name(head)} takes the place of a card in \`${path(el)}\`, so its ${cards.length} cards, which fit in one row, ` +
        "stand in two: put it above them");
    }
    // A text with room to spare is put in the middle, a longer one fills its box and begins at the left.
    const lines = by(cards.flatMap((c) => [...new Set(words.filter((t) => inside(t.el, c)).map((t) => block(t.el)))].filter((b) => b !== c)
      .map((b) => {
        const rects = words.filter((t) => block(t.el) === b).flatMap((t) => t.boxes);
        const [left, right] = [Math.min(...rects.map((r) => r.left)), Math.max(...rects.map((r) => r.right))];
        const rows = new Set(rects.map((r) => Math.round((r.top + r.height / 2) / 4))).size;
        const middle = Math.abs((left + right) / 2 - (box(c).left + box(c).right) / 2) < 3;
        return { b, rows, from: left - box(c).left, middle, as: `${b.tagName} ${b.className}` };
      })).filter((l) => /^(start|left)$/.test(style(l.b).textAlign) && style(l.b).direction !== "rtl"), (l) => l.as);
    for (const same of lines) {
      const [one, more] = [same.find((l) => l.rows === 1 && l.middle), same.find((l) => l.rows > 1)];
      if (one && more && one.from - more.from > 8) {
        crooked.push(`in the cards of \`${path(el)}\`, ${name(one.b)} stands in the middle and ${name(more.b)} begins at the left: ` +
          "give both the same alignment");
        break;
      }
    }
  }
  // Boxes one below the other whose lines begin at the left of a block that stands in the middle: in
  // each box somewhere else, by the length of its longest line.
  for (const el of elements) {
    if (el.children.length < 2) continue;
    const boxes = by([...el.children].filter((k) => box(k).height > 24 && seen(k) && card(k)), (k) => `${k.tagName} ${k.classList[0]}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (boxes.length < 2 || boxes.some((c, i) => i && (box(c).top < box(boxes[i - 1]).bottom - 2 || Math.abs(box(c).left - box(boxes[0]).left) > 2 ||
      Math.abs(box(c).width - box(boxes[0]).width) > 2))) continue;
    const starts = boxes.map((c) => {
      const mine = words.filter((t) => inside(t.el, c));
      const rects = mine.flatMap((t) => t.boxes);
      const rows = new Set(rects.map((r) => Math.round((r.top + r.height / 2) / 4))).size;
      if (rows < 2 || !mine.every((t) => /^(start|left)$/.test(style(block(t.el)).textAlign))) return undefined;
      const [left, right] = [Math.min(...rects.map((r) => r.left)), Math.max(...rects.map((r) => r.right))];
      const even = rects.every((r) => r.left - left < 2);
      return even && Math.abs((left + right) / 2 - (box(c).left + box(c).right) / 2) < 4 ? Math.round(left - box(c).left) : undefined;
    });
    if (starts.includes(undefined) || Math.max(...starts) - Math.min(...starts) < 4) continue;
    crooked.push(`the ${boxes.length} boxes one below the other in \`${path(el)}\` have their words ${starts.slice(0, 4).join(", ")} px from their ` +
      "left edge: each block of lines stands in the middle by itself. Let all begin on one line, or centre the lines too");
  }
  // Cards one below the other in a narrow column, and beside them nothing where more of them fit.
  // A column in the middle, as of a feed, is meant to be one.
  const reach = Math.max(0, ...solid.filter((s) => !s.el.closest("header, footer, nav, [role=banner], [role=contentinfo]") && !pinned(s.el))
    .map((s) => Math.min(wide, s.r.right)));
  for (const el of wide < 900 ? [] : elements) {
    if (el.children.length < 2 || !seen(el) || pinned(el) || el.closest("nav, aside, dialog, [role=dialog], [role=listbox], [role=menu]")) continue;
    const cards = by([...el.children].filter((k) => box(k).height > 100 && seen(k) && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (cards.length < 2 || cards.some((c, i) => i && box(c).top < box(cards[i - 1]).bottom - 1)) continue;
    const [first, last] = [box(cards[0]), box(cards[cards.length - 1])];
    const room = Math.round(reach - first.right);
    if (room < first.width + 16 || Math.abs(first.left + first.width / 2 - wide / 2) < wide / 10) continue;
    if (solid.some((s) => s.r.left >= first.right && s.r.bottom > first.top && s.r.top < last.bottom && !inside(s.el, el))) continue;
    const grid = [...chain(el)].find((a) => /grid/.test(style(a).display) && style(a).gridTemplateColumns.trim().split(/\s+/).length > 1 &&
      [...a.children].filter((k) => seen(k) && !/absolute|fixed/.test(style(k).position)).length === 1);
    crooked.push(`the ${cards.length} cards in \`${path(el)}\` stand one below the other, ${Math.round(first.width)} px wide, with ${room} px empty ` +
      "beside them: put them side by side" + (grid ? `. The columns are on \`${path(grid)}\`, whose only child is one box around the cards: ` +
      "they belong on that box" : ""));
  }
  // A bare heading that got half of the row, or a third of it, and its whole group of cards the other:
  // the columns were meant for the cards. One with columns of its own size, or that stays in sight, is meant.
  for (const el of elements) {
    if (!/grid/.test(style(el).display)) continue;
    const [head, group, ...more] = [...el.children].filter((k) => seen(k) && !/absolute|fixed/.test(style(k).position));
    if (!group || more.length || !head.matches(HEADS) || style(head).position === "sticky" || !across(head, group) ||
      Math.abs(box(head).width - box(group).width) > 3) continue;
    const cards = by([...group.children].filter((k) => box(k).height > 60 && seen(k) && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    const rows = new Set(cards.map((c) => Math.round(box(c).top / 4))).size;
    const under = Math.round(box(group).bottom - Math.max(...words.filter((t) => inside(t.el, head)).flatMap((t) => t.boxes.map((r) => r.bottom))));
    if (cards.length < 3 || rows < 2 || !(under > 200)) continue;
    crooked.push(`${name(head)} stands beside its ${cards.length} cards in \`${path(el)}\`, with ${under} px empty below it, and takes room from ` +
      `them: they stand in ${rows} rows, ${Math.round(box(group).width)} px wide. Put it above them, and let them have the whole width`);
  }
  add("uneven_cards", crooked, (c) => c);

  return { solid };
}
