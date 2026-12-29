// The room around words: at the edge of the screen, in their box, and between the lines.
({ doc, root, chain, style, box, seen, path, name }, { add, elements, words, wide, controls, inside, moves, ends, placed }) => {
  const start = (t) => {
    const s = style(t.el);
    if (s.direction === "rtl") return wide - Math.max(...t.boxes.map((r) => r.right));
    return Math.min(...t.boxes.map((r) => r.left));
  };
  const flush = words.filter((t) => {
    if (t.words.length < 2 || t.el.closest("[aria-hidden=true]")) return false;
    const from = start(t);
    if (from > 3 || from < -3) return false;
    for (const a of chain(t.el)) if (moves(a) || (a !== doc.body && a !== root && /auto|scroll/.test(style(a).overflowX))) return false;
    return true;
  });
  add("no_margin", [...new Set(flush.map((t) => t.el))], (el) =>
    `${name(el)} begins at the very edge of the screen: nothing keeps the page's text away from its sides`);

  // Words that stand on the line drawn around them, or at the edge of its color.
  const tight = new Map();
  for (const t of words) {
    if (t.el.closest("pre, code, samp, legend, [aria-hidden=true]")) continue;
    const rtl = style(t.el).direction === "rtl";
    const side = rtl ? "Right" : "Left";
    for (const a of chain(t.el)) {
      if (a === doc.body || a === root || moves(a)) break;
      if (!/^(inline|contents)$/.test(style(a).display) && ends(a, side)) {
        const b = box(a);
        const edge = parseFloat(style(a)[`border${side}Width`]) || 0;
        const near = rtl ? b.right - edge - Math.max(...t.boxes.map((r) => r.right)) : Math.min(...t.boxes.map((r) => r.left)) - b.left - edge;
        // At the edge of the screen `alignment.js` tells it, and a small tag may be small.
        const wholeScreen = b.left < 4 && b.right > wide - 4;
        if (near < 2.5 && near > -2 && b.width >= 100 && b.height >= 28 && !wholeScreen) {
          const around = a.closest("table") || a;
          if (!tight.has(around)) tight.set(around, []);
          tight.get(around).push(t.el);
        }
        break;
      }
      if (placed(a)) break;
    }
  }
  add("no_padding", [...tight], ([around, els]) =>
    `${name(els[0])}${els.length > 1 ? ` and ${els.length - 1} more` : ""} touch${els.length > 1 ? "" : "es"} the edge of the box \`${path(around)}\`: it has no padding`);
  const squeezed = controls.filter((el) => {
    if (!el.matches("button, a, [role=button]") || !ends(el, "Left") || style(el).display === "inline") return false;
    const mine = words.filter((t) => inside(t.el, el));
    return mine.length > 0 && box(el).width >= 60 && box(el).height < 1.35 * Math.max(...mine.map((t) => parseFloat(style(t.el).fontSize)));
  });
  add("no_padding", squeezed, (el) => `${name(el)} is only ${Math.round(box(el).height)} px high, no more than its letters`);

  // One line of a paragraph further down than the others, pushed there by something taller.
  const uneven = [];
  for (const el of elements) {
    if (!el.matches("p, li, dd") || !seen(el) || el.querySelector("br, img, svg, video, canvas, input, select, sup, sub, ul, ol, p, div")) continue;
    const mine = words.filter((t) => inside(t.el, el));
    const sizes = new Set(mine.map((t) => style(t.el).fontSize));
    if (!mine.length || sizes.size !== 1 || el.closest("pre")) continue;
    const middles = [];
    for (const r of mine.flatMap((t) => t.boxes)) {
      const y = r.top + r.height / 2;
      if (!middles.some((m) => Math.abs(m - y) < 4)) middles.push(y);
    }
    if (middles.length < 3) continue;
    middles.sort((a, b) => a - b);
    const steps = middles.slice(1).map((m, i) => m - middles[i]);
    const [least, most] = [Math.min(...steps), Math.max(...steps)];
    // Much further apart, something stands between them.
    if (most > least * 1.25 && most - least > 3 && most < least * 2.2) {
      const tall = [...el.querySelectorAll("*")].find((c) => box(c).height > least * 1.2 && !/^(inline|contents)$/.test(style(c).display));
      uneven.push({ el, least, most, tall });
    }
  }
  add("uneven_lines", uneven, (u) => `the lines of ${name(u.el)} are ${Math.round(u.least)} px apart, and one is ${Math.round(u.most)}` +
    `${u.tall ? `: ${name(u.tall)} in it is taller than a line` : ""}`);
}
