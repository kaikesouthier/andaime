// What stands too near its neighbour. Tells the later parts which boxes are drawn on all four sides.
(
  { doc, root, chain, style, short, box, seen, pin, path, name },
  {
    add, elements, words, controls, FIELDS, CONTROLS, TICKS, CODE, HEADS, HAS_WORDS, inside, rgba, PICTURES, line,
    ends, block, control, layer, extent, shares,
  },
  { solid, said },
) => {
  // Boxes that touch each other. Parts that are meant to be one piece, such as a field with its button or a
  // tab and its page, have no round corners where they meet.
  const SIDES = ["Top", "Right", "Bottom", "Left"];
  const CORNERS = { Top: ["TopLeft", "TopRight"], Right: ["TopRight", "BottomRight"], Bottom: ["BottomLeft", "BottomRight"], Left: ["TopLeft", "BottomLeft"] };
  const shaded = (s) => s.boxShadow !== "none" && s.boxShadow.split(/,(?![^(]*\))/).some((one) => {
    if (/inset/.test(one) || rgba(/[a-z-]+\([^)]*\)/.exec(one)?.[0] ?? "#0000")[3] <= 0.02) return false;
    // Without blur or spread it is a line along one side.
    const [, , blur = 0, spread = 0] = (one.replace(/[a-z-]+\([^)]*\)/, "").match(/-?[\d.]+px/g) ?? []).map(parseFloat);
    return blur + spread >= 1;
  });
  const lifted = (el) => {
    const s = style(el);
    return /absolute|fixed|sticky/.test(s.position) || s.float !== "none" || s.transform !== "none" || s.translate !== "none" ||
      SIDES.some((side) => s[`margin${side}`].startsWith("-"));
  };
  const frames = elements.filter((el) => el !== root && el !== doc.body && !el.ownerSVGElement && !PICTURES.has(el.tagName) &&
    !el.matches(TICKS) && !/^(inline|contents|table-(?!caption).*)$/.test(style(el).display) && box(el).width >= 40 && box(el).height >= 20 &&
    !el.closest("[aria-hidden=true]") && !lifted(el) && seen(el)).map((el) => {
    const shade = shaded(style(el));
    return { el, b: box(el), held: pin(el), on: layer(el), drawn: SIDES.filter((side) => shade || ends(el, side)) };
  }).filter((f) => f.drawn.length);
  const boxed = frames.filter((f) => f.drawn.length === 4);
  /** Whether `f` has a round corner on `side`, where `o` lies along it. */
  const roundTo = (f, side, o) => CORNERS[side].some((corner) => {
    if (parseFloat(style(f.el)[`border${corner}Radius`]) < 3) return false;
    const x = /Left/.test(corner) ? f.b.left : f.b.right;
    const y = /Top/.test(corner) ? f.b.top : f.b.bottom;
    return /Top|Bottom/.test(side) ? x > o.b.left - 4 && x < o.b.right + 4 : y > o.b.top - 4 && y < o.b.bottom + 4;
  });
  const twin = (a, b) => a.el.parentElement === b.el.parentElement && a.el.tagName === b.el.tagName && a.el.className === b.el.className;
  const stuckTo = [];
  const meet = (a, b, side, other) => {
    const down = side === "Bottom";
    const gap = down ? b.b.top - a.b.bottom : b.b.left - a.b.right;
    const button = down && a.el.matches(FIELDS) && b.el.matches("button, [role=button], input[type=submit], a");
    if (gap < -1.5 || gap >= (button ? 4 : 2) || a.held !== b.held || a.on !== b.on || inside(a.el, b.el) || inside(b.el, a.el)) return;
    const along = down ? shares(a.b.left, a.b.right, b.b.left, b.b.right) : shares(a.b.top, a.b.bottom, b.b.top, b.b.bottom);
    const least = down ? Math.min(a.b.width, b.b.width) : Math.min(a.b.height, b.b.height);
    if (along < Math.max(18, least / 2)) return;
    // The days of a calendar, the keys of a keyboard.
    if (twin(a, b) && [a, b].every((f) => f.b.width <= 64 && f.b.height <= 64)) return;
    const together = a.el.closest("table, [role=table], [role=grid], [role=tablist], [role=radiogroup], [role=menu], [role=listbox]");
    if (together && together === b.el.closest("table, [role=table], [role=grid], [role=tablist], [role=radiogroup], [role=menu], [role=listbox]")) return;
    // Square boxes of one width, one on the other, are made as one: a name and its file.
    const uneven = Math.abs(a.b.left - b.b.left) > 3 || Math.abs(a.b.right - b.b.right) > 3;
    // Parts that fill one frame from side to side are the parts of it.
    const frame = boxed.filter((f) => inside(a.el, f.el) && inside(b.el, f.el)).sort((x, y) => x.b.width * x.b.height - y.b.width * y.b.height)[0];
    const fills = (f) => (down ? f.b.left - frame.b.left < 2.5 && frame.b.right - f.b.right < 2.5 : f.b.top - frame.b.top < 2.5 && frame.b.bottom - f.b.bottom < 2.5);
    if (frame && fills(a) && fills(b)) return;
    // A border left out just there says that the two are joined.
    const open = (f, at) => !line(style(f.el), at) && SIDES.some((s) => line(style(f.el), s));
    if (open(a, side) || open(b, other)) return;
    const framed = (f) => SIDES.every((s) => line(style(f.el), s));
    if (!roundTo(a, side, b) && !roundTo(b, other, a) && !(down && gap > -0.5 && !twin(a, b) && uneven && framed(a) && framed(b))) return;
    stuckTo.push({ a, b, gap: Math.max(0, Math.round(gap)), down });
  };
  const byTop = frames.filter((f) => f.drawn.includes("Top")).sort((a, b) => a.b.top - b.b.top);
  const byLeft = frames.filter((f) => f.drawn.includes("Left")).sort((a, b) => a.b.left - b.b.left);
  const near = (list, from, to, at) => {
    let [lo, hi] = [0, list.length];
    while (lo < hi) {
      const m = (lo + hi) >> 1;
      if (list[m].b[at] < from) lo = m + 1;
      else hi = m;
    }
    const some = [];
    for (; lo < list.length && list[lo].b[at] < to; lo++) some.push(list[lo]);
    return some;
  };
  for (const a of frames) {
    if (a.drawn.includes("Bottom")) for (const b of near(byTop, a.b.bottom - 1.5, a.b.bottom + 4, "top")) meet(a, b, "Bottom", "Top");
    if (a.drawn.includes("Right")) for (const b of near(byLeft, a.b.right - 1.5, a.b.right + 2, "left")) meet(a, b, "Right", "Left");
  }
  // Of boxes in boxes that all end at the same place, the largest are told.
  const size = (f) => f.b.width * f.b.height;
  const related = (a, b) => inside(a.el, b.el) || inside(b.el, a.el);
  const apartTold = [];
  for (const p of stuckTo.sort((x, y) => size(y.a) + size(y.b) - size(x.a) - size(x.b))) {
    if (!apartTold.some((q) => related(p.a, q.a) && related(p.b, q.b))) apartTold.push(p);
  }
  apartTold.sort((x, y) => x.a.b.top - y.a.b.top);
  add("stuck_together", apartTold, ({ a, b, gap, down }) => `${name(a.el)} and ${name(b.el)} ${down ? "below" : "beside"} it are two boxes with ` +
    `${gap || "no"}${gap ? " px" : " room"} between them. Give the box around both a \`gap\`, as everywhere on the site`);

  // Words at the edge of a box they are not in: a heading on top of a table, a sentence that runs into a button.
  const touching = [];
  const ownBox = (t, f) => {
    for (const a of chain(t.el)) {
      if (inside(f.el, a)) return false;
      if (a !== t.el && style(a).display === "contents") continue;
      if (SIDES.some((side) => ends(a, side)) || shaded(style(a)) || lifted(a)) return true;
    }
    return true;
  };
  for (const t of words) {
    if (!HAS_WORDS.test(t.words) || t.el.closest(`${CODE}, [aria-hidden=true], caption, legend, label, figcaption, dt, option`)) continue;
    const s = style(t.el);
    const [first, last] = [t.boxes[0], t.boxes.at(-1)];
    const lead = Math.max(0, ((parseFloat(style(block(t.el)).lineHeight) || 1.2 * parseFloat(s.fontSize)) - first.height) / 2);
    const hit = boxed.map((f) => {
      if (f.el.matches(FIELDS) || f.held !== pin(t.el)) return null;
      const wideEnough = (r) => shares(r.left, r.right, f.b.left, f.b.right) >= Math.min(20, r.width * 0.8);
      const under = first.top - lead - f.b.bottom;
      const above = f.b.top - last.bottom - lead;
      if (under > -2 && under < 1.5 && wideEnough(first)) return { f, where: "right below" };
      if (above > -2 && above < 1.5 && wideEnough(last) && !f.el.matches(CONTROLS)) return { f, where: "right above" };
      const beside = [first, last].find((r) => r.top + r.height / 2 > f.b.top && r.top + r.height / 2 < f.b.bottom &&
        ((f.b.left - r.right > -1 && f.b.left - r.right < 2.5) || (r.left - f.b.right > -1 && r.left - f.b.right < 2.5)));
      return beside && !/[([/“‘"'-]$/.test(t.words) && !/^[)\].,;:!?/”’"'-]/.test(t.words) ? { f, where: "against" } : null;
    }).filter(Boolean).find(({ f }) => !inside(t.el, f.el) && !inside(f.el, t.el) && !ownBox(t, f) &&
      !(control(t.el) && control(t.el) === control(f.el)) && !(t.el.closest("table") && t.el.closest("table") === f.el.closest("table")));
    if (hit && !touching.some((o) => block(o.t.el) === block(t.el) && o.f === hit.f)) touching.push({ t, ...hit });
  }
  add("stuck_together", touching, ({ t, f, where }) => `"${short(t.words)}" in \`${path(t.el)}\` stands ${where} the edge of ${name(f.el)}, ` +
    "with no room between them");

  // The name of a field that stands nearer to the field above than to its own.
  const astray = [];
  for (const field of controls) {
    const label = field.matches(FIELDS) && !field.matches(TICKS) && field.labels?.[0];
    if (!label || !seen(label)) continue;
    const own = said(label).filter((t) => !inside(t.el, field));
    if (!own.length) continue;
    const [l, f] = [extent(own), box(field)];
    if (l.bottom > f.top + 2) continue;
    const beyond = [...controls.filter((o) => o !== field && o.matches(`${FIELDS}, button`) && !o.matches(TICKS) && !inside(o, label)).map((o) => ({ el: o, r: box(o) })),
      ...words.filter((t) => !inside(t.el, label)).flatMap((t) => t.boxes.map((r) => ({ el: t.el, r })))]
      .filter((o) => o.r.bottom <= l.top + 2 && shares(o.r.left, o.r.right, l.left, l.right) > 8).sort((a, b) => b.r.bottom - a.r.bottom)[0];
    if (!beyond || !beyond.el.matches(`${FIELDS}, button`)) continue;
    const [above, below] = [l.top - beyond.r.bottom, f.top - l.bottom];
    if (above < 24 && above < below - 1.5) astray.push({ label, above, below, prev: beyond.el });
  }
  add("stuck_together", astray, (a) => `the label ${name(a.label)} stands ${Math.max(0, Math.round(a.above))} px below ${name(a.prev)} and ${Math.round(a.below)} px ` +
    "above its own field: it has to be nearer to its own");

  // A heading nearer to what ends above it than to what it is the heading of.
  const leaning = [];
  for (const el of elements) {
    if (!el.matches(HEADS) || !seen(el) || el.closest(`[aria-hidden=true], nav, table, ${CONTROLS}`)) continue;
    const mine = said(el);
    if (!mine.length) continue;
    const h = extent(mine);
    const around = boxed.filter((f) => inside(el, f.el)).sort((a, b) => size(a) - size(b))[0];
    const others = [...solid.filter((s) => !inside(s.el, el)), ...boxed.filter((f) => !inside(el, f.el) && !inside(f.el, el)).map((f) => ({ el: f.el, r: f.b, frame: true }))]
      .filter((o) => shares(o.r.left, o.r.right, h.left, h.right) > 8 && (!around || inside(o.el, around.el)) && pin(o.el) === pin(el));
    const above = others.filter((o) => o.r.bottom <= h.top + 3).sort((a, b) => b.r.bottom - a.r.bottom)[0];
    const below = others.filter((o) => o.r.top >= h.bottom - 3).sort((a, b) => a.r.top - b.r.top)[0];
    if (!above || !below) continue;
    // A short line over a heading, a sign or a label belongs to it.
    const ended = above.frame || above.el.matches(FIELDS) || (block(above.el).innerText || "").length >= 60;
    const [up, down] = [h.top - above.r.bottom, below.r.top - h.bottom];
    if (ended && up < 20 && up + 8 < down && 1.6 * up < down && down < 80) leaning.push({ el, up: Math.max(0, Math.round(up)), down: Math.round(down), above: above.el });
  }
  add("stuck_together", leaning, (l) => `the heading ${name(l.el)} stands ${l.up} px below ${name(l.above)}, which it has nothing to do with, and ${l.down} px above ` +
    "its own text: turn that round");

  return { boxed };
}
