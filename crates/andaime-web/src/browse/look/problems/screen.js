// Whether there is anything to see, and whether the page fits the screen it is on. Tells the later parts what
// goes past the screen's right edge.
({ doc, root, up, chain, style, box, seen, pinned, name }, { touch, found, elements, words, wide, controls }) => {
  // --- Nothing to see, or not made for this screen -------------------------------------------------
  const media = elements.some((el) => /^(IMG|SVG|CANVAS|VIDEO|IFRAME)$/i.test(el.tagName) && seen(el));
  if (!words.length && !media && !controls.length) {
    found.push({ kind: "blank", text: "the page shows nothing: no text, no picture, no control", count: 1 });
  }
  if (touch && !doc.querySelector('meta[name="viewport" i][content*="width" i]')) {
    const text = 'no <meta name="viewport" content="width=device-width, initial-scale=1">: phones show the page ' +
      `shrunken, laid out ${wide} px wide`;
    found.push({ kind: "no_viewport", text, count: 1 });
  }

  // --- Sideways scrolling ------------------------------------------------------------------------
  const scroller = doc.scrollingElement || root;
  const cutsPage = [root, doc.body].some((el) => el && /hidden|clip/.test(style(el).overflowX));
  const tooFar = scroller.scrollWidth - wide;
  const contained = (el) => {
    for (const a of chain(up(el))) {
      if (a === doc.body || a === root) return false;
      if (style(a).overflowX !== "visible" || style(a).position === "fixed") return true;
    }
    return false;
  };
  const past = [];
  if (tooFar > 1 || cutsPage) {
    const beyond = (el) => box(el).right > wide + 1;
    for (const el of elements) {
      if (el === doc.body || el === root || !beyond(el) || !seen(el)) continue;
      const around = up(el);
      if (around && around !== doc.body && around !== root && beyond(around)) continue;
      if (style(el).position === "fixed" || contained(el)) continue;
      past.push({ el, right: box(el).right });
    }
    for (const t of words) {
      const right = Math.max(...t.boxes.map((r) => r.right));
      if (right > wide + 1 && !beyond(t.el) && style(t.el).overflowX === "visible" && !contained(t.el) && !pinned(t.el)) {
        past.push({ el: t.el, right, words: true });
      }
    }
    past.sort((a, b) => b.right - a.right);
  }
  if (tooFar > 1 && !cutsPage) {
    const who = past.slice(0, 3).map((p) => `${name(p.el)}${p.words ? " (its text)" : ""} ends at ${Math.round(p.right)} px`);
    const more = who.length ? `: ${who.join("; ")}` : "";
    found.push({ kind: "sideways_scroll", text: `the page scrolls sideways, ${tooFar} px past its ${wide} px${more}`, count: 1 });
  }

  return { past, cutsPage };
}
