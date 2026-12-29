// Colors as they are really shown, and the browser's own ones.
({ doc, root, chain, style }, { inside, at }) => {
  const pixel = new OffscreenCanvas(1, 1).getContext("2d", { willReadFrequently: true });
  const colors = new Map();
  /** Any CSS color as red, green, blue (0 to 255) and opacity (0 to 1). */
  const rgba = (css) => {
    let c = colors.get(css);
    if (!c) {
      pixel.clearRect(0, 0, 1, 1);
      pixel.fillStyle = "#000";
      pixel.fillStyle = css;
      pixel.fillRect(0, 0, 1, 1);
      const [r, g, b, a] = pixel.getImageData(0, 0, 1, 1).data;
      const exact = /^rgba?\(([\d.]+), ([\d.]+), ([\d.]+)(?:, ([\d.]+))?\)$/.exec(css);
      c = exact ? [+exact[1], +exact[2], +exact[3], exact[4] === undefined ? 1 : +exact[4]] : [r, g, b, a / 255];
      colors.set(css, c);
    }
    return c;
  };
  const over = (top, below) => {
    const a = top[3] + below[3] * (1 - top[3]);
    if (a === 0) return [0, 0, 0, 0];
    const mix = (i) => (top[i] * top[3] + below[i] * below[3] * (1 - top[3])) / a;
    return [mix(0), mix(1), mix(2), a];
  };
  const light = ([r, g, b]) => {
    const part = (v) => (v / 255 <= 0.04045 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4);
    return 0.2126 * part(r) + 0.7152 * part(g) + 0.0722 * part(b);
  };
  const ratio = (a, b) => {
    const [x, y] = [light(a), light(b)].sort((m, n) => n - m);
    return (x + 0.05) / (y + 0.05);
  };
  const hex = (c) => `#${c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, "0")).join("")}`;

  // The browser's own look of each control in this page's color scheme, from a shadow tree the
  // page's styles do not reach.
  const plain = doc.createElement("div");
  plain.style.cssText = "all: initial; color-scheme: inherit; position: fixed; left: -9999px; top: 0;";
  plain.attachShadow({ mode: "open" }).innerHTML =
    '<div style="background: Canvas"></div><button>x</button><select><option>x</option></select>' +
    '<input><textarea></textarea><a href="x:y">x</a><fieldset></fieldset>';
  root.append(plain);
  const own = (tag) => {
    const s = getComputedStyle(plain.shadowRoot.querySelector(tag));
    return { color: s.color, back: s.backgroundColor, border: s.borderTopStyle, width: s.borderTopWidth,
      edge: s.borderTopColor, round: s.borderTopLeftRadius, font: s.fontFamily };
  };
  const OWN = { canvas: rgba(own("div").back), BUTTON: own("button"), SELECT: own("select"), INPUT: own("input"),
    TEXTAREA: own("textarea"), FIELDSET: own("fieldset"), link: own("a").color };
  plain.remove();

  const PICTURES = new Set(["IMG", "VIDEO", "CANVAS", "IFRAME", "OBJECT", "EMBED", "svg", "PICTURE"]);
  const drawsBehind = (el) => ["::before", "::after"].some((which) => {
    const s = getComputedStyle(el, which);
    return s.content !== "none" && s.content !== "normal" && /absolute|fixed/.test(s.position) &&
      (s.backgroundImage !== "none" || rgba(s.backgroundColor)[3] > 0);
  });
  const paints = (el) => {
    if (PICTURES.has(el.tagName) || el.ownerSVGElement) return true;
    const s = style(el);
    return s.backgroundImage !== "none" || rgba(s.backgroundColor)[3] > 0;
  };
  /** The colors a piece of text is really shown in, or `null` when that cannot be known. */
  const shownIn = (el, r) => {
    const s = style(el);
    if (/text/.test(s.backgroundClip) || s.mixBlendMode !== "normal") return null;
    let stack = at(r.left + r.width / 2, r.top + r.height / 2, el);
    let from = stack ? stack.indexOf(el) : -1;
    if (from < 0) return null;
    // Something drawn over the text: what it does to it is not known.
    if (stack.slice(0, from).some((e) => !inside(e, el) && paints(e))) return null;
    stack = stack.slice(from);
    if (el.getRootNode() instanceof ShadowRoot) stack = [...chain(el)];
    let back = [0, 0, 0, 0];
    let faded = 1;
    for (const e of stack) {
      const b = style(e);
      if (PICTURES.has(e.tagName) || e.ownerSVGElement || b.backgroundImage !== "none") return null;
      if (b.filter !== "none" || b.backdropFilter !== "none" || b.mixBlendMode !== "normal") return null;
      if (drawsBehind(e)) return null;
      const c = rgba(b.backgroundColor);
      if (c[3] > 0) {
        // Its own opacity fades this background and the text together: leave that out.
        for (const g of chain(e)) if (style(g).opacity !== "1") return null;
        back = over(back, c);
      }
      if (inside(el, e)) faded *= Number(b.opacity);
      if (back[3] >= 0.999) break;
    }
    if (back[3] < 0.999) back = over(back, OWN.canvas);
    const ink = [...rgba(s.webkitTextFillColor || s.color)];
    ink[3] *= faded;
    if (ink[3] < 0.05) return null;
    return { ink: over(ink, back), back };
  };

  return { rgba, ratio, hex, OWN, PICTURES, drawsBehind, paints, shownIn };
}
