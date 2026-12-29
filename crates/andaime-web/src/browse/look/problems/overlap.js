// What lies over something else, and words that stand together as if they were one.
(
  { chain, style, short, pin, path, name },
  { add, words, controls, CODE, inside, at, rgba, paints, moves, ends, block, control, alike, layer },
) => {
  // --- Text over text ------------------------------------------------------------------------------
  // The page goes on under a bar that stays in place. What stands in one bar is compared like the rest.
  const lines = [];
  words.forEach((t, i) => {
    if (t.el.closest("[aria-hidden=true]") || rgba(style(t.el).color)[3] === 0) return;
    const size = parseFloat(style(t.el).fontSize);
    const held = pin(t.el);
    for (const r of t.boxes) {
      const middle = r.top + r.height / 2;
      lines.push({ i, el: t.el, held, left: r.left, right: r.right, top: middle - size * 0.35, bottom: middle + size * 0.35 });
    }
  });
  lines.sort((a, b) => a.top - b.top);
  const pairs = new Map();
  lines.forEach((a, n) => {
    for (let m = n + 1; m < lines.length && lines[m].top < a.bottom && pairs.size < 40; m++) {
      const b = lines[m];
      const pair = `${Math.min(a.i, b.i)} ${Math.max(a.i, b.i)}`;
      if (a.i === b.i || a.held !== b.held || pairs.has(pair)) continue;
      const across = Math.min(a.right, b.right) - Math.max(a.left, b.left);
      const down = Math.min(a.bottom, b.bottom) - b.top;
      if (across > 4 && down > 0.3 * Math.min(a.bottom - a.top, b.bottom - b.top)) {
        pairs.set(pair, { a, b, x: Math.max(a.left, b.left) + across / 2, y: b.top + down / 2 });
      }
    }
  });
  const mixed = [...pairs.values()].filter(({ a, b, x, y }) => {
    const stack = at(x, y, a.el) || [];
    const [i, j] = [stack.indexOf(a.el), stack.indexOf(b.el)];
    // Both are there, and nothing drawn above the lower one hides it.
    return i >= 0 && j >= 0 && !stack.slice(0, Math.max(i, j)).some(paints);
  });
  add("overlap", mixed, ({ a, b }) => `the text of ${name(a.el)} lies over the text of ${name(b.el)}`);

  // Words of two neighbours with no room between them: "ServersSites" for a list of Servers and Sites.
  const glued = [];
  // In one line of one box, such as a name and what it is, a word may have a part of its own look ("OpenStreet Map"):
  // there a capital in the middle of a word tells that a space is missing, when both parts look alike or when
  // they are all there is and each has a box of its own.
  const runsOn = (a, b) => {
    const [from, to] = [words[a.i], words[b.i]];
    if (!/\p{Ll}{3}$/u.test(from.words) || !/^\p{Lu}\p{Ll}/u.test(to.words) || !/\s/.test(from.words + to.words) ||
      /\s$/.test(from.node.data) || /^\s/.test(to.node.data) || a.el.closest(`h1, ${CODE}`) ||
      from.boxes.at(-1).right !== a.right || to.boxes[0].left !== b.left || (control(a.el) && control(a.el) === control(b.el))) return false;
    let next = from.node.nextSibling;
    while (next?.nodeType === Node.COMMENT_NODE) next = next.nextSibling;
    if (a.el === b.el) return next === to.node;
    const around = block(a.el);
    const apart = a.el !== around && b.el !== around && !inside(a.el, b.el) && !inside(b.el, a.el);
    return alike(a.el, b.el) || (apart && words.find((t) => inside(t.el, around)) === from);
  };
  const turned = (el) => [...chain(el)].some((e) => moves(e) || style(e).rotate !== "none");
  // "Current balance€5.01": a name and its amount, each with a look of its own, or in a box of its own.
  const amounts = (a, b) => {
    const [from, to] = [words[a.i], words[b.i]];
    return /\p{L}{3}:?$/u.test(from.words) && /^(?:[\p{Sc}]|R\$|US\$)\s?\d|^\d+(?:[.,]\d+)?\s?(?:%|[KMGT]i?B\b|ms\b|EUR\b|USD\b)/u.test(to.words) && from.el !== to.el &&
      !/\s$/.test(from.node.data) && !/^\s/.test(to.node.data) && !a.el.closest(CODE);
  };
  lines.forEach((a, n) => {
    for (let m = 0; m < lines.length; m++) {
      const b = lines[m];
      if (m === n || a.i === b.i || a.held !== b.held || Math.abs(a.top - b.top) > 3 || Math.abs(a.bottom - b.bottom) > 3) continue;
      const gap = b.left - a.right;
      if (gap < -2 || gap > 1.5 || glued.length >= 40) continue;
      const [from, to] = [words[a.i].words, words[b.i].words];
      if (from.length < 2 || to.length < 2) continue;
      if (amounts(a, b) && !turned(a.el) && !turned(b.el)) glued.push({ a, b, from, to });
      if (amounts(a, b) || !/[\p{L}\p{N}]$/u.test(from) || !/^[\p{L}\p{N}]/u.test(to)) continue;
      // A number and its unit, and the two halves of a name in one link, belong together.
      if ((/\d$/.test(from) && to.length <= 4) || (control(a.el) && control(a.el) === control(b.el))) continue;
      const [one, two] = [block(a.el), block(b.el)];
      if ((one === two || inside(one, two) || inside(two, one)) && !runsOn(a, b)) continue;
      if (turned(a.el) || turned(b.el)) continue;
      const split = (el, other, side) => [...chain(el)].slice(0, 6).some((e) => !inside(other, e) && ends(e, side));
      if (split(a.el, b.el, "Right") || split(b.el, a.el, "Left")) continue;
      glued.push({ a, b, from, to });
    }
  });
  add("glued_text", glued, (g) => `"${short(g.from, 24)}" and "${short(g.to, 24)}" (\`${path(g.a.el)}\`, \`${path(g.b.el)}\`) stand ` +
    "side by side with no room between them, and read as one word");

  // --- Controls over controls -----------------------------------------------------------------------
  const rects = controls.flatMap((el) => [...el.getClientRects()].map((r) => ({
    el, held: pin(el), left: r.left + scrollX, right: r.right + scrollX, top: r.top + scrollY, bottom: r.bottom + scrollY,
  })));
  rects.sort((a, b) => a.top - b.top);
  const crossed = [];
  rects.forEach((a, n) => {
    for (let m = n + 1; m < rects.length && rects[m].top < a.bottom; m++) {
      const b = rects[m];
      if (a.held !== b.held || a.el === b.el || inside(a.el, b.el) || inside(b.el, a.el) || layer(a.el) !== layer(b.el)) continue;
      const across = Math.min(a.right, b.right) - Math.max(a.left, b.left);
      const down = Math.min(a.bottom, b.bottom) - b.top;
      if (across < 4 || down < 4) continue;
      const size = (r) => (r.right - r.left) * (r.bottom - r.top);
      const share = (across * down) / Math.min(size(a), size(b));
      // One wholly inside the other is meant: a button in a search field, a link over a card.
      if (share < 0.15 || share > 0.95 || crossed.some((c) => c.a.el === a.el && c.b.el === b.el)) continue;
      crossed.push({ a, b, share });
    }
  });
  add("overlap", crossed, ({ a, b }) => `${name(a.el)} and ${name(b.el)} overlap`);
}
