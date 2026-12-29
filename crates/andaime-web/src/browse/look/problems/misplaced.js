// What is in the wrong place, too large for what it says, or not there.
(
  { root, style, short, box, seen, pinned, path, name },
  { add, elements, words, wide, controls, CONTROLS, HAS_WORDS, inside, ends, block },
  { said, boxed },
) => {
  // A button as wide as the page for one word.
  const vast = wide < 1000 ? [] : controls.filter((el) => el.matches("button, a, [role=button], input[type=submit]") && box(el).width >= 640 && box(el).height < 90 &&
    ends(el, "Left") && ends(el, "Right") && (el.innerText || el.value || "").trim().length <= 28 && !el.querySelector("img, picture") &&
    !el.matches("[aria-expanded], [aria-haspopup], [role=tab]") && !el.closest("summary, table, ul, ol, nav, [role=menu], [role=tablist], [role=listbox]"));
  add("stretched", vast, (el) => `${name(el)} is ${Math.round(box(el).width)} px wide for so few words: let it be as wide as they are (\`justify-self: start\`)`);
  // A line of the page at the edge of the screen, while its header, its text and its footer stand in one column.
  if (wide >= 1024 && style(root).direction !== "rtl") {
    const spots = (list) => list.map((t) => Math.min(...t.boxes.map((r) => r.left)));
    const heads = words.filter((t) => t.el.closest("h1, h2") && !pinned(t.el) && !t.el.closest("nav, aside, dialog"));
    const edges = words.filter((t) => t.el.closest("header, [role=banner], footer, [role=contentinfo]") && !t.el.closest("main, article, section"));
    const column = Math.min(...spots(heads), Infinity);
    if (Number.isFinite(column) && column > 100 && edges.length && Math.min(...spots(edges)) > Math.max(100, 0.6 * column)) {
      const strays = words.filter((t) => HAS_WORDS.test(t.words) && !pinned(t.el) && !t.el.closest("aside, table, pre, dialog, header, footer, [role=dialog], [aria-hidden=true]") &&
        spots([t])[0] < column / 3 && spots([t])[0] >= 0 && style(block(t.el)).textAlign !== "center");
      const rows = new Set(strays.map((t) => Math.round(t.boxes[0].top / 12)));
      const letters = (list) => list.reduce((n, t) => n + t.words.length, 0);
      if (strays.length && rows.size <= 4 && letters(strays) < 0.1 * letters(words)) {
        add("out_of_line", [strays], (all) => `"${short(all.map((t) => t.words).join(" "), 60)}" in \`${path(all[0].el)}\` stands ${Math.round(spots([all[0]])[0])} px from the edge of the ` +
          `screen, while the page's own column begins at ${Math.round(column)} px: put it into the container the rest is in`);
      }
    }
  }
  // A card that goes from edge to edge of a phone.
  if (wide < 700) {
    const full = boxed.filter((f) => f.b.left <= 1 && f.b.right >= wide - 1 && f.b.height >= 40 && !f.held && f.on === root && !f.el.matches("dialog, main, header, footer") &&
      ["TopLeft", "TopRight", "BottomLeft", "BottomRight"].every((c) => parseFloat(style(f.el)[`border${c}Radius`]) >= 4) && said(f.el).length);
    add("no_margin", full.filter((f) => !full.some((o) => o !== f && inside(f.el, o.el))), (f) => `the box ${name(f.el)} has round corners and touches both sides of the screen: ` +
      "it stands outside the page's container");
  }
  // A name whose value is missing.
  const empty = elements.filter((el) => el.localName === "dd" && !said(el).length && !el.querySelector(`img, svg, canvas, video, progress, meter, ${CONTROLS}`) &&
    !el.closest("[aria-busy=true]") && el.previousElementSibling?.localName === "dt" && seen(el.previousElementSibling) && said(el.previousElementSibling).length &&
    ["::before", "::after"].every((w) => /^(none|normal|"")$/.test(getComputedStyle(el, w).content)) && el.checkVisibility());
  add("nameless_cells", empty, (el) => `"${short(el.previousElementSibling.innerText)}" in \`${path(el.parentElement)}\` stands there without a value: say "none" or leave the line out`);
}
