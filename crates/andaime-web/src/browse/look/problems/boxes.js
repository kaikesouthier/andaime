// How boxes and the words in them are drawn and how they lie: borders, cards, layers, edges.
({ root, up, chain, style, box }, { CONTROLS, FRAME, rgba, OWN }) => {
  /** Whether its style moves `el`: a carousel or a ticker brings the rest into sight by itself. */
  const moves = (el) => ["transform", "translate", "animationName"].some((what) => style(el)[what] !== "none");
  const line = (s, side) => s[`border${side}Style`] !== "none" && parseFloat(s[`border${side}Width`]) > 0 &&
    rgba(s[`border${side}Color`])[3] > 0;
  const behind = (el) => {
    for (const a of chain(up(el))) if (rgba(style(a).backgroundColor)[3] > 0) return rgba(style(a).backgroundColor);
    return OWN.canvas;
  };
  const ends = (el, side) => {
    const s = style(el);
    const back = rgba(s.backgroundColor);
    return line(s, side) || (back[3] > 0 && `${back}` !== `${behind(el)}`);
  };
  /** Whether `el` was moved out of its place on purpose. */
  const placed = (el) => {
    const s = style(el);
    return /absolute|fixed|sticky/.test(s.position) || s.float !== "none" || moves(el) ||
      (s.position === "relative" && [s.top, s.right, s.bottom, s.left].some((v) => v !== "auto" && v !== "0px")) ||
      [s.marginTop, s.marginRight, s.marginBottom, s.marginLeft].some((v) => v.startsWith("-"));
  };

  const block = (el) => [...chain(el)].find((a) => !/^(inline|contents)$/.test(style(a).display)) || root;
  const control = (el) => el.closest(CONTROLS);
  const LOOK = ["color", "fontWeight", "fontStyle", "fontSize", "fontFamily"];
  const alike = (a, b) => LOOK.every((what) => style(a)[what] === style(b)[what]);
  const layer = (el) => {
    for (const a of chain(up(el))) {
      if (/absolute|fixed|sticky/.test(style(a).position) || a.matches("dialog, [popover]")) return a;
    }
    return root;
  };

  /** Whether `el` is drawn as a box of its own, as a card is. */
  const card = (el) => ["Top", "Left"].every((side) => ends(el, side)) || style(el).boxShadow !== "none";
  // A box with nothing but a card in it.
  const holds = (el) => [...el.children].some((c) => card(c) && box(c).width > box(el).width - 4 && box(c).height > box(el).height * 0.8);
  /** Whether `el` stands in the page's frame, such as its header. */
  const frame = (el) => [...chain(el)].some((a) => a.matches(FRAME) || (a.matches("header, footer") && !a.closest("main, article, section")));

  /** How far these pieces of text reach together. */
  const extent = (pieces) => {
    const rects = pieces.flatMap((t) => t.boxes);
    return { left: Math.min(...rects.map((r) => r.left)), right: Math.max(...rects.map((r) => r.right)),
      top: Math.min(...rects.map((r) => r.top)), bottom: Math.max(...rects.map((r) => r.bottom)) };
  };
  const leftOf = (pieces) => Math.min(...pieces.flatMap((p) => p.boxes.map((r) => r.left)));
  /** `el` and what is around it, up to `around`. */
  const upTo = (el, around) => {
    const way = [];
    for (const a of chain(el)) {
      way.push(a);
      if (a === around) break;
    }
    return way;
  };
  /** How much of the line between `from` and `to` lies between `lo` and `hi`. */
  const shares = (from, to, lo, hi) => Math.min(to, hi) - Math.max(from, lo);

  return { moves, line, ends, placed, block, control, alike, layer, card, holds, frame, extent, leftOf, upTo, shares };
}
