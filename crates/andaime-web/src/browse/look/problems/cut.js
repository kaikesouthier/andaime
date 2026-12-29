// What is cut off, or goes on where its box has ended.
(
  { doc, root, chain, style, box, seen, path, name },
  { touch, add, elements, words, moves, ends, placed },
  { past, cutsPage },
) => {
  // --- A scroll bar for next to nothing ------------------------------------------------------------
  // Told to scroll one way, a box scrolls the other way too, by whatever stands out of it. Where the
  // scroll bar floats, as on a phone, nobody sees that.
  const stray = [];
  for (const el of touch ? [] : elements) {
    if (el === root || el === doc.body || !seen(el) || el.matches("textarea, select, input") || style(el).scrollbarWidth === "none") continue;
    for (const [way, over, room, at] of [["up and down", "overflowY", el.scrollHeight - el.clientHeight, "scrollTop"],
      ["sideways", "overflowX", el.scrollWidth - el.clientWidth, "scrollLeft"]]) {
      if (!/auto|scroll/.test(style(el)[over]) || room < 1 || room > 4) continue;
      const before = el[at];
      el.scrollTo({ [at === "scrollTop" ? "top" : "left"]: 99, behavior: "instant" });
      const moved = Math.abs(el[at] - before) >= 0.5 || before > 0;
      el.scrollTo({ [at === "scrollTop" ? "top" : "left"]: before, behavior: "instant" });
      if (moved) stray.push({ el, way, room });
    }
  }
  add("stray_scroll", stray, ({ el, way, room }) => `\`${path(el)}\` scrolls ${way} by ${room} px, and shows a scroll bar for it: ` +
    `make room for what stands out of it, or set \`${way === "sideways" ? "overflow-x" : "overflow-y"}: hidden\` (one direction set to ` +
    "`auto` makes the other scroll too)");

  // --- Text cut off --------------------------------------------------------------------------------
  const cut = [];
  if (cutsPage) {
    for (const p of past) if (p.words || p.el.innerText?.trim()) cut.push({ el: p.el, why: "runs off the right edge of the screen" });
  }
  const fades = (el) => style(el).maskImage !== "none" || ["::before", "::after"].some((w) => {
    const s = getComputedStyle(el, w);
    return s.content !== "none" && s.backgroundImage !== "none";
  });
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    let steps = 0;
    for (const a of chain(t.el)) {
      if (a === doc.body || a === root || moves(a) || steps++ > 3) break;
      const s = style(a);
      if (/auto|scroll/.test(s.overflowY + s.overflowX)) break;
      if (!/hidden|clip/.test(s.overflowY + s.overflowX)) continue;
      if (s.webkitLineClamp !== "none" || s.textOverflow === "ellipsis" || fades(a)) break;
      const b = box(a);
      const size = parseFloat(style(t.el).fontSize);
      // The letters themselves, without the room above and below them.
      const half = t.boxes.find((r) => {
        const middle = r.top + r.height / 2;
        const [top, bottom] = [middle - size * 0.36, middle + size * 0.36];
        const lost = Math.max(0, b.top - top) + Math.max(0, bottom - b.bottom);
        return lost > size * 0.2 && lost < size * 0.72;
      });
      if (half) cut.push({ el: t.el, why: `is cut through by the edge of \`${path(a)}\`` });
      else if (steps <= 2 && s.whiteSpace === "nowrap" && t.boxes.some((r) => r.left < b.right - 2 && r.right > b.right + 3)) {
        cut.push({ el: t.el, why: `is wider than \`${path(a)}\`, which cuts it off` });
      }
      break;
    }
  }
  // Words that begin on the screen and end behind an edge that hides them: a page made to fit by
  // cutting it. What begins near that edge is meant to go on there (the next card of a carousel), but
  // not in a bar of links and buttons, where the last one is just cut.
  const BARS = "header, nav, footer, form, [role=banner], [role=navigation], [role=toolbar]";
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    for (const a of chain(t.el)) {
      const s = style(a);
      if (a === doc.body || a === root || moves(a) || /auto|scroll/.test(s.overflowX)) break;
      if (!/hidden|clip/.test(s.overflowX)) continue;
      if (s.webkitLineClamp !== "none" || s.textOverflow === "ellipsis" || fades(a)) break;
      const b = box(a);
      const until = t.el.closest(BARS) ? b.right - 2 : b.left + b.width / 2;
      if (t.boxes.some((r) => r.left > b.left - 2 && r.left < until && r.right > b.right + 3)) {
        cut.push({ el: t.el, why: `is cut off by the right edge of \`${path(a)}\`: its overflow is hidden, so nobody can read the rest` });
        break;
      }
    }
  }
  // Words that go on where the box they stand in has ended.
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    const size = parseFloat(style(t.el).fontSize);
    for (const a of chain(t.el)) {
      const s = style(a);
      if (a === doc.body || a === root || s.overflowX !== "visible" || s.overflowY !== "visible") break;
      if (!/^(inline|contents)$/.test(s.display) && (ends(a, "Right") || ends(a, "Bottom"))) {
        const b = box(a);
        const right = ends(a, "Right") && t.boxes.some((r) => r.left > b.left - 2 && r.left < b.right && r.right > b.right + 3);
        const below = ends(a, "Bottom") && t.boxes.some((r) => r.top + r.height / 2 + size * 0.36 > b.bottom + 3);
        if (right || below) {
          cut.push({ el: t.el, why: `runs out of its box \`${path(a)}\` ${right ? "on the right" : "at the bottom"}` });
        }
        break;
      }
      if (placed(a)) break;
    }
  }
  // Letters in a drawing do not wrap: what is longer than the drawing, or than the box drawn around
  // it, goes on past its edge.
  const level = (el) => {
    const m = el.getScreenCTM();
    return m && Math.abs(m.b) < 0.001 && Math.abs(m.c) < 0.001;
  };
  const outlined = new Map();
  for (const el of elements) {
    if (el.tagName !== "text" || !el.ownerSVGElement || !el.textContent.trim() || !seen(el) || !level(el)) continue;
    if ([...chain(el)].some((a) => a.ownerSVGElement && moves(a))) continue;
    let svg = el.ownerSVGElement;
    while (svg.ownerSVGElement) svg = svg.ownerSVGElement;
    if (/slice/.test(svg.getAttribute("preserveAspectRatio") || "")) continue;
    const r = box(el);
    const b = box(svg);
    if (/hidden|clip/.test(style(svg).overflowX) && ((r.left > b.left - 2 && r.right > b.right + 3) ||
      (r.right < b.right + 2 && r.left < b.left - 3))) {
      cut.push({ el, why: `is cut off by the edge of the drawing \`${path(svg)}\`` });
      continue;
    }
    if (!outlined.has(svg)) {
      outlined.set(svg, [...svg.querySelectorAll("rect")].filter((o) => {
        const s = style(o);
        return s.stroke !== "none" && parseFloat(s.strokeWidth) > 0 && seen(o);
      }).map(box));
    }
    const middle = r.top + r.height / 2;
    const around = outlined.get(svg)
      .filter((o) => o.height >= r.height && o.left - 1 <= r.left && r.left < o.right && o.top < middle && middle < o.bottom)
      .sort((m, n) => m.width * m.height - n.width * n.height)[0];
    if (around && r.right > around.right + 3) {
      cut.push({ el, why: `is ${Math.round(r.right - around.right)} px longer than the box drawn around it` });
    }
  }
  add("cut_text", cut.filter((c, i) => cut.findIndex((d) => d.el === c.el) === i), (c) => `${name(c.el)} ${c.why}`);
}
